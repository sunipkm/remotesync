//! Single-instance lock + local control channel.
//!
//! Same approach as kicad-auto-importer's `single_instance`: binding a
//! local socket doubles as the "am I the primary instance?" mutex. Here
//! the channel also carries commands, so a second launch can forward its
//! work to the running instance instead of just waking it:
//!
//! - `remotesync send <paths>` (what the OS context-menu entries run) opens
//!   the running GUI's send dialog with those paths. Explorer starts one
//!   process per selected file, so the GUI merges sends that arrive while
//!   its dialog is still open.
//! - `remotesync prompts` / `accept` / `reject` answer pairing requests and
//!   incoming offers on a headless `remotesync daemon`.
//!
//! On Unix the socket is a file inside the app's home directory, which is
//! kept `0700`, so other local users can't answer prompts. On Windows it's
//! a named pipe scoped by a hash of the home directory, so instances with
//! different `REMOTESYNC_HOME`s don't collide.

use crate::Locked;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{Listener, ListenerOptions, Name, Stream};
use serde::{Deserialize, Serialize};

use crate::node::{Answer, Node, PromptKind, UiEvent};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Show,
    Send {
        paths: Vec<PathBuf>,
    },
    Prompts,
    Answer {
        id: u64,
        accept: bool,
        dest: Option<PathBuf>,
        /// That the asker may use `dest` itself (see `proof.rs`).
        #[serde(default)]
        proofs: crate::proof::Proofs,
    },
    /// config.toml was changed by another process.
    Reload,
    /// `remotesync tunnel`: a tunnel to `port` on `device` (an ID); after
    /// the answer, the connection carries it (see `tunnel::relay`).
    Tunnel {
        device: String,
        port: u16,
    },
    /// A program of its own (the remote desktop viewer) speaking a service
    /// with `device` (a name or ID) through this RemoteSync: after the
    /// answer, the connection carries the service's stream (see
    /// `service::relay`).
    Service {
        device: String,
        service: String,
    },
    /// A program of its own (a call) taking an incoming stream this
    /// RemoteSync parked for it (`service::relay::park`): after the answer,
    /// the connection carries it.
    Take {
        id: u64,
    },
    /// `remotesync forward`: runs `rules` until the connection closes.
    Forward {
        rules: Vec<crate::tunnel::Rule>,
    },
    /// What's running: the answer's message is `daemon` or `app`.
    Hello,
    /// The build that runs (`remotesync --version`'s line).
    Build,
    /// The daemon: quit now (an installer is replacing the program; the
    /// service starts it again).
    Quit,
    /// The app: the user's service is starting, hand RemoteSync over to it.
    HandOver,
    /// A front end's command (see `api::call`): answered with an
    /// [`EngineResponse`].
    Engine {
        /// The command (named `name` here: `cmd` is the request's tag).
        name: String,
        #[serde(default)]
        args: serde_json::Value,
        /// That the front end may read the local paths in `args` itself.
        #[serde(default)]
        proofs: crate::proof::Proofs,
    },
    /// A front end following along (a daemon only): after the answer, one
    /// `api::events::Update` per line until the connection closes.
    Subscribe,
    /// Runs a CLI invocation here (its arguments, and the directory it was
    /// typed in), streaming its output back (see `term::run_in_session`).
    Cli {
        args: Vec<String>,
        cwd: std::path::PathBuf,
        /// That the CLI may read the local paths it names itself.
        #[serde(default)]
        proofs: crate::proof::Proofs,
    },
}

/// The answer to [`IpcRequest::Engine`].
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct EngineResponse {
    pub ok: bool,
    /// Why not, when not ok.
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub value: serde_json::Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub message: String,
}

fn socket_name(home: &Path) -> io::Result<Name<'static>> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::GenericFilePath;
        home.join("ipc.sock")
            .to_fs_name::<GenericFilePath>()
            .map(|n| n.into_owned())
    }
    #[cfg(not(unix))]
    {
        use interprocess::local_socket::GenericNamespaced;
        let tag = blake3::hash(home.to_string_lossy().as_bytes()).to_hex();
        format!("remotesync-{}.sock", &tag[..16])
            .to_ns_name::<GenericNamespaced>()
            .map(|n| n.into_owned())
    }
}

pub enum Claim {
    Primary(Listener),
    Secondary,
    Unavailable(io::Error),
}

fn is_name_collision(err: &io::Error) -> bool {
    // Windows reports a taken pipe name as PermissionDenied (interprocess
    // creates listeners with FILE_FLAG_FIRST_PIPE_INSTANCE).
    err.kind() == io::ErrorKind::AddrInUse
        || (cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied)
}

/// The control socket admits only this user. Unix: its file is in their
/// `0700` home. Windows: the pipe's ACL names their account (and SYSTEM),
/// not this logon's session: the user's app reaches their RemoteSync that
/// runs from startup under a logon of its own.
fn options(name: Name<'static>) -> ListenerOptions<'static> {
    let opts = ListenerOptions::new().name(name);
    #[cfg(windows)]
    {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        match crate::winservice::own_pipe_security() {
            Ok(sd) => return opts.security_descriptor(sd),
            Err(e) => log::warn!("control socket: no ACL for this user ({e:#})"),
        }
    }
    opts
}

pub fn claim(home: &Path) -> Claim {
    let _ = std::fs::create_dir_all(home);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700));
    }
    let name = match socket_name(home) {
        Ok(n) => n,
        Err(e) => return Claim::Unavailable(e),
    };
    match options(name.clone()).create_sync() {
        Ok(l) => Claim::Primary(l),
        Err(err) if is_name_collision(&err) => {
            match Stream::connect(name.clone()) {
                Ok(s) if ours(&s) => Claim::Secondary,
                // Someone else's (another user put it up first): not one to
                // talk to, nor to run a second RemoteSync beside.
                Ok(_) => Claim::Unavailable(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the control socket's name is taken by another user's program",
                )),
                // Stale socket file from a run that didn't exit cleanly.
                Err(_) => match options(name).try_overwrite(true).create_sync() {
                    Ok(l) => Claim::Primary(l),
                    Err(e) => Claim::Unavailable(e),
                },
            }
        }
        Err(err) => Claim::Unavailable(err),
    }
}

/// Sends a request to the primary instance. `Ok(None)` means none is
/// running.
pub fn request(home: &Path, req: &IpcRequest) -> Result<Option<IpcResponse>> {
    let name = socket_name(home)?;
    let Some(stream) = Stream::connect(name).ok().filter(ours) else {
        return Ok(None);
    };
    let mut reader = BufReader::new(stream);
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    reader.get_mut().write_all(line.as_bytes())?;
    reader.get_mut().flush()?;
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    Ok(Some(serde_json::from_str(&reply).unwrap_or(IpcResponse {
        ok: true,
        message: String::new(),
    })))
}

/// A connection to the running instance, if one is running.
pub fn connect(home: &Path) -> Option<Stream> {
    Stream::connect(socket_name(home).ok()?).ok().filter(ours)
}

/// Whether the other end of `conn` is this user's: on Windows, a pipe
/// made by this user's RemoteSync, not one another user put up under its
/// name first (its owner says; ours name this user, see `options`). Unix:
/// the socket is in this user's 0700 folder, which nobody else can reach.
fn ours(conn: &Stream) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        let Stream::NamedPipe(pipe) = conn;
        let ok = crate::winservice::owned_by_me(pipe.as_handle().as_raw_handle());
        if !ok {
            log::warn!("the control pipe isn't this user's: not using it");
        }
        ok
    }
    #[cfg(not(windows))]
    {
        let _ = conn;
        true
    }
}

/// Whether a connection came from this user (Unix: the socket's folder
/// keeps others out; this checks anyway). Windows: the pipe's ACL admits
/// only this user and SYSTEM.
fn from_me(conn: &Stream) -> bool {
    #[cfg(unix)]
    {
        let me = rustix::process::geteuid().as_raw();
        let peer = conn.peer_creds().ok().and_then(|c| c.euid());
        if peer != Some(me) {
            log::warn!("control socket: refused a connection from user {peer:?}");
            return false;
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = conn;
        true
    }
}

/// Answers the control socket. `hub`: this is the daemon, and front ends
/// may follow along.
pub fn serve(listener: Listener, node: Arc<Node>, hub: Option<Arc<crate::api::events::Hub>>) {
    let started = std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                if !from_me(&conn) {
                    continue;
                }
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let resp = match serde_json::from_str::<IpcRequest>(&line) {
                    // Long-lived: on a thread of their own, the connection
                    // theirs (the command sends nothing more until answered).
                    Ok(IpcRequest::Tunnel { device, port }) => {
                        let node = node.clone();
                        let conn = reader.into_inner();
                        let _ = std::thread::Builder::new().name("ipc-tunnel".into()).spawn(
                            move || {
                                crate::tunnel::relay::serve_tunnel(
                                    node,
                                    Arc::new(conn),
                                    device,
                                    port,
                                )
                            },
                        );
                        continue;
                    }
                    Ok(IpcRequest::Service { device, service }) => {
                        let node = node.clone();
                        let conn = reader.into_inner();
                        let _ = std::thread::Builder::new()
                            .name("ipc-service".into())
                            .spawn(move || {
                                crate::service::relay::serve(node, Arc::new(conn), device, service)
                            });
                        continue;
                    }
                    Ok(IpcRequest::Take { id }) => {
                        let node = node.clone();
                        let conn = reader.into_inner();
                        let _ =
                            std::thread::Builder::new()
                                .name("ipc-take".into())
                                .spawn(move || {
                                    crate::service::relay::serve_parked(node, Arc::new(conn), id)
                                });
                        continue;
                    }
                    Ok(IpcRequest::Forward { rules }) => {
                        let node = node.clone();
                        let conn = reader.into_inner();
                        let _ = std::thread::Builder::new()
                            .name("ipc-forward".into())
                            .spawn(move || {
                                crate::tunnel::relay::serve_forward(node, Arc::new(conn), rules)
                            });
                        continue;
                    }
                    // A command may take a while (reaching a device): on
                    // its own thread, so others aren't held up.
                    Ok(IpcRequest::Engine {
                        name: cmd,
                        args,
                        proofs,
                    }) => {
                        let node = node.clone();
                        let mut conn = reader.into_inner();
                        let _ = std::thread::Builder::new().name("ipc-engine".into()).spawn(
                            move || {
                                let r = match crate::proof::check(
                                    &crate::proof::from_json(&args),
                                    &proofs,
                                ) {
                                    Ok(()) => node.rt.block_on(crate::api::call(&node, &cmd, args)),
                                    Err(e) => Err(e.to_string()),
                                };
                                let resp = match r {
                                    Ok(value) => EngineResponse {
                                        ok: true,
                                        message: String::new(),
                                        value,
                                    },
                                    Err(message) => EngineResponse {
                                        ok: false,
                                        message,
                                        value: serde_json::Value::Null,
                                    },
                                };
                                let mut out = serde_json::to_string(&resp).unwrap_or_default();
                                out.push('\n');
                                let _ = conn.write_all(out.as_bytes());
                            },
                        );
                        continue;
                    }
                    Ok(IpcRequest::Subscribe) if hub.is_some() => {
                        let Some(hub) = hub.clone() else { continue };
                        let mut conn = reader.into_inner();
                        let _ = std::thread::Builder::new()
                            .name("ipc-subscriber".into())
                            .spawn(move || {
                                let updates = hub.subscribe();
                                let mut out = serde_json::to_string(&IpcResponse {
                                    ok: true,
                                    message: "ok".into(),
                                })
                                .unwrap_or_default();
                                out.push('\n');
                                if conn.write_all(out.as_bytes()).is_err() {
                                    return;
                                }
                                for u in updates {
                                    let mut line = serde_json::to_string(&u).unwrap_or_default();
                                    line.push('\n');
                                    if conn.write_all(line.as_bytes()).is_err() {
                                        return; // the front end went away
                                    }
                                }
                            });
                        continue;
                    }
                    Ok(IpcRequest::Cli { args, cwd, proofs }) => {
                        let node = node.clone();
                        let conn = reader.into_inner();
                        let _ = std::thread::Builder::new()
                            .name("ipc-cli".into())
                            .spawn(move || crate::cli::serve_cli(node, conn, args, cwd, proofs));
                        continue;
                    }
                    Ok(IpcRequest::Quit) if hub.is_some() => {
                        let resp = IpcResponse {
                            ok: true,
                            message: "quitting".into(),
                        };
                        let mut out = serde_json::to_string(&resp).unwrap_or_default();
                        out.push('\n');
                        let _ = reader.get_mut().write_all(out.as_bytes());
                        log::info!("quitting: the program is being replaced");
                        crate::discovery::shutdown(&node);
                        // Not a clean exit: the service starts it again.
                        std::process::exit(3);
                    }
                    Ok(IpcRequest::HandOver) if hub.is_none() => {
                        node.push_ui_event(UiEvent::HandOver);
                        IpcResponse {
                            ok: true,
                            message: "ok".into(),
                        }
                    }
                    Ok(IpcRequest::Build) => IpcResponse {
                        ok: true,
                        message: crate::cli::version_line().into(),
                    },
                    Ok(IpcRequest::Hello) => IpcResponse {
                        ok: true,
                        message: if hub.is_some() { "daemon" } else { "app" }.into(),
                    },
                    Ok(req) => handle(&node, req),
                    Err(e) => IpcResponse {
                        ok: false,
                        message: format!("bad request: {e}"),
                    },
                };
                let mut out = serde_json::to_string(&resp).unwrap_or_default();
                out.push('\n');
                let _ = reader.get_mut().write_all(out.as_bytes());
            }
        });
    // Without it a second launch can't hand over to this one; the app
    // still works.
    if let Err(e) = started {
        log::warn!("single-instance socket unavailable: couldn't start its thread: {e}");
    }
}

/// Answers the app's own socket when it's a window onto the daemon: only
/// "show yourself" and "send these" (a second launch handing over).
pub fn serve_app(listener: Listener, node: Arc<Node>) {
    let started = std::thread::Builder::new()
        .name("ipc-app".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                if !from_me(&conn) {
                    continue;
                }
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let resp = match serde_json::from_str::<IpcRequest>(&line) {
                    Ok(req @ (IpcRequest::Show | IpcRequest::Send { .. })) => handle(&node, req),
                    Ok(_) => IpcResponse {
                        ok: false,
                        message: "not here: this is the app's window".into(),
                    },
                    Err(e) => IpcResponse {
                        ok: false,
                        message: format!("bad request: {e}"),
                    },
                };
                let mut out = serde_json::to_string(&resp).unwrap_or_default();
                out.push('\n');
                let _ = reader.get_mut().write_all(out.as_bytes());
            }
        });
    if let Err(e) = started {
        log::warn!("app socket: couldn't start its thread: {e}");
    }
}

fn handle(node: &Arc<Node>, req: IpcRequest) -> IpcResponse {
    match req {
        IpcRequest::Show => {
            node.push_ui_event(UiEvent::Show);
            IpcResponse {
                ok: true,
                message: "ok".into(),
            }
        }
        IpcRequest::Send { paths } => {
            node.push_ui_event(UiEvent::Send(paths));
            IpcResponse {
                ok: true,
                message: "ok".into(),
            }
        }
        IpcRequest::Reload => match node.reload_config() {
            Ok(()) => {
                node.follow_account_config();
                IpcResponse {
                    ok: true,
                    message: "reloaded".into(),
                }
            }
            Err(e) => IpcResponse {
                ok: false,
                message: format!("{e:#}"),
            },
        },
        IpcRequest::Prompts => {
            let prompts = node.prompts.locked();
            let message = if prompts.is_empty() {
                "No pending requests.".to_string()
            } else {
                prompts
                    .iter()
                    .map(|p| format!("[{}] {}", p.id, describe_prompt(&p.kind)))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            IpcResponse { ok: true, message }
        }
        IpcRequest::Tunnel { .. }
        | IpcRequest::Service { .. }
        | IpcRequest::Take { .. }
        | IpcRequest::Forward { .. }
        | IpcRequest::Hello
        | IpcRequest::Build
        | IpcRequest::Engine { .. }
        | IpcRequest::Subscribe
        | IpcRequest::Cli { .. }
        | IpcRequest::Quit
        | IpcRequest::HandOver => IpcResponse {
            ok: false,
            message: "not here".into(),
        },
        IpcRequest::Answer {
            id,
            accept,
            dest,
            proofs,
        } => {
            if let Err(e) = crate::proof::check(&dest.iter().cloned().collect::<Vec<_>>(), &proofs)
            {
                return IpcResponse {
                    ok: false,
                    message: e.to_string(),
                };
            }
            let answer = if accept {
                Answer::Accept(dest)
            } else {
                Answer::Reject
            };
            if node.answer(id, answer) {
                IpcResponse {
                    ok: true,
                    message: "done".into(),
                }
            } else {
                IpcResponse {
                    ok: false,
                    message: format!("no pending request {id}"),
                }
            }
        }
    }
}

pub fn describe_prompt(kind: &PromptKind) -> String {
    match kind {
        PromptKind::IncomingOffer {
            peer_name,
            items,
            total_files,
            total_bytes,
            default_dest,
            ..
        } => format!(
            "{peer_name} wants to send {} ({} files, {}) → {}",
            items.join(", "),
            total_files,
            crate::fsutil::human_bytes(*total_bytes),
            default_dest.display()
        ),
    }
}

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

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{Listener, ListenerOptions, Name, Stream};
use serde::{Deserialize, Serialize};

use crate::config::Relation;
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
        /// For a request to pair as one of our devices: accept it as a
        /// contact only.
        #[serde(default)]
        as_contact: bool,
    },
    /// config.toml was changed by another process.
    Reload,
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
    match ListenerOptions::new().name(name.clone()).create_sync() {
        Ok(l) => Claim::Primary(l),
        Err(err) if is_name_collision(&err) => {
            if Stream::connect(name.clone()).is_ok() {
                Claim::Secondary
            } else {
                // Stale socket file from a run that didn't exit cleanly.
                match ListenerOptions::new()
                    .name(name)
                    .try_overwrite(true)
                    .create_sync()
                {
                    Ok(l) => Claim::Primary(l),
                    Err(e) => Claim::Unavailable(e),
                }
            }
        }
        Err(err) => Claim::Unavailable(err),
    }
}

/// Sends a request to the primary instance. `Ok(None)` means none is
/// running.
pub fn request(home: &Path, req: &IpcRequest) -> Result<Option<IpcResponse>> {
    let name = socket_name(home)?;
    let Ok(stream) = Stream::connect(name) else {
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

pub fn serve(listener: Listener, node: Arc<Node>) {
    std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let resp = match serde_json::from_str::<IpcRequest>(&line) {
                    Ok(req) => handle(&node, req),
                    // Older/simpler clients just poke the socket: treat as "show".
                    Err(_) => handle(&node, IpcRequest::Show),
                };
                let mut out = serde_json::to_string(&resp).unwrap_or_default();
                out.push('\n');
                let _ = reader.get_mut().write_all(out.as_bytes());
            }
        })
        .expect("failed to spawn the IPC thread");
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
            let prompts = node.prompts.lock().unwrap();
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
        IpcRequest::Answer {
            id,
            accept,
            dest,
            as_contact,
        } => {
            let answer = match (accept, as_contact) {
                (false, _) => Answer::Reject,
                (true, true) => Answer::AcceptAsContact,
                (true, false) => Answer::Accept(dest),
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
        PromptKind::IncomingPair {
            peer_name,
            code,
            relation,
            ..
        } => match relation {
            Relation::Device => format!(
                "{peer_name} wants to pair as one of your devices (full access to your shared \
                 folders; accept with --as-contact to allow only chat and file offers). \
                 Verification code: {code}"
            ),
            Relation::Contact => format!(
                "{peer_name} wants to add you as a contact (chat and file offers). \
                 Verification code: {code}"
            ),
        },
        PromptKind::OutgoingPair {
            peer_name, code, ..
        } => {
            format!("Pairing with {peer_name}. Confirm the code matches: {code}")
        }
        PromptKind::IncomingOffer {
            peer_name,
            contact,
            code,
            items,
            total_files,
            total_bytes,
            default_dest,
            ..
        } => format!(
            "{peer_name} ({}) wants to send {} ({} files, {}) → {}",
            if *contact {
                "contact".to_string()
            } else {
                format!("unpaired, code {code}")
            },
            items.join(", "),
            total_files,
            crate::fsutil::human_bytes(*total_bytes),
            default_dest.display()
        ),
    }
}

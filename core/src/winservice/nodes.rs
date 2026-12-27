//! The nodes the service runs: one per enrolled user, kept running.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::UnloadUserProfile;

use super::agent::SPAWNING;
use super::logon::{load_profile, s4u_logon};
use super::security::{Owned, Sd, token_user};
use super::{host, user_dir, users_dir};
use crate::Locked;

/// A node the service started.
pub(super) struct Node {
    pid: u32,
    process: Owned,
    /// Its user's token and loaded profile, unloaded when it ends.
    token: Owned,
    profile: HANDLE,
    started: Instant,
}

unsafe impl Send for Node {}

impl Node {
    fn alive(&self) -> bool {
        (unsafe { WaitForSingleObject(self.process.0, 0) }) != WAIT_OBJECT_0
    }

    pub(super) fn end(self) {
        if self.alive() {
            unsafe { TerminateProcess(self.process.0, 1) };
            unsafe { WaitForSingleObject(self.process.0, 5000) };
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if !self.profile.is_null() {
            unsafe { UnloadUserProfile(self.token.0, self.profile) };
        }
    }
}

/// The nodes running, by their user's SID.
pub(super) static NODES: Mutex<BTreeMap<String, Node>> = Mutex::new(BTreeMap::new());

/// When the service may start each user's node again (see `HoldNode`), by
/// SID.
pub(super) static HELD: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

/// How long an installer gets to replace the program.
const HOLD: Duration = Duration::from_secs(120);

/// A node that ended this soon after starting waits [`BACKOFF`] before the
/// next try.
const QUICK_EXIT: Duration = Duration::from_secs(10);
const BACKOFF: Duration = Duration::from_secs(30);

/// `StartNode` or `HoldNode`, asked by a process of `sid`: for their own
/// node only, and only if enrolled.
pub(super) fn node_request(sid: &str, hold: bool) -> Result<()> {
    if !user_dir(sid).is_dir() {
        bail!("this user does not keep RemoteSync running");
    }
    let mut held = HELD.locked();
    held.retain(|(u, _)| u != sid);
    if hold {
        held.push((sid.to_string(), Instant::now() + HOLD));
        log::info!("holding {sid}'s RemoteSync (being updated)");
        return Ok(());
    }
    drop(held);
    ensure_node(sid)
}

/// Everyone enrolled, by SID.
pub(super) fn enrolled_sids() -> Vec<String> {
    std::fs::read_dir(users_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|sid| !host::is() || sid == host::SID)
        .collect()
}

/// Keeps each enrolled user's node running, unless held.
pub(super) fn keep_nodes() {
    let mut wait_until: HashMap<String, Instant> = HashMap::new();
    loop {
        let now = Instant::now();
        HELD.locked().retain(|(_, until)| *until > now);
        for sid in enrolled_sids() {
            if HELD.locked().iter().any(|(u, _)| *u == sid) {
                continue;
            }
            // Ended: let go of it, waiting a while if it ended at once.
            {
                let mut nodes = NODES.locked();
                if let Some(n) = nodes.get(&sid)
                    && !n.alive()
                {
                    if n.started.elapsed() < QUICK_EXIT {
                        wait_until.insert(sid.clone(), now + BACKOFF);
                    }
                    log::info!("{sid}'s RemoteSync ended");
                    nodes.remove(&sid);
                }
            }
            if wait_until.get(&sid).is_some_and(|t| *t > now) {
                continue;
            }
            if let Err(e) = ensure_node(&sid) {
                log::warn!("starting {sid}'s RemoteSync: {e:#}");
                wait_until.insert(sid.clone(), now + BACKOFF);
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Starts `sid`'s node unless it runs.
pub(super) fn ensure_node(sid: &str) -> Result<()> {
    let mut nodes = NODES.locked();
    if nodes.get(sid).is_some_and(Node::alive) {
        return Ok(());
    }
    let node = start_node(sid)?;
    log::info!("started {sid}'s RemoteSync (process {})", node.pid);
    nodes.insert(sid.to_string(), node);
    Ok(())
}

/// The record `name` in `sid`'s folder.
pub(super) fn record(sid: &str, name: &str) -> Result<String> {
    let path = user_dir(sid).join(name);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// Starts `sid`'s node: logs them on (S4U), loads their profile, and starts
/// the program with their token, protected from their other programs,
/// with the device's certificate and key on its standard input.
fn start_node(sid: &str) -> Result<Node> {
    let user = record(sid, "user")?;
    let user = user.trim();
    let home = record(sid, "home")?;
    let home = home.trim();
    let cert = record(sid, remotesync_net::identity::CERT_FILE)?;
    let key = record(sid, remotesync_net::identity::KEY_FILE)?;
    let hosts = host::is() && sid == host::SID;
    let token = if hosts {
        host::token()?
    } else {
        s4u_logon(user)?
    };
    if token_user(token.0)? != sid {
        bail!("{user} is no longer the account enrolled as {sid}");
    }
    // LocalService's profile is always loaded.
    let profile = if hosts {
        std::ptr::null_mut()
    } else {
        load_profile(&token, user)?
    };
    let unload = || {
        if !profile.is_null() {
            unsafe { UnloadUserProfile(token.0, profile) };
        }
    };
    let _one = SPAWNING.locked();
    unsafe {
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut env, token.0, 0) == 0 {
            let error = GetLastError();
            unload();
            bail!("cannot make {user}'s environment ({error})");
        }
        let started = spawn_protected(&token, sid, home, env);
        DestroyEnvironmentBlock(env);
        let (process, pid, stdin) = match started {
            Ok(v) => v,
            Err(e) => {
                unload();
                return Err(e);
            }
        };
        // The certificate and key, then the end of its input.
        let mut stdin = stdin;
        let _ = stdin.write_all(cert.as_bytes());
        let _ = stdin.write_all(key.as_bytes());
        drop(stdin);
        Ok(Node {
            pid,
            process,
            token,
            profile,
            started: Instant::now(),
        })
    }
}

/// Whether process `pid` is a node the console agent serves: one the
/// service started, for user `sid`.
pub(super) fn trusted_node(pid: u32, sid: &str) -> bool {
    NODES.locked().get(sid).is_some_and(|n| n.pid == pid)
}

/// A node's process: SYSTEM may do anything; the user, and the owner
/// whoever that is (OWNER RIGHTS, which takes away the owner's implicit
/// right to change this), may only query its name and wait for it
/// (`PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE`).
fn node_process_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;0x101000;;;{sid})(A;;0x101000;;;OW)")
}
/// Its first thread, likewise (`THREAD_QUERY_LIMITED_INFORMATION |
/// SYNCHRONIZE`).
fn node_thread_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;0x100800;;;{sid})(A;;0x100800;;;OW)")
}

/// `remotesync daemon --service --identity-stdin` with `token`, its window
/// station the logon session's own, its process and thread protected (see
/// [`node_process_sddl`]); its standard input a pipe, returned.
unsafe fn spawn_protected(
    token: &Owned,
    sid: &str,
    home: &str,
    env: *mut core::ffi::c_void,
) -> Result<(Owned, u32, std::fs::File)> {
    unsafe {
        let process_sd = Sd::new(&node_process_sddl(sid))?;
        let thread_sd = Sd::new(&node_thread_sddl(sid))?;
        let psa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: process_sd.0,
            bInheritHandle: 0,
        };
        let tsa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: thread_sd.0,
            bInheritHandle: 0,
        };
        let inherit = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };
        let (mut in_r, mut in_w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        if CreatePipe(&mut in_r, &mut in_w, &inherit, 0) == 0 {
            bail!("cannot make the node's pipe");
        }
        let (in_r, in_w) = (Owned(in_r), Owned(in_w));
        SetHandleInformation(in_w.0, HANDLE_FLAG_INHERIT, 0);

        let exe = std::env::current_exe()?;
        let mut cmd = widestring::U16CString::from_str(format!(
            "\"{}\" daemon --service --identity-stdin",
            exe.display()
        ))?
        .into_vec_with_nul();
        // An empty desktop: the logon session's own window station.
        let mut desktop = vec![0u16];
        let dir = widestring::U16CString::from_str(home)?;
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = in_r.0;
        si.hStdOutput = std::ptr::null_mut();
        si.hStdError = std::ptr::null_mut();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        if CreateProcessAsUserW(
            token.0,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            &psa,
            &tsa,
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env,
            if Path::new(home).is_dir() {
                dir.as_ptr()
            } else {
                std::ptr::null()
            },
            &si,
            &mut pi,
        ) == 0
        {
            bail!("cannot start the node ({})", GetLastError());
        }
        CloseHandle(pi.hThread);
        drop(in_r);
        let stdin = std::fs::File::from_raw_handle(in_w.0);
        std::mem::forget(in_w);
        Ok((Owned(pi.hProcess), pi.dwProcessId, stdin))
    }
}

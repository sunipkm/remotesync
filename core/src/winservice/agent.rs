//! The console agent: starting it in the console session, and relaying
//! between it and a node.

use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityImpersonation, SetTokenInformation,
    TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, DisconnectNamedPipe};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess,
    OpenProcessToken, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};

use super::client::Shared;
use super::host;
use super::screen::{Screen, screen, settled_screen};
use super::security::Owned;
use crate::Locked;
use crate::console::{Call, Msg, write_frame};

/// Relays between `user`'s node on `conn`, whose hello is `first`, and an
/// agent on the screen, if that screen is the node's to receive.
pub(super) fn relay_agent(
    mut conn: DuplexPipeStream<pipe_mode::Bytes>,
    user: &str,
    first: &Call,
) -> Result<()> {
    // Whose session is on the screen: this node's user's, or nobody's (the
    // sign-in screen), which one administrator's node receives.
    let refused = |s: Option<&Screen>| match s {
        // A host device shows whatever is on the screen.
        Some(_) if host::is() => None,
        Some(s) => {
            crate::signin::shown_to(s.user.as_deref(), user, crate::signin::owner().as_deref())
                .err()
        }
        None => Some("The screen of the remote computer is not available"),
    };
    let at = settled_screen();
    if let Some(why) = refused(at.as_ref()) {
        let _ = write_frame(&mut conn, &Msg::Failed(why.into()));
        return Ok(());
    }
    let Some(at) = at else {
        return Ok(());
    };
    log::info!(
        "console agent: for {user} in session {}{}",
        at.session,
        if at.user.is_none() {
            " (the sign-in screen)"
        } else {
            ""
        }
    );
    let mut agent = spawn_agent(at.session)?;
    // The node's hello, read above, is the agent's.
    write_frame(&mut agent.stdin, first)?;
    let conn = Arc::new(conn);
    let process = Arc::new(agent.process);
    AGENTS.locked().push(process.clone());

    // The node's calls to the agent. When the node goes away, closing the
    // agent's stdin ends it (it gives back what it held).
    let mut to_agent = agent.stdin;
    let mut from_node = Shared(conn.clone());
    let calls = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_node, &mut to_agent);
    });
    // The agent's answers and captured input, to the node.
    let mut from_agent = agent.stdout;
    let mut to_node = Shared(conn.clone());
    let answers = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_agent, &mut to_node);
    });
    // The console changing hands (switch user, log out, someone signing in
    // at the sign-in screen) ends it too, and so does the sign-in screen's
    // setting going off.
    loop {
        if unsafe { WaitForSingleObject(process.0, 500) } == WAIT_OBJECT_0 {
            break;
        }
        let now = screen();
        if now.as_ref() != Some(&at) || refused(now.as_ref()).is_some() {
            log::info!("console agent: the console changed hands");
            unsafe { TerminateProcess(process.0, 1) };
            break;
        }
    }
    // The node then reconnects (to the agent for whoever's there now).
    unsafe { DisconnectNamedPipe(conn.as_handle().as_raw_handle() as HANDLE) };
    let _ = answers.join();
    let _ = calls.join();
    AGENTS.locked().retain(|a| !Arc::ptr_eq(a, &process));
    Ok(())
}

/// The console agents running, ended with the service.
pub(super) static AGENTS: Mutex<Vec<Arc<Owned>>> = Mutex::new(Vec::new());

struct Agent {
    process: Owned,
    stdin: std::fs::File,
    stdout: std::fs::File,
}

/// One agent starts at a time: its pipe ends are inheritable while it does.
pub(super) static SPAWNING: Mutex<()> = Mutex::new(());

/// Starts `remotesync agent` (this program) in `session`, as SYSTEM, on the
/// interactive desktop, with pipes for its stdin and stdout.
fn spawn_agent(session: u32) -> Result<Agent> {
    let _one = SPAWNING.locked();
    unsafe {
        let mut own: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own) == 0 {
            bail!("cannot open the service's token ({})", GetLastError());
        }
        let own = Owned(own);
        let mut token: HANDLE = std::ptr::null_mut();
        if DuplicateTokenEx(
            own.0,
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        ) == 0
        {
            bail!("cannot copy the service's token ({})", GetLastError());
        }
        let token = Owned(token);
        if SetTokenInformation(
            token.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) == 0
        {
            bail!(
                "cannot move the token to session {session} ({})",
                GetLastError()
            );
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };
        let (mut in_r, mut in_w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        let (mut out_r, mut out_w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        if CreatePipe(&mut in_r, &mut in_w, &sa, 0) == 0 {
            bail!("cannot make the agent's pipes");
        }
        let (in_r, in_w) = (Owned(in_r), Owned(in_w));
        if CreatePipe(&mut out_r, &mut out_w, &sa, 0) == 0 {
            bail!("cannot make the agent's pipes");
        }
        let (out_r, out_w) = (Owned(out_r), Owned(out_w));
        // Our ends stay here.
        SetHandleInformation(in_w.0, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(out_r.0, HANDLE_FLAG_INHERIT, 0);

        let exe = std::env::current_exe()?;
        let mut cmd = widestring::U16CString::from_str(format!("\"{}\" agent", exe.display()))?
            .into_vec_with_nul();
        let mut desktop = widestring::U16CString::from_str(r"winsta0\default")?.into_vec_with_nul();
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = in_r.0;
        si.hStdOutput = out_w.0;
        si.hStdError = std::ptr::null_mut();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        if CreateProcessAsUserW(
            token.0,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        ) == 0
        {
            bail!("cannot start the console agent ({})", GetLastError());
        }
        CloseHandle(pi.hThread);
        // Its ends are its own now.
        drop(in_r);
        drop(out_w);
        let stdin = std::fs::File::from_raw_handle(in_w.0);
        std::mem::forget(in_w);
        let stdout = std::fs::File::from_raw_handle(out_r.0);
        std::mem::forget(out_r);
        Ok(Agent {
            process: Owned(pi.hProcess),
            stdin,
            stdout,
        })
    }
}

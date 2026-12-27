//! The service itself: its start and stop, and the requests on its pipe.

use std::io::Read;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, PipeListenerOptions, pipe_mode};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

use super::agent::{AGENTS, relay_agent};
use super::enrolling::{enroll_user, leave_user};
use super::nodes::{NODES, keep_nodes, node_request, trusted_node};
use super::screen::console;
use super::security::process_user;
use super::{PIPE, SERVICE};
use crate::Locked;
use crate::console::{Call, Msg, read_frame, write_frame};

/// SYSTEM may do anything with the pipe; logged-in users may open it to
/// read and write. Who gets what is checked per connection. (Write access
/// to a pipe also lets one add instances of it: clients check that the
/// server is the service, see [`super::client::open_pipe`].)
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;AU)";

fn status(state: ServiceState, accept: ServiceControlAccept) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    }
}

pub(super) fn supervise() -> Result<()> {
    let (stop_tx, stop_rx) = mpsc::channel();
    let handler = move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = service_control_handler::register(SERVICE, handler)?;
    handle.set_service_status(status(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    ))?;
    log::info!("service: running ({})", crate::cli::build());
    // A virtual display a session left on (the service stopped mid-way).
    if let Some(p) = crate::desktop::part() {
        let _ = p.virtual_display(None);
    }
    std::thread::Builder::new()
        .name("keep-nodes".into())
        .spawn(keep_nodes)?;
    std::thread::Builder::new()
        .name("console-pipe".into())
        .spawn(|| {
            if let Err(e) = accept_nodes() {
                log::error!("console pipe: {e:#}");
            }
        })?;
    let _ = stop_rx.recv();
    log::info!("service: stopping");
    // The nodes end with it (an installer replacing the program waits for
    // the file to be let go of).
    for (sid, node) in std::mem::take(&mut *NODES.locked()) {
        log::info!("stopping {sid}'s RemoteSync");
        node.end();
    }
    for agent in std::mem::take(&mut *AGENTS.locked()) {
        unsafe { TerminateProcess(agent.0, 1) };
        unsafe { WaitForSingleObject(agent.0, 5000) };
    }
    handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty()))?;
    Ok(())
}

fn accept_nodes() -> Result<()> {
    let sddl = widestring::U16CString::from_str(PIPE_SDDL)?;
    let sd = SecurityDescriptor::deserialize(&sddl)?;
    let listener = PipeListenerOptions::new()
        .path(PIPE)
        .security_descriptor(Some(sd))
        .create_duplex::<pipe_mode::Bytes>()?;
    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                log::warn!("console pipe: {e}");
                continue;
            }
        };
        let _ = std::thread::Builder::new()
            .name("console-relay".into())
            .spawn(move || {
                if let Err(e) = relay(conn) {
                    log::warn!("console pipe: {e:#}");
                }
            });
    }
    Ok(())
}

/// A connection on the pipe: a request from a user's app or installer
/// (answered, then closed), or a node asking for the console agent (if the
/// screen is its to receive, see [`crate::signin::shown_to`], an agent
/// starts there, relayed to until either ends or the console changes hands).
fn relay(conn: DuplexPipeStream<pipe_mode::Bytes>) -> Result<()> {
    let pid = conn.client_process_id()?;
    let user = process_user(pid)?;
    let mut conn = conn;
    let first: Call = {
        let mut r: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
        read_frame(&mut r)?
    };
    let answer = |conn: &mut DuplexPipeStream<pipe_mode::Bytes>, r: Result<()>| {
        let msg = match r {
            Ok(()) => Msg::Done,
            Err(e) => Msg::Failed(format!("{e:#}")),
        };
        write_frame(conn, &msg)
    };
    match &first {
        // The console agent drives administrator windows and UAC prompts:
        // only for a node this service started, not any program of the
        // user's.
        Call::Hello { .. } if !trusted_node(pid, &user) => {
            log::warn!("console agent: refused process {pid} of {user}: not a node it started");
            write_frame(
                &mut conn,
                &Msg::Failed("only RemoteSync started by its service receives the screen".into()),
            )?;
            return Ok(());
        }
        Call::Hello { .. } => {}
        Call::StartNode { .. } | Call::HoldNode { .. } => {
            let hold = matches!(first, Call::HoldNode { .. });
            let r = node_request(&user, hold);
            return answer(&mut conn, r);
        }
        Call::Enroll { home } => {
            let r = enroll_user(&conn, &user, Path::new(home));
            if let Err(e) = &r {
                log::warn!("enrolling {user}: {e:#}");
            }
            return answer(&mut conn, r);
        }
        Call::Leave => {
            let r = leave_user(&conn, &user);
            if let Err(e) = &r {
                log::warn!("taking {user} out: {e:#}");
            }
            return answer(&mut conn, r);
        }
        Call::VirtualDisplay { width, height } => {
            // It shows on the console: for the console's user only.
            if console().is_none_or(|(_, u)| u != user) {
                write_frame(
                    &mut conn,
                    &Msg::Failed("only the user at the screen receives a virtual display".into()),
                )?;
                return Ok(());
            }
            let r = virtual_display_on(*width, *height);
            let on = r.is_ok();
            answer(&mut conn, r)?;
            if on {
                // Held until the asker closes the connection (or ends).
                let mut r: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
                let mut sink = [0u8; 64];
                while matches!(r.read(&mut sink), Ok(n) if n > 0) {}
                virtual_display_off();
            }
            return Ok(());
        }
        _ => {
            write_frame(&mut conn, &Msg::Failed("expected a hello first".into()))?;
            return Ok(());
        }
    }
    relay_agent(conn, &user, &first)
}

/// Sessions holding the virtual display: on with the first, off after the
/// last.
static VIRTUAL_DISPLAYS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

fn virtual_display_on(width: u32, height: u32) -> Result<()> {
    let part = crate::desktop::part().context("no virtual display in this build")?;
    let mut held = VIRTUAL_DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    if *held == 0 {
        part.virtual_display(Some((width, height)))?;
        log::info!("service: virtual display on ({width}×{height})");
    }
    *held += 1;
    Ok(())
}

fn virtual_display_off() {
    let mut held = VIRTUAL_DISPLAYS.lock().unwrap_or_else(|e| e.into_inner());
    *held = held.saturating_sub(1);
    if *held == 0
        && let Some(part) = crate::desktop::part()
    {
        match part.virtual_display(None) {
            Ok(()) => log::info!("service: virtual display off"),
            Err(e) => log::warn!("service: turning the virtual display off: {e:#}"),
        }
    }
}

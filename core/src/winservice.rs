//! Windows: "Keep running when logged out", in a system-wide installation
//! (see `enroll.rs`).
//!
//! - **The installation.** The installer offers RemoteSync for everyone on
//!   the computer (in Program Files, which only administrators can change;
//!   it installs the `RemoteSync` service, LocalSystem) or for one user
//!   (no service). The service runs the installed program.
//! - **Each enrolled user's node** is started by the service: it logs the
//!   user on without a password (S4U, `LsaLogonUser`) and starts `remotesync
//!   daemon --service --identity-stdin` with that token, in session 0,
//!   with a process security descriptor that lets the user's other programs
//!   neither open it for more than its name and exit nor change that (the
//!   OWNER RIGHTS entry takes the owner's implicit rights away). It
//!   restarts the node when it ends.
//! - **The device's key** is held by the service, under
//!   `ProgramData\RemoteSync\users\<SID>`, which only SYSTEM and
//!   administrators can read, and handed to the node through a pipe as it
//!   starts. The user's RemoteSync home keeps the certificate and a marker
//!   ([`remotesync_net::identity::HELD_FILE`]) in place of the key.
//! - **Enrolling** is the user's own request over the service's pipe (no
//!   administrator): the service reads the key from the user's home and
//!   writes the marker while impersonating them, so it reaches only what
//!   they can. Leaving puts the key back.
//! - **The console agent**: for the user on the console, the service starts
//!   it in the console session as SYSTEM, which can reach administrator
//!   windows and UAC prompts, and relays between the agent and that user's
//!   node ([`crate::console`]), only for a node the service itself started.
//!   At the sign-in screen, with nobody signed in, the node of the
//!   administrator who turned that on receives it ([`crate::signin`]).
//!   The service holds no network connection; the agent listens to nothing.
//! - **A host device** ([`host`], the program `remotesync-host`): the
//!   service runs the computer's own node, for no user.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

mod agent;
mod client;
mod enrolling;
mod folder;
pub mod host;
mod install;
mod logon;
mod nodes;
mod screen;
mod security;
mod supervisor;
pub mod tasks;

pub use client::{VirtualDisplay, ask_service, connect_console, enroll, leave, virtual_display};
pub use folder::{make_data_dir, make_data_subdir};
pub use screen::at_sign_in_screen;
pub(crate) use security::{account_name, elevation_type, own_sid};
pub use security::{own_pipe_security, owned_by_me};

use crate::cli::ServiceCmd;
use install::{ACCESS, install, manager, stop, uninstall, wait_for_exit};

/// The service's name.
pub const SERVICE: &str = "RemoteSync";
/// Where nodes reach the console agent, and users' apps the service.
const PIPE: &str = r"\\.\pipe\remotesync-console";

/// No console session.
const NO_SESSION: u32 = 0xFFFF_FFFF;

/// The service's records: who's enrolled, their keys, and its log.
pub fn data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("RemoteSync")
}

/// One folder per enrolled user, named for their SID: `user` (their
/// `DOMAIN\name`), `home` (their RemoteSync home), and the device's
/// certificate and key.
fn users_dir() -> PathBuf {
    data_dir().join("users")
}

fn user_dir(sid: &str) -> PathBuf {
    users_dir().join(sid)
}

/// Whether this copy is installed for everyone on the computer: under
/// Program Files, which only administrators can change.
pub fn system_wide() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = exe.display().to_string().to_lowercase();
    ["ProgramW6432", "ProgramFiles"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|p| exe.starts_with(&format!("{}\\", PathBuf::from(p).display()).to_lowercase()))
}

/// Whether the service is installed.
pub fn installed() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE, ServiceAccess::QUERY_STATUS))
        .is_ok()
}

/// This user, as Windows names accounts: `DOMAIN\name` (the computer's
/// name for a local or Microsoft account).
pub fn current_user() -> Option<String> {
    let name = std::env::var("USERNAME").ok()?;
    let domain = std::env::var("USERDOMAIN").ok()?;
    Some(format!(r"{domain}\{name}"))
}

/// Whether the service holds this user's key (they're enrolled).
pub fn enrolled() -> bool {
    remotesync_net::identity::Identity::held(&crate::config::home_dir())
}

/// Whether the service keeps `sid`'s RemoteSync running, from its own
/// records (which administrators and SYSTEM can read).
pub(crate) fn keeps_running(sid: &str) -> bool {
    user_dir(sid).is_dir()
}

/// Whether this process runs in session 0 (a service's, with no desktop).
pub fn in_session_zero() -> bool {
    let mut session = NO_SESSION;
    (unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0) && session == 0
}

/// `remotesync service …`.
pub fn command(cmd: ServiceCmd) -> Result<()> {
    match cmd {
        // Handled in `cli/` (see `cliservice.rs`).
        ServiceCmd::On | ServiceCmd::Off | ServiceCmd::Status => Ok(()),
        ServiceCmd::Run => {
            service_dispatcher::start(SERVICE, ffi_service_main)
                .context("not started by the service manager")?;
            Ok(())
        }
        ServiceCmd::Install => {
            if !system_wide() {
                return Ok(());
            }
            let r = install();
            if let Err(e) = &r {
                log::error!("installing the service: {e:#}");
            }
            r
        }
        ServiceCmd::Uninstall => {
            if !system_wide() || !installed() {
                return Ok(());
            }
            let r = uninstall();
            if let Err(e) = &r {
                log::error!("removing the service: {e:#}");
            }
            r
        }
        ServiceCmd::Stop => {
            // Before an installer replaces the program: the service, and
            // with it every node and console agent, stops (an
            // administrator's installer), and its process is gone before
            // this returns (the installer then finds nothing running).
            if let Ok(s) = manager().and_then(|m| Ok(m.open_service(SERVICE, ACCESS)?)) {
                let pid = s.query_status().ok().and_then(|st| st.process_id);
                stop(&s);
                if let Some(pid) = pid {
                    wait_for_exit(pid, Duration::from_secs(20));
                }
            }
            Ok(())
        }
        ServiceCmd::Start => {
            if enrolled() {
                ask_service(false)?;
            }
            Ok(())
        }
    }
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = supervisor::supervise() {
        log::error!("service: {e:#}");
    }
}

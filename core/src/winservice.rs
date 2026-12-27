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

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, PipeListenerOptions, pipe_mode};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_TOKEN, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LUID, LocalFree,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    KERB_S4U_LOGON, KerbS4ULogon, LSA_STRING, LSA_UNICODE_STRING, LsaDeregisterLogonProcess,
    LsaFreeReturnBuffer, LsaLogonUser, LsaLookupAuthenticationPackage, LsaNtStatusToWinError,
    LsaRegisterLogonProcess, MSV1_0_S4U_LOGON, MsV1_0S4ULogon, SECURITY_LOGON_TYPE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    AllocateLocallyUniqueId, DuplicateTokenEx, GetTokenInformation, PSECURITY_DESCRIPTOR,
    QUOTA_LIMITS, RevertToSelf, SECURITY_ATTRIBUTES, SecurityImpersonation, SetTokenInformation,
    TOKEN_ALL_ACCESS, TOKEN_QUERY, TOKEN_SOURCE, TOKEN_USER, TokenElevationType, TokenPrimary,
    TokenSessionId, TokenUser,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::Pipes::{
    CreatePipe, DisconnectNamedPipe, ImpersonateNamedPipeClient,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess,
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{LoadUserProfileW, PROFILEINFOW, UnloadUserProfile};

pub mod host;

use crate::Locked;
use crate::cli::ServiceCmd;
use crate::console::{Call, Msg, read_frame, write_frame};

/// The service's name.
pub const SERVICE: &str = "RemoteSync";
/// Where nodes reach the console agent, and users' apps the service.
const PIPE: &str = r"\\.\pipe\remotesync-console";
/// SYSTEM may do anything with the pipe; logged-in users may open it to
/// read and write. Who gets what is checked per connection. (Write access
/// to a pipe also lets one add instances of it: clients check that the
/// server is the service, see [`open_pipe`].)
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;AU)";
/// The service's records: SYSTEM and administrators only, inherited by
/// everything in them.
const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// No console session.
const NO_SESSION: u32 = 0xFFFF_FFFF;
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

/// How this process's rights relate to its user's
/// (`TOKEN_ELEVATION_TYPE`): an administrator's programs run with limited
/// ones until Windows asks.
pub(crate) fn elevation_type() -> Option<i32> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = Owned(token);
    let mut kind = 0i32;
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevationType,
            (&raw mut kind).cast(),
            std::mem::size_of::<i32>() as u32,
            &mut len,
        )
    };
    (ok != 0).then_some(kind)
}

/// Whether this process runs in session 0 (a service's, with no desktop).
pub fn in_session_zero() -> bool {
    let mut session = NO_SESSION;
    (unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0) && session == 0
}

/// A pipe connection read and written from two threads at once.
struct Shared(Arc<DuplexPipeStream<pipe_mode::Bytes>>);

impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut r: &DuplexPipeStream<pipe_mode::Bytes> = &self.0;
        r.read(buf)
    }
}

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut w: &DuplexPipeStream<pipe_mode::Bytes> = &self.0;
        w.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let w: &DuplexPipeStream<pipe_mode::Bytes> = &self.0;
        w.flush()
    }
}

/// The node's line to the console agent (see [`crate::console::AgentDesktop`]).
pub fn connect_console() -> Result<(Box<dyn Read + Send>, Box<dyn Write + Send>)> {
    let conn = Arc::new(open_pipe()?);
    Ok((Box::new(Shared(conn.clone())), Box::new(Shared(conn))))
}

/// One request to the service, for this user: done, or why not.
fn ask(call: &Call) -> Result<()> {
    let conn = open_pipe()?;
    let mut w: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
    write_frame(&mut w, call)?;
    match read_frame::<Msg>(&mut w)? {
        Msg::Done => Ok(()),
        Msg::Failed(e) => bail!("{e}"),
        other => bail!("the service answered {other:?}"),
    }
}

/// Asks the service to start this user's RemoteSync now (or, `hold`, not to
/// for a while).
pub fn ask_service(hold: bool) -> Result<()> {
    let user = current_user().context("could not determine the current user")?;
    ask(&if hold {
        Call::HoldNode { user }
    } else {
        Call::StartNode { user }
    })
}

/// Asks the service to keep this user's RemoteSync running when logged out
/// (it takes the device's key into its keeping and starts their node).
pub fn enroll() -> Result<()> {
    let home = crate::config::home_dir();
    ask(&Call::Enroll {
        home: home.display().to_string(),
    })
}

/// Asks the service to stop doing so (it gives the key back).
pub fn leave() -> Result<()> {
    ask(&Call::Leave)
}

/// A virtual display held for this process, while it's kept (remote
/// desktop on a computer with no display turned on).
pub struct VirtualDisplay {
    _conn: DuplexPipeStream<pipe_mode::Bytes>,
}

/// Asks the service for a virtual display of `width`×`height`, for as long
/// as the returned value is kept.
pub fn virtual_display(width: u32, height: u32) -> Result<VirtualDisplay> {
    let conn = open_pipe()?;
    let mut w: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
    write_frame(&mut w, &Call::VirtualDisplay { width, height })?;
    match read_frame::<Msg>(&mut w)? {
        Msg::Done => Ok(VirtualDisplay { _conn: conn }),
        Msg::Failed(e) => bail!("{e}"),
        other => bail!("the service answered {other:?}"),
    }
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

/// The service's pipe, checked to be the service's.
fn open_pipe() -> Result<DuplexPipeStream<pipe_mode::Bytes>> {
    let conn = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path(PIPE)
        .context("RemoteSync's service is not running")?;
    // The service's own pipe, not one another program put up under its
    // name.
    let server = conn.server_process_id()?;
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?
        .open_service(SERVICE, ServiceAccess::QUERY_STATUS)?
        .query_status()?
        .process_id;
    if service != Some(server) {
        bail!("the console pipe does not belong to RemoteSync's service (process {server})");
    }
    Ok(conn)
}

// ───────────────────────────── the service ─────────────────────────────

/// `remotesync service …`.
pub fn command(cmd: ServiceCmd) -> Result<()> {
    match cmd {
        // Handled in `cli.rs` (see `cliservice.rs`).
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
    if let Err(e) = supervise() {
        log::error!("service: {e:#}");
    }
}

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

fn supervise() -> Result<()> {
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

/// A handle closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// The user a token is for, as a SID string.
fn token_user(token: HANDLE) -> Result<String> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    // u64s: TOKEN_USER holds pointers.
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0
    {
        bail!("cannot read the token's user ({})", unsafe {
            GetLastError()
        });
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut s: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        bail!("cannot read the SID");
    }
    let sid = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
    unsafe { LocalFree(s.cast()) };
    Ok(sid)
}

fn process_user(pid: u32) -> Result<String> {
    let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        bail!("cannot open process {pid}");
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
        bail!("cannot read process {pid}'s user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// The SID of the user this process runs as.
pub(crate) fn own_sid() -> Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        bail!("cannot read this process's user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// A pipe only this user (any logon of theirs) and SYSTEM may use.
pub fn own_pipe_security() -> Result<SecurityDescriptor> {
    // Owned by this user (clients check: see [`owned_by_me`]).
    let me = own_sid()?;
    // A host device's node has administrators' commands, not a user's.
    let admins = if host::is() && me == host::SID {
        "(A;;GA;;;BA)"
    } else {
        ""
    };
    let sddl = format!("O:{me}D:P(A;;GA;;;SY)(A;;GA;;;{me}){admins}");
    let sddl = widestring::U16CString::from_str(sddl)?;
    Ok(SecurityDescriptor::deserialize(&sddl)?)
}

/// Whether process `pid` is a node the console agent serves: one the
/// service started, for user `sid`.
fn trusted_node(pid: u32, sid: &str) -> bool {
    NODES.locked().get(sid).is_some_and(|n| n.pid == pid)
}

/// Whether the kernel object behind `handle` (a pipe) is owned by this
/// process's user: one this user's RemoteSync made (see
/// [`own_pipe_security`]), not one another user put up under its name.
pub fn owned_by_me(handle: std::os::windows::io::RawHandle) -> bool {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let err = unsafe {
        GetSecurityInfo(
            handle as HANDLE,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if err != 0 || owner.is_null() {
        return false;
    }
    let mut s: *mut u16 = std::ptr::null_mut();
    let sid = if unsafe { ConvertSidToStringSidW(owner, &mut s) } != 0 {
        let v = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
        unsafe { LocalFree(s.cast()) };
        Some(v)
    } else {
        None
    };
    unsafe { LocalFree(sd.cast()) };
    sid.is_some_and(|sid| own_sid().is_ok_and(|me| me == sid) || host::owns_pipe(&sid))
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
    // Whose session is on the screen: this node's user's, or nobody's (the
    // sign-in screen), which one administrator's node receives.
    let refused = |s: Option<&Screen>| match s {
        // A host device shows whatever is on the screen.
        Some(_) if host::is() => None,
        Some(s) => {
            crate::signin::shown_to(s.user.as_deref(), &user, crate::signin::owner().as_deref())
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
    write_frame(&mut agent.stdin, &first)?;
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
static AGENTS: Mutex<Vec<Arc<Owned>>> = Mutex::new(Vec::new());

/// The computer's screen: the console session, and its user (SID), or
/// nobody at the sign-in screen.
#[derive(Debug, PartialEq, Eq)]
struct Screen {
    session: u32,
    user: Option<String>,
}

/// What is on the computer's screen. `None` between two sessions, and when
/// Windows doesn't say whose it is: never taken for the sign-in screen.
fn screen() -> Option<Screen> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == NO_SESSION {
        return None;
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        let nobody = unsafe { GetLastError() } == ERROR_NO_TOKEN;
        return nobody.then_some(Screen {
            session,
            user: None,
        });
    }
    let token = Owned(token);
    let user = Some(token_user(token.0).ok()?);
    Some(Screen { session, user })
}

/// [`screen`], waiting a few seconds for the next session where one just
/// ended: a refusal would close the viewer's window.
fn settled_screen() -> Option<Screen> {
    for _ in 0..20 {
        if let Some(s) = screen() {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// The console session and its user (SID), if someone's logged in there.
fn console() -> Option<(u32, String)> {
    screen().and_then(|s| Some((s.session, s.user?)))
}

/// Whether the sign-in screen, with nobody signed in, is on the computer's
/// screen (for the console agent: only SYSTEM is told).
pub fn at_sign_in_screen() -> bool {
    screen().is_some_and(|s| s.user.is_none())
}

// ───────────────────────────── nodes ─────────────────────────────

/// A node the service started.
struct Node {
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

    fn end(self) {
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
static NODES: Mutex<BTreeMap<String, Node>> = Mutex::new(BTreeMap::new());

/// When the service may start each user's node again (see `HoldNode`), by
/// SID.
static HELD: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

/// How long an installer gets to replace the program.
const HOLD: Duration = Duration::from_secs(120);

/// A node that ended this soon after starting waits [`BACKOFF`] before the
/// next try.
const QUICK_EXIT: Duration = Duration::from_secs(10);
const BACKOFF: Duration = Duration::from_secs(30);

/// `StartNode` or `HoldNode`, asked by a process of `sid`: for their own
/// node only, and only if enrolled.
fn node_request(sid: &str, hold: bool) -> Result<()> {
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
fn enrolled_sids() -> Vec<String> {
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
fn keep_nodes() {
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
fn ensure_node(sid: &str) -> Result<()> {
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
fn record(sid: &str, name: &str) -> Result<String> {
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

/// A security descriptor from SDDL, freed when dropped.
struct Sd(PSECURITY_DESCRIPTOR);

impl Sd {
    fn new(sddl: &str) -> Result<Sd> {
        let w = widestring::U16CString::from_str(sddl)?;
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                1,
                &mut sd,
                std::ptr::null_mut(),
            )
        } == 0
        {
            bail!("bad security descriptor {sddl} ({})", unsafe {
                GetLastError()
            });
        }
        Ok(Sd(sd))
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// An ANSI string for LSA, borrowing `s` (which must outlive it).
fn lsa_string(s: &[u8]) -> LSA_STRING {
    LSA_STRING {
        Length: s.len() as u16,
        MaximumLength: s.len() as u16,
        Buffer: s.as_ptr() as *mut u8,
    }
}

/// A token for `user` (`DOMAIN\name`) without their password: an S4U logon
/// through LSA, as the service (which holds the TCB privilege this needs).
/// MSV1_0 for an account of this computer (a local or Microsoft account),
/// Kerberos for a domain's.
fn s4u_logon(user: &str) -> Result<Owned> {
    let (domain, name) = user
        .split_once('\\')
        .with_context(|| format!("not DOMAIN\\name: {user}"))?;
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    let local = domain.eq_ignore_ascii_case(&computer);
    let err =
        |what: &str, status: i32| anyhow!("{what} ({})", unsafe { LsaNtStatusToWinError(status) });
    unsafe {
        let process_name = b"RemoteSync";
        let mut lsa: HANDLE = std::ptr::null_mut();
        let mut mode = 0u32;
        let s = LsaRegisterLogonProcess(&lsa_string(process_name), &mut lsa, &mut mode);
        if s != 0 {
            return Err(err("cannot reach LSA", s));
        }
        struct Lsa(HANDLE);
        impl Drop for Lsa {
            fn drop(&mut self) {
                unsafe { LsaDeregisterLogonProcess(self.0) };
            }
        }
        let lsa = Lsa(lsa);
        let package_name: &[u8] = if local {
            b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0"
        } else {
            b"Kerberos"
        };
        let mut package = 0u32;
        let s = LsaLookupAuthenticationPackage(lsa.0, &lsa_string(package_name), &mut package);
        if s != 0 {
            return Err(err("no authentication package", s));
        }
        // The logon structure, followed by its two strings, in one buffer
        // (the strings point into it). MSV1_0_S4U_LOGON and KERB_S4U_LOGON
        // share a layout.
        let name_w: Vec<u16> = name.encode_utf16().collect();
        let domain_w: Vec<u16> = domain.encode_utf16().collect();
        let head = std::mem::size_of::<MSV1_0_S4U_LOGON>();
        let bytes = head + (name_w.len() + domain_w.len()) * 2;
        let mut buf = vec![0u64; bytes.div_ceil(8)];
        let base = buf.as_mut_ptr() as *mut u8;
        let name_at = base.add(head) as *mut u16;
        std::ptr::copy_nonoverlapping(name_w.as_ptr(), name_at, name_w.len());
        let domain_at = name_at.add(name_w.len());
        std::ptr::copy_nonoverlapping(domain_w.as_ptr(), domain_at, domain_w.len());
        let ustr = |p: *mut u16, len: usize| LSA_UNICODE_STRING {
            Length: (len * 2) as u16,
            MaximumLength: (len * 2) as u16,
            Buffer: p,
        };
        if local {
            *(base as *mut MSV1_0_S4U_LOGON) = MSV1_0_S4U_LOGON {
                MessageType: MsV1_0S4ULogon,
                Flags: 0,
                UserPrincipalName: ustr(name_at, name_w.len()),
                DomainName: ustr(domain_at, domain_w.len()),
            };
        } else {
            *(base as *mut KERB_S4U_LOGON) = KERB_S4U_LOGON {
                MessageType: KerbS4ULogon,
                Flags: 0,
                ClientUpn: ustr(name_at, name_w.len()),
                ClientRealm: ustr(domain_at, domain_w.len()),
            };
        }
        let mut source: TOKEN_SOURCE = std::mem::zeroed();
        for (d, s) in source.SourceName.iter_mut().zip(b"RmtSync") {
            *d = *s as _;
        }
        let mut luid: LUID = std::mem::zeroed();
        AllocateLocallyUniqueId(&mut luid);
        source.SourceIdentifier = luid;
        let origin = b"RemoteSync service";
        let mut last = 0;
        // Network first (every user may), then Batch.
        for kind in [SECURITY_LOGON_TYPE::Network, SECURITY_LOGON_TYPE::Batch] {
            let mut profile: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut profile_len = 0u32;
            let mut logon_id: LUID = std::mem::zeroed();
            let mut token: HANDLE = std::ptr::null_mut();
            let mut quotas: QUOTA_LIMITS = std::mem::zeroed();
            let mut sub = 0i32;
            let s = LsaLogonUser(
                lsa.0,
                &lsa_string(origin),
                kind,
                package,
                buf.as_ptr().cast(),
                bytes as u32,
                std::ptr::null(),
                &source,
                &mut profile,
                &mut profile_len,
                &mut logon_id,
                &mut token,
                &mut quotas,
                &mut sub,
            );
            if !profile.is_null() {
                LsaFreeReturnBuffer(profile);
            }
            if s == 0 {
                return Ok(Owned(token));
            }
            last = s;
        }
        Err(err(&format!("cannot log {user} on"), last))
    }
}

/// Loads `user`'s profile (their registry hive, for the node's settings);
/// unloaded with [`UnloadUserProfile`].
fn load_profile(token: &Owned, user: &str) -> Result<HANDLE> {
    let name = user.rsplit('\\').next().unwrap_or(user);
    let mut name = widestring::U16CString::from_str(name)?.into_vec_with_nul();
    let mut info: PROFILEINFOW = unsafe { std::mem::zeroed() };
    info.dwSize = std::mem::size_of::<PROFILEINFOW>() as u32;
    info.dwFlags = 1; // PI_NOUI
    info.lpUserName = name.as_mut_ptr();
    if unsafe { LoadUserProfileW(token.0, &mut info) } == 0 {
        bail!("cannot load {user}'s profile ({})", unsafe {
            GetLastError()
        });
    }
    Ok(info.hProfile)
}

// ───────────────────────────── enrolling ─────────────────────────────

/// Acts as the pipe's client until dropped.
struct AsClient;

impl AsClient {
    fn new(conn: &DuplexPipeStream<pipe_mode::Bytes>) -> Result<AsClient> {
        if unsafe { ImpersonateNamedPipeClient(conn.as_handle().as_raw_handle() as HANDLE) } == 0 {
            bail!("cannot act as the user ({})", unsafe { GetLastError() });
        }
        Ok(AsClient)
    }
}

impl Drop for AsClient {
    fn drop(&mut self) {
        unsafe { RevertToSelf() };
    }
}

/// `sid` (whose request came on `conn`) keeps RemoteSync running: the
/// device's certificate and key, read from `home` as the user, go to the
/// service's records; the user's home keeps the certificate and the
/// marker in place of the key; their node starts.
fn enroll_user(conn: &DuplexPipeStream<pipe_mode::Bytes>, sid: &str, home: &Path) -> Result<()> {
    use remotesync_net::identity::{CERT_FILE, HELD_FILE, KEY_FILE};
    if !system_wide() {
        bail!("RemoteSync is not installed for everyone on this computer");
    }
    if host::is() {
        bail!("this computer is a host device, whose service runs no user's RemoteSync");
    }
    if !home.is_absolute() {
        bail!("not a folder: {}", home.display());
    }
    let user = account_name(sid)?;
    let dir = user_dir(sid);
    let (cert, key) = {
        let _as = AsClient::new(conn)?;
        let cert = std::fs::read_to_string(home.join(CERT_FILE));
        let key = std::fs::read_to_string(home.join(KEY_FILE));
        match (cert, key) {
            (Ok(c), Ok(k)) => (c, k),
            // Enrolled already (the key is here).
            (Ok(c), Err(_)) if dir.join(KEY_FILE).is_file() && home.join(HELD_FILE).exists() => {
                drop(c);
                drop(_as);
                return ensure_node(sid);
            }
            (c, k) => bail!(
                "no device identity in {}: {}",
                home.display(),
                c.err()
                    .or(k.err())
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            ),
        }
    };
    remotesync_net::identity::validate(&cert, &key)?;
    make_private_dir(&dir)?;
    std::fs::write(dir.join("user"), format!("{user}\n"))?;
    std::fs::write(dir.join("home"), format!("{}\n", home.display()))?;
    std::fs::write(dir.join(CERT_FILE), &cert)?;
    std::fs::write(dir.join(KEY_FILE), &key)?;
    {
        let _as = AsClient::new(conn)?;
        std::fs::write(
            home.join(HELD_FILE),
            "This device's key is held by RemoteSync's service (Keep running when logged out).\n",
        )?;
        std::fs::remove_file(home.join(KEY_FILE))?;
    }
    log::info!("enrolled {user} ({sid})");
    HELD.locked().retain(|(u, _)| u != sid);
    ensure_node(sid)
}

/// `sid` no longer keeps RemoteSync running: their node ends, and the key
/// goes back to their home (written as the user).
fn leave_user(conn: &DuplexPipeStream<pipe_mode::Bytes>, sid: &str) -> Result<()> {
    use remotesync_net::identity::{HELD_FILE, KEY_FILE};
    let dir = user_dir(sid);
    if !dir.is_dir() {
        return Ok(());
    }
    if let Some(n) = NODES.locked().remove(sid) {
        n.end();
    }
    let key = std::fs::read_to_string(dir.join(KEY_FILE))?;
    let home = record(sid, "home")?;
    let home = PathBuf::from(home.trim());
    {
        let _as = AsClient::new(conn)?;
        remotesync_net::identity::write_private(&home.join(KEY_FILE), key.as_bytes())?;
        let _ = std::fs::remove_file(home.join(HELD_FILE));
    }
    std::fs::remove_dir_all(&dir)?;
    // The sign-in screen was reached through the node that ended.
    if crate::signin::owner().as_deref() == Some(sid)
        && let Err(e) = crate::signin::forget()
    {
        log::warn!("turning off the sign-in screen's setting: {e:#}");
    }
    log::info!("took {sid} out");
    Ok(())
}

/// As an administrator, at uninstall: every enrolled user's key goes back
/// to their home.
fn give_back_all() {
    use remotesync_net::identity::{HELD_FILE, KEY_FILE};
    for sid in enrolled_sids() {
        let dir = user_dir(&sid);
        let back = || -> Result<()> {
            let key = std::fs::read_to_string(dir.join(KEY_FILE))?;
            let home = PathBuf::from(record(&sid, "home")?.trim());
            remotesync_net::identity::write_private(&home.join(KEY_FILE), key.as_bytes())?;
            let _ = std::fs::remove_file(home.join(HELD_FILE));
            Ok(())
        };
        match back() {
            Ok(()) => log::info!("gave {sid}'s key back"),
            Err(e) => log::warn!("giving {sid}'s key back: {e:#}"),
        }
    }
}

/// An account's `DOMAIN\name`, by SID.
pub(crate) fn account_name(sid: &str) -> Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
    let w = widestring::U16CString::from_str(sid)?;
    let mut psid: PSID = std::ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut psid) } == 0 {
        bail!("bad SID {sid}");
    }
    let mut name = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            psid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    unsafe { LocalFree(psid.cast()) };
    if ok == 0 {
        bail!("no account for {sid} ({})", unsafe { GetLastError() });
    }
    Ok(format!(
        r"{}\{}",
        String::from_utf16_lossy(&domain[..domain_len as usize]),
        String::from_utf16_lossy(&name[..name_len as usize])
    ))
}

/// `dir` and the service's folders above it, made with [`DATA_SDDL`].
fn make_private_dir(dir: &Path) -> Result<()> {
    private_dir(dir, DATA_SDDL)
}

/// `dir` made with the permissions `sddl`, and the service's folders above
/// it with [`DATA_SDDL`].
fn private_dir(dir: &Path, sddl: &str) -> Result<()> {
    for d in [data_dir(), users_dir()] {
        if d != dir {
            make_dir(&d, DATA_SDDL)?;
        }
    }
    make_dir(dir, sddl)
}

fn make_dir(d: &Path, sddl: &str) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    if d.is_dir() {
        return Ok(());
    }
    let sd = Sd::new(sddl)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let w = widestring::U16CString::from_os_str(d.as_os_str())?;
    if unsafe { CreateDirectoryW(w.as_ptr(), &sa) } == 0 && !d.is_dir() {
        bail!("cannot make {} ({})", d.display(), unsafe {
            GetLastError()
        });
    }
    Ok(())
}

struct Agent {
    process: Owned,
    stdin: std::fs::File,
    stdout: std::fs::File,
}

/// One agent starts at a time: its pipe ends are inheritable while it does.
static SPAWNING: Mutex<()> = Mutex::new(());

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

// ───────────────────────────── installing ─────────────────────────────

fn manager() -> Result<ServiceManager> {
    Ok(ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?)
}

const ACCESS: ServiceAccess = ServiceAccess::QUERY_STATUS
    .union(ServiceAccess::START)
    .union(ServiceAccess::STOP)
    .union(ServiceAccess::CHANGE_CONFIG)
    .union(ServiceAccess::DELETE);

/// Waits up to `limit` for process `pid` to exit.
fn wait_for_exit(pid: u32, limit: Duration) {
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    let process = Owned(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) });
    if !process.0.is_null() {
        unsafe { WaitForSingleObject(process.0, limit.as_millis() as u32) };
    }
}

fn stop(service: &windows_service::service::Service) {
    if service.stop().is_err() {
        return; // not running
    }
    for _ in 0..50 {
        if service
            .query_status()
            .is_ok_and(|s| s.current_state == ServiceState::Stopped)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// As an administrator (the installer, for everyone on the computer): the
/// service installed, or updated to this program, and started; nodes of
/// enrolled users start again with it.
fn install() -> Result<()> {
    make_private_dir(&users_dir())?;
    forget_tasks();
    // Earlier builds' service: its copy of the program, version and
    // records, beside this program (an earlier build, finding them, would
    // count its user enrolled and remove the service as they leave).
    if let Some(dir) = std::env::current_exe()?.parent() {
        let _ = std::fs::remove_file(dir.join("remotesync-service.exe"));
        let _ = std::fs::remove_file(dir.join("version"));
        let _ = std::fs::remove_dir_all(dir.join("users"));
    }
    if host::is() {
        host::create()?;
    }
    let manager = manager()?;
    let existing = manager.open_service(SERVICE, ACCESS).ok();
    if let Some(s) = &existing {
        stop(s);
    }
    let info = ServiceInfo {
        name: SERVICE.into(),
        display_name: "RemoteSync".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec!["service".into(), "run".into()],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = match existing {
        Some(s) => {
            s.change_config(&info)?;
            s
        }
        None => {
            let s = manager.create_service(&info, ACCESS)?;
            s.set_description(if host::is() {
                "Lets authorized devices view and control this computer through RemoteSync."
            } else {
                "Runs RemoteSync for users who keep it running when logged out, and gives \
                 it the keyboard and mouse of the user on the screen."
            })?;
            s
        }
    };
    service.start(&[] as &[&std::ffi::OsStr])?;
    // Windows asks about the firewall only for programs started on a
    // desktop: never for the nodes, which then get no connection they
    // didn't start (no direct paths, no LAN connections to them).
    if let Err(e) = firewall(true) {
        log::warn!("firewall: {e:#}");
    }
    log::info!("installed the service");
    Ok(())
}

/// As an administrator (the uninstaller): every key back to its user's
/// home, the service removed with its records.
fn uninstall() -> Result<()> {
    let manager = manager()?;
    if let Ok(s) = manager.open_service(SERVICE, ACCESS) {
        stop(&s);
        s.delete()?;
    }
    if host::is() {
        host::remove();
    } else {
        give_back_all();
    }
    let _ = firewall(false);
    let _ = crate::signin::forget();
    let _ = std::fs::remove_dir_all(users_dir());
    log::info!("removed the service");
    Ok(())
}

/// The scheduled tasks earlier builds ran nodes from (`\RemoteSync\…`).
fn forget_tasks() {
    use std::os::windows::process::CommandExt;
    let Ok(out) = std::process::Command::new("schtasks.exe")
        .args(["/Query", "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(name) = line.split(',').next().map(|n| n.trim_matches('"')) else {
            continue;
        };
        if name.starts_with(r"\RemoteSync\") {
            let _ = std::process::Command::new("schtasks.exe")
                .args(["/Delete", "/TN", name, "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            log::info!("removed the task {name}");
        }
    }
}

/// The firewall rule letting connections in to the installed program (all
/// network profiles, as others such as Parsec do): put in place again, or
/// taken out.
fn firewall(allow: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const RULE: &str = "name=RemoteSync (service)";
    let netsh = |args: &[&str]| {
        std::process::Command::new("netsh.exe")
            .args(["advfirewall", "firewall"])
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    };
    let _ = netsh(&["delete", "rule", RULE]);
    if !allow {
        return Ok(());
    }
    let program = format!("program={}", std::env::current_exe()?.display());
    let out = netsh(&[
        "add",
        "rule",
        RULE,
        "dir=in",
        "action=allow",
        &program,
        "enable=yes",
        "profile=any",
    ])?;
    if !out.status.success() {
        bail!("netsh: {}", String::from_utf8_lossy(&out.stdout).trim());
    }
    Ok(())
}

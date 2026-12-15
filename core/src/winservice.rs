//! Windows: "Keep running when signed out" (see `enroll.rs`).
//!
//! - **Each enrolled user's node** runs from startup as that user: a
//!   scheduled task, `\RemoteSync\<user>`, runs `remotesync daemon --service`
//!   without a stored password (S4U logon), with the user's own files and
//!   rights. It runs in session 0, which has no desktop.
//! - **The supervisor**, the `RemoteSync` service (LocalSystem), gives that
//!   node the keyboard and mouse: for the user on the console, it starts the
//!   **console agent** in the console session as SYSTEM, which can reach
//!   administrator windows and UAC prompts, and relays between the agent and
//!   that user's node ([`crate::console`]). It holds no keys and doesn't
//!   touch the network. The agent listens to nothing: its only line is its
//!   stdin and stdout, to the service.
//! - SYSTEM never runs a file the user could replace: enrolling (as an
//!   administrator) copies the program to `Program Files\RemoteSync`, and
//!   the service and the agent run that copy.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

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
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SECURITY_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_QUERY, TOKEN_USER, TokenPrimary, TokenSessionId,
    TokenUser,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, DisconnectNamedPipe};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess,
    GetCurrentProcessId, GetExitCodeProcess, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};

use crate::Locked;
use crate::cli::ServiceCmd;
use crate::console::{Call, Msg, read_frame, write_frame};

/// The service's name.
pub const SERVICE: &str = "RemoteSync";
/// Where nodes reach the console agent.
const PIPE: &str = r"\\.\pipe\remotesync-console";
/// SYSTEM may do anything with the pipe; signed-in users may open it to
/// read and write. Who gets the agent is checked per connection. (Write
/// access to a pipe also lets one add instances of it: nodes check that
/// the server is the service, see [`connect_console`].)
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;AU)";
/// No console session.
const NO_SESSION: u32 = 0xFFFF_FFFF;

/// The service's folder: the program it runs, its log, and who's enrolled.
/// Under Program Files, so only administrators can change what SYSTEM runs.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("RemoteSync")
}

fn service_exe() -> PathBuf {
    data_dir().join("remotesync-service.exe")
}

/// Who's enrolled: a file each, named for the user.
fn users_dir() -> PathBuf {
    data_dir().join("users")
}

fn user_file(user: &str) -> PathBuf {
    users_dir().join(task_part(user))
}

/// `DOMAIN\name` as part of a file or task name.
fn task_part(user: &str) -> String {
    user.chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn task_name(user: &str) -> String {
    format!(r"\RemoteSync\{}", task_part(user))
}

/// This user, as Windows names accounts: `DOMAIN\name` (the computer's
/// name for a local or Microsoft account).
pub fn current_user() -> Option<String> {
    let name = std::env::var("USERNAME").ok()?;
    let domain = std::env::var("USERDOMAIN").ok()?;
    Some(format!(r"{domain}\{name}"))
}

/// The build the service's copy is (see [`stale`]).
fn version_file() -> PathBuf {
    data_dir().join("version")
}

/// Whether the service runs another build than this one (an update came
/// since enrolling): enrolling again brings it up to date.
pub fn stale() -> bool {
    std::fs::read_to_string(version_file()).map_or(true, |v| v.trim() != crate::cli::build())
}

/// Whether `user` is enrolled (the service installed, and them in it).
pub fn enrolled(user: &str) -> bool {
    user_file(user).is_file() && service_exe().is_file()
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

/// Asks the service to start this user's RemoteSync that runs from startup
/// (or, `hold`, not to for a while).
pub fn ask_service(hold: bool) -> Result<()> {
    let user = current_user().context("can't tell which user this is")?;
    let conn = open_pipe()?;
    let mut w: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
    let call = if hold {
        Call::HoldNode { user }
    } else {
        Call::StartNode { user }
    };
    write_frame(&mut w, &call)?;
    match read_frame::<Msg>(&mut w)? {
        Msg::Done => Ok(()),
        Msg::Failed(e) => bail!("{e}"),
        other => bail!("the service answered {other:?}"),
    }
}

/// The service's pipe, checked to be the service's.
fn open_pipe() -> Result<DuplexPipeStream<pipe_mode::Bytes>> {
    let conn = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path(PIPE)
        .context("RemoteSync's service isn't running")?;
    // The service's own pipe, not one another program put up under its
    // name.
    let server = conn.server_process_id()?;
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?
        .open_service(SERVICE, ServiceAccess::QUERY_STATUS)?
        .query_status()?
        .process_id;
    if service != Some(server) {
        bail!("the console pipe isn't RemoteSync's service's (process {server})");
    }
    Ok(conn)
}

/// Asks this user's daemon to quit (over their own control socket: no
/// administrator needed), and waits for it to be gone.
fn stop_node() {
    let home = crate::config::home_dir();
    if crate::api::client::running(&home).as_deref() != Some("daemon") {
        return;
    }
    let _ = crate::ipc::request(&home, &crate::ipc::IpcRequest::Quit);
    for _ in 0..50 {
        if crate::api::client::running(&home).is_none() {
            // And its file let go of.
            std::thread::sleep(Duration::from_millis(500));
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ───────────────────────────── the agent ─────────────────────────────

/// `remotesync agent`: the console's desktop, for the service's line on
/// stdin and stdout, until the service closes it.
pub fn run_agent() -> Result<()> {
    remotesync_input::follow_input_desktop();
    let desktop = remotesync_input::open()?;
    log::info!("console agent: serving");
    let r = crate::console::serve(&*desktop, std::io::stdin().lock(), std::io::stdout());
    log::info!("console agent: done");
    r
}

// ───────────────────────────── the service ─────────────────────────────

/// `remotesync service …`.
pub fn command(cmd: ServiceCmd) -> Result<()> {
    match cmd {
        ServiceCmd::Run => {
            service_dispatcher::start(SERVICE, ffi_service_main)
                .context("not started by the service manager")?;
            Ok(())
        }
        ServiceCmd::Enroll { user } => {
            let r = enroll(&user);
            if let Err(e) = &r {
                log::error!("enrolling {user}: {e:#}");
            }
            r
        }
        ServiceCmd::Stop => {
            // Not started again while the installer works (then `start`).
            if let Err(e) = ask_service(true) {
                log::debug!("holding: {e:#}");
            }
            stop_node();
            Ok(())
        }
        ServiceCmd::Start => {
            if current_user().is_some_and(|u| enrolled(&u)) {
                ask_service(false)?;
            }
            Ok(())
        }
        ServiceCmd::Leave => match current_user() {
            Some(user) if enrolled(&user) => elevated(&format!("unenroll --user \"{user}\"")),
            _ => Ok(()),
        },
        ServiceCmd::Unenroll { user } => {
            let r = unenroll(&user);
            if let Err(e) = &r {
                log::error!("unenrolling {user}: {e:#}");
            }
            r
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
    log::info!("service: running ({})", env!("CARGO_PKG_VERSION"));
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
                    log::warn!("console agent: {e:#}");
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
        bail!("can't read the token's user ({})", unsafe {
            GetLastError()
        });
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut s: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        bail!("can't read the SID");
    }
    let sid = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
    unsafe { LocalFree(s.cast()) };
    Ok(sid)
}

fn process_user(pid: u32) -> Result<String> {
    let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        bail!("can't open process {pid}");
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
        bail!("can't read process {pid}'s user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// The SID of the user this process runs as.
fn own_sid() -> Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        bail!("can't read this process's user");
    }
    let token = Owned(token);
    token_user(token.0)
}

/// A pipe only this user (any logon of theirs) and SYSTEM may use.
pub fn own_pipe_security() -> Result<SecurityDescriptor> {
    // Owned by this user (clients check: see [`owned_by_me`]).
    let me = own_sid()?;
    let sddl = format!("O:{me}D:P(A;;GA;;;SY)(A;;GA;;;{me})");
    let sddl = widestring::U16CString::from_str(sddl)?;
    Ok(SecurityDescriptor::deserialize(&sddl)?)
}

/// Whether a token's user is in the Administrators group (also when the
/// group is only for denying, as in a filtered token under UAC).
fn token_is_admin(token: HANDLE) -> bool {
    use windows_sys::Win32::Security::{TOKEN_GROUPS, TokenGroups};
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, TokenGroups, std::ptr::null_mut(), 0, &mut len) };
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    if unsafe { GetTokenInformation(token, TokenGroups, buf.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return false;
    }
    let groups = unsafe { &*(buf.as_ptr() as *const TOKEN_GROUPS) };
    let list =
        unsafe { std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize) };
    list.iter().any(|g| {
        let mut s: *mut u16 = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(g.Sid, &mut s) } == 0 {
            return false;
        }
        let sid = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
        unsafe { LocalFree(s.cast()) };
        sid == "S-1-5-32-544"
    })
}

/// Whether this process's user is an administrator.
pub fn i_am_admin() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = Owned(token);
    token_is_admin(token.0)
}

fn process_is_admin(pid: u32) -> bool {
    let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        return false;
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = Owned(token);
    token_is_admin(token.0)
}

/// As SYSTEM: the key in Windows' administrators' file, which its ssh server
/// reads only if just SYSTEM and Administrators may change it.
fn add_admin_key(file: &Path, key: &str) -> Result<String> {
    use std::os::windows::process::CommandExt;
    if !file.parent().is_some_and(Path::is_dir) {
        bail!("no OpenSSH server here ({} is missing)", file.display());
    }
    let done = crate::sshkey::add_key(file, key)?;
    let out = std::process::Command::new("icacls.exe")
        .arg(file)
        .args([
            "/inheritance:r",
            "/grant",
            "*S-1-5-18:F",
            "/grant",
            "*S-1-5-32-544:F",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if !out.status.success() {
        bail!(
            "setting its permissions: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(done.replace("Added the key to", "to"))
}

/// From an administrator's node: asks the service to add `key` to Windows'
/// administrators' file.
pub fn add_admin_key_via_service(key: &str) -> Result<String> {
    let user = current_user().context("can't tell which user this is")?;
    let conn = open_pipe()?;
    let mut w: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
    write_frame(
        &mut w,
        &Call::AdminKey {
            user,
            key: key.to_string(),
        },
    )?;
    match read_frame::<Msg>(&mut w)? {
        Msg::Text(Some(done)) => Ok(done),
        Msg::Failed(e) => bail!("{e}"),
        other => bail!("the service answered {other:?}"),
    }
}

/// Whether process `pid` is a node the console agent serves: in session 0
/// (started by the service's task, not from a desktop), running the
/// service's copy of the program.
fn trusted_node(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut session = NO_SESSION;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 || session != 0 {
        return false;
    }
    let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        return false;
    }
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.0, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return false;
    }
    let image = String::from_utf16_lossy(&buf[..len as usize]);
    image.eq_ignore_ascii_case(&service_exe().display().to_string())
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
    sid.is_some_and(|sid| own_sid().is_ok_and(|me| me == sid))
}

/// The console session and its user (SID), if someone's signed in there.
fn console() -> Option<(u32, String)> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == NO_SESSION {
        return None;
    }
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        return None; // nobody signed in (the sign-in screen)
    }
    let token = Owned(token);
    Some((session, token_user(token.0).ok()?))
}

/// A node connected: if it's the console user's, starts an agent there and
/// relays until either ends or the console changes hands.
fn relay(conn: DuplexPipeStream<pipe_mode::Bytes>) -> Result<()> {
    let pid = conn.client_process_id()?;
    let user = process_user(pid)?;
    let mut conn = conn;
    let first: Call = {
        let mut r: &DuplexPipeStream<pipe_mode::Bytes> = &conn;
        read_frame(&mut r)?
    };
    match &first {
        // The console agent drives administrator windows and UAC prompts:
        // only for the user's RemoteSync that runs from startup (session
        // 0, the service's copy, which only administrators can change),
        // not any program of theirs.
        Call::Hello { .. } if !trusted_node(pid) => {
            log::warn!("console agent: refused process {pid} of {user}: not RemoteSync's");
            write_frame(
                &mut conn,
                &Msg::Failed("only RemoteSync running from startup gets the console".into()),
            )?;
            return Ok(());
        }
        Call::Hello { .. } => {}
        // Windows' ssh server reads administrators' keys from one file,
        // for every administrator: only an administrator's own node may add
        // to it (the user's RemoteSync from startup, for their account).
        Call::AdminKey { user: name, key } => {
            let answer = if !trusted_node(pid) {
                Msg::Failed("only RemoteSync running from startup may".into())
            } else if account_sid(name).ok().as_deref() != Some(user.as_str()) {
                Msg::Failed("not your account".into())
            } else if !process_is_admin(pid) {
                Msg::Failed(format!("{name} isn't an administrator"))
            } else {
                match add_admin_key(Path::new(crate::sshkey::ADMIN_FILE), key) {
                    Ok(done) => {
                        log::info!("ssh: added a key for {name} to the administrators' file");
                        Msg::Text(Some(done))
                    }
                    Err(e) => Msg::Failed(format!("{e:#}")),
                }
            };
            write_frame(&mut conn, &answer)?;
            return Ok(());
        }
        Call::StartNode { user: name } | Call::HoldNode { user: name } => {
            let hold = matches!(first, Call::HoldNode { .. });
            let answer = match node_request(name, &user, hold) {
                Ok(()) => Msg::Done,
                Err(e) => Msg::Failed(format!("{e:#}")),
            };
            write_frame(&mut conn, &answer)?;
            return Ok(());
        }
        _ => {
            write_frame(&mut conn, &Msg::Failed("say hello first".into()))?;
            return Ok(());
        }
    }
    let (session, console_user) = match console() {
        Some((s, u)) if u == user => (s, u),
        _ => {
            let _ = write_frame(
                &mut conn,
                &Msg::Failed("this user isn't on the computer's screen now".into()),
            );
            return Ok(());
        }
    };
    log::info!("console agent: for {console_user} in session {session}");
    let mut agent = spawn_agent(session)?;
    // The node's hello, read above, is the agent's.
    write_frame(&mut agent.stdin, &first)?;
    let conn = Arc::new(conn);
    let process = Arc::new(agent.process);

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
    // The console changing hands (switch user, sign out) ends it too.
    loop {
        if unsafe { WaitForSingleObject(process.0, 500) } == WAIT_OBJECT_0 {
            break;
        }
        if console().map(|(s, _)| s) != Some(session) {
            log::info!("console agent: the console changed hands");
            unsafe { TerminateProcess(process.0, 1) };
            break;
        }
    }
    // The node then reconnects (to the agent for whoever's there now).
    unsafe { DisconnectNamedPipe(conn.as_handle().as_raw_handle() as HANDLE) };
    let _ = answers.join();
    let _ = calls.join();
    Ok(())
}

/// When the service may start each user's node again (see `HoldNode`).
static HELD: Mutex<Vec<(String, std::time::Instant)>> = Mutex::new(Vec::new());

/// How long an installer gets to replace the program.
const HOLD: Duration = Duration::from_secs(120);

/// `StartNode` or `HoldNode` for `name`, asked by a process of `sid`: only
/// for one's own account, and only if enrolled.
fn node_request(name: &str, sid: &str, hold: bool) -> Result<()> {
    if account_sid(name)? != sid {
        bail!("not your RemoteSync");
    }
    if !user_file(name).is_file() {
        bail!("{name} doesn't keep RemoteSync running");
    }
    let mut held = HELD.locked();
    held.retain(|(u, _)| u != name);
    if hold {
        held.push((name.to_string(), std::time::Instant::now() + HOLD));
        log::info!("holding {name}'s RemoteSync (being updated)");
        return Ok(());
    }
    drop(held);
    log::info!("starting {name}'s RemoteSync");
    schtasks(&["/Run", "/TN", &task_name(name)])
}

/// Everyone enrolled (`DOMAIN\\name` each).
fn enrolled_users() -> Vec<String> {
    std::fs::read_dir(users_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Keeps each enrolled user's RemoteSync running: starts their task again
/// now and then (running it while it runs does nothing), unless held.
fn keep_nodes() {
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let users = enrolled_users();
        let now = std::time::Instant::now();
        HELD.locked().retain(|(_, until)| *until > now);
        for user in users {
            if HELD.locked().iter().any(|(u, _)| *u == user) {
                continue;
            }
            if let Err(e) = schtasks(&["/Run", "/TN", &task_name(&user)]) {
                log::warn!("keeping {user}'s RemoteSync running: {e:#}");
            }
        }
    }
}

/// An account's SID, by name (`DOMAIN\name`).
fn account_sid(name: &str) -> Result<String> {
    use windows_sys::Win32::Security::{LookupAccountNameW, SID_NAME_USE};
    let wname = widestring::U16CString::from_str(name)?;
    let mut sid = vec![0u64; 16];
    let mut sid_len = (sid.len() * 8) as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    if unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            wname.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    } == 0
    {
        bail!("no account {name} ({})", unsafe { GetLastError() });
    }
    let mut s: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid.as_mut_ptr().cast(), &mut s) } == 0 {
        bail!("can't read {name}'s SID");
    }
    let out = unsafe { widestring::U16CStr::from_ptr_str(s) }.to_string_lossy();
    unsafe { LocalFree(s.cast()) };
    Ok(out)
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
            bail!("can't open the service's token ({})", GetLastError());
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
            bail!("can't copy the service's token ({})", GetLastError());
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
                "can't move the token to session {session} ({})",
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
            bail!("can't make the agent's pipes");
        }
        let (in_r, in_w) = (Owned(in_r), Owned(in_w));
        if CreatePipe(&mut out_r, &mut out_w, &sa, 0) == 0 {
            bail!("can't make the agent's pipes");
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
            bail!("can't start the console agent ({})", GetLastError());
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

// ───────────────────────────── enrolling ─────────────────────────────

/// Runs `remotesync service <args>` as an administrator (Windows asks):
/// waits for it, and fails if it did.
pub fn elevated(args: &str) -> Result<()> {
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    const ERROR_CANCELLED: u32 = 1223;
    let exe = std::env::current_exe()?;
    let verb = widestring::U16CString::from_str("runas")?;
    let file = widestring::U16CString::from_os_str(exe.as_os_str())?;
    let params = widestring::U16CString::from_str(format!("service {args}"))?;
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let e = GetLastError();
            if e == ERROR_CANCELLED {
                bail!("Not changed: no administrator");
            }
            bail!("couldn't ask for an administrator ({e})");
        }
        let process = Owned(info.hProcess);
        WaitForSingleObject(process.0, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(process.0, &mut code);
        if code != 0 {
            bail!(
                "it didn't work: see {}",
                data_dir().join("remotesync.log").display()
            );
        }
    }
    Ok(())
}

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

/// As an administrator: the service installed (or updated to this
/// version), and `user`'s RemoteSync run from startup.
fn enroll(user: &str) -> Result<()> {
    let manager = manager()?;
    let existing = manager.open_service(SERVICE, ACCESS).ok();
    if let Some(s) = &existing {
        stop(s);
    }
    std::fs::create_dir_all(users_dir())?;
    // Users' RemoteSync runs this copy too: ended while it's replaced.
    for u in enrolled_users() {
        let _ = schtasks(&["/End", "/TN", &task_name(&u)]);
    }
    // The stopped service's agents let go of the file as they end.
    let exe = std::env::current_exe()?;
    let mut copied = std::fs::copy(&exe, service_exe());
    for _ in 0..20 {
        if copied.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
        copied = std::fs::copy(&exe, service_exe());
    }
    copied.context("copying RemoteSync for the service")?;
    std::fs::write(version_file(), crate::cli::build())?;
    let info = ServiceInfo {
        name: SERVICE.into(),
        display_name: "RemoteSync".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: service_exe(),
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
            s.set_description(
                "Gives the keyboard and mouse to RemoteSync for the user on the screen, \
                 for users who keep it running when signed out.",
            )?;
            s
        }
    };
    service.start(&[] as &[&std::ffi::OsStr])?;

    std::fs::write(user_file(user), format!("{user}\n"))?;
    // Every enrolled user's task runs the service's copy (which only
    // administrators can change: the console agent trusts it, see
    // `relay`), and starts again now.
    for u in enrolled_users() {
        make_task(&u)?;
        schtasks(&["/Run", "/TN", &task_name(&u)])?;
    }
    log::info!("enrolled {user}");
    Ok(())
}

/// `user`'s task, running the service's copy of the program.
fn make_task(user: &str) -> Result<()> {
    let xml = task_xml(user, &service_exe().display().to_string());
    let file = std::env::temp_dir().join(format!("remotesync-task-{}.xml", std::process::id()));
    // Task Scheduler reads UTF-16 with a byte order mark.
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(&file, bytes)?;
    let made = schtasks(&[
        "/Create",
        "/TN",
        &task_name(user),
        "/XML",
        &file.display().to_string(),
        "/F",
    ]);
    let _ = std::fs::remove_file(&file);
    made
}

/// As an administrator: `user`'s RemoteSync no longer runs from startup;
/// the last one out removes the service.
fn unenroll(user: &str) -> Result<()> {
    let name = task_name(user);
    let _ = schtasks(&["/End", "/TN", &name]);
    let _ = schtasks(&["/Delete", "/TN", &name, "/F"]);
    let _ = std::fs::remove_file(user_file(user));
    log::info!("unenrolled {user}");
    let others = std::fs::read_dir(users_dir())
        .map(|d| d.count())
        .unwrap_or(0);
    if others == 0 {
        let manager = manager()?;
        if let Ok(s) = manager.open_service(SERVICE, ACCESS) {
            stop(&s);
            s.delete()?;
        }
        // The running service's file goes once it has stopped.
        let _ = std::fs::remove_file(service_exe());
        let _ = std::fs::remove_file(version_file());
        log::info!("removed the service");
    }
    Ok(())
}

fn schtasks(args: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "schtasks {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The task: at startup, as `user` without a stored password (S4U), runs
/// `exe daemon --service`, restarted if it fails, never stopped for time.
fn task_xml(user: &str, exe: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>RemoteSync for {user}, from startup (RemoteSync: Settings, Keep running when signed out).</Description>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger><Enabled>true</Enabled></BootTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>S4U</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>daemon --service</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(user),
        exe = xml_escape(exe),
    )
}

//! Asking the service, over its pipe: for this user's node, for the console
//! agent, and for a virtual display.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode};
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use super::{PIPE, SERVICE, current_user};
use crate::console::{Call, Msg, read_frame, write_frame};

/// A pipe connection read and written from two threads at once.
pub(super) struct Shared(pub(super) Arc<DuplexPipeStream<pipe_mode::Bytes>>);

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

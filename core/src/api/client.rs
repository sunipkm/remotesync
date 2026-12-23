//! A front end's side of the user's running RemoteSync (the daemon, or the
//! app): [`super::call`]'s commands and the [`super::events`] stream, over
//! the local control socket (see `ipc.rs`), which admits only this user.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Res;
use super::events::Update;
use crate::ipc::{IpcRequest, IpcResponse};

/// What's running for this user, if anything: `daemon` or `app`.
pub fn running(home: &Path) -> Option<String> {
    let mut conn = crate::ipc::connect(home)?;
    let r = ask(&mut conn, &IpcRequest::Hello).ok()?;
    Some(r.message)
}

/// The build the running RemoteSync is (see `IpcRequest::Build`); an older
/// one, without the request, answers with an error.
pub fn build(home: &Path) -> Option<std::result::Result<String, String>> {
    let mut conn = crate::ipc::connect(home)?;
    Some(
        ask(&mut conn, &IpcRequest::Build)
            .and_then(|r| if r.ok { Ok(r.message) } else { Err(r.message) }),
    )
}

fn ask(conn: &mut interprocess::local_socket::Stream, req: &IpcRequest) -> Res<IpcResponse> {
    serde_json::from_str(&ask_line(conn, req)?).map_err(|e| e.to_string())
}

/// Sends `req`, returns the answer's line.
fn ask_line(conn: &mut interprocess::local_socket::Stream, req: &IpcRequest) -> Res<String> {
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    conn.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(&*conn)
        .read_line(&mut reply)
        .map_err(|e| e.to_string())?;
    if reply.is_empty() {
        return Err("RemoteSync closed the connection".into());
    }
    Ok(reply)
}

/// The user's daemon, reached over the control socket.
#[derive(Clone)]
pub struct Remote {
    home: PathBuf,
}

impl Remote {
    pub fn new(home: &Path) -> Remote {
        Remote {
            home: home.to_path_buf(),
        }
    }

    /// Runs the command `cmd` there (one connection each: commands may take
    /// a while, and don't hold each other up). Blocking.
    pub fn call(&self, cmd: &str, args: Value) -> Res<Value> {
        let mut conn = crate::ipc::connect(&self.home)
            .ok_or_else(|| "RemoteSync is not running".to_string())?;
        let line = ask_line(
            &mut conn,
            &IpcRequest::Engine {
                name: cmd.into(),
                proofs: crate::proof::make(&crate::proof::from_json(&args)),
                args,
            },
        )?;
        let r: crate::ipc::EngineResponse =
            serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if r.ok { Ok(r.value) } else { Err(r.message) }
    }

    /// Calls `each` with every update, from the current state on, until the
    /// daemon goes away (returns then). Blocking.
    pub fn subscribe(&self, mut each: impl FnMut(Update)) -> Res<()> {
        let mut conn = crate::ipc::connect(&self.home)
            .ok_or_else(|| "RemoteSync is not running".to_string())?;
        let mut line = serde_json::to_string(&IpcRequest::Subscribe).map_err(|e| e.to_string())?;
        line.push('\n');
        conn.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        conn.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(&conn);
        let mut first = String::new();
        reader.read_line(&mut first).map_err(|e| e.to_string())?;
        let r: IpcResponse = serde_json::from_str(&first).map_err(|e| e.to_string())?;
        if !r.ok {
            return Err(r.message);
        }
        let mut l = String::new();
        loop {
            l.clear();
            match reader.read_line(&mut l) {
                Ok(0) | Err(_) => return Ok(()),
                Ok(_) => match serde_json::from_str::<Update>(&l) {
                    Ok(u) => each(u),
                    Err(e) => log::warn!("an update from RemoteSync: {e}"),
                },
            }
        }
    }
}

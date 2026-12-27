//! The command's side of the relay (see [`super::relay`]).

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use super::Rule;
use super::relay::{read_chunk, write_chunk};
use crate::node::Node;

/// Sends `req` and reads the one-line answer (byte by byte: what
/// follows is the relay's).
pub(crate) fn ask<C: Read + Write>(conn: &mut C, req: &crate::ipc::IpcRequest) -> Result<()> {
    ask_message(conn, req).map(|_| ())
}

/// [`ask`], with the answer's message.
pub(crate) fn ask_message<C: Read + Write>(
    conn: &mut C,
    req: &crate::ipc::IpcRequest,
) -> Result<String> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    conn.write_all(line.as_bytes())?;
    conn.flush()?;
    let mut reply = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if conn.read(&mut b)? == 0 {
            bail!("RemoteSync closed the connection");
        }
        if b[0] == b'\n' {
            break;
        }
        reply.push(b[0]);
    }
    let r: crate::ipc::IpcResponse = serde_json::from_slice(&reply)?;
    if !r.ok {
        bail!("{}", r.message);
    }
    Ok(r.message)
}

/// `remotesync tunnel` through the running app or daemon: stdin and
/// stdout joined to `port` on `device`. False if none is running.
pub fn tunnel(home: &Path, device: &str, port: u16) -> Result<bool> {
    let Some(mut conn) = crate::ipc::connect(home) else {
        return Ok(false);
    };
    ask(
        &mut conn,
        &crate::ipc::IpcRequest::Tunnel {
            device: device.into(),
            port,
        },
    )?;
    let conn = Arc::new(conn);
    {
        let conn = conn.clone();
        std::thread::spawn(move || {
            let mut c = &*conn;
            let mut stdin = std::io::stdin().lock();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match stdin.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if write_chunk(&mut c, buf.get(..n).unwrap_or_default()).is_err() {
                            return;
                        }
                    }
                    _ => break,
                }
            }
            let _ = write_chunk(&mut c, &[]);
        });
    }
    let mut c = &*conn;
    let mut stdout = std::io::stdout().lock();
    loop {
        let d = read_chunk(&mut c)?;
        if d.is_empty() {
            break;
        }
        stdout.write_all(&d)?;
        stdout.flush()?;
    }
    Ok(true)
}

/// `remotesync forward` through the running app or daemon: runs until
/// the command is stopped, printing what the forwards say. False if
/// none is running.
pub fn forward(home: &Path, rules: Vec<Rule>) -> Result<bool> {
    let Some(mut conn) = crate::ipc::connect(home) else {
        return Ok(false);
    };
    ask(&mut conn, &crate::ipc::IpcRequest::Forward { rules })?;
    loop {
        let d = read_chunk(&mut conn)?;
        if d.is_empty() {
            bail!("RemoteSync stopped");
        }
        println!("{}", String::from_utf8_lossy(&d));
    }
}

/// `remotesync tunnel` with no app or daemon running: this process
/// reaches the device itself.
pub async fn tunnel_here(node: &Arc<Node>, device: &str, port: u16) -> Result<()> {
    let stream = node.tunnel_to(device, port).await?;
    let (mut rd, mut wr) = tokio::io::split(stream);
    let up = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut wr).await;
        let _ = wr.shutdown().await;
    });
    let mut stdout = tokio::io::stdout();
    let _ = tokio::io::copy(&mut rd, &mut stdout).await;
    let _ = stdout.flush().await;
    up.abort();
    Ok(())
}

/// `remotesync forward` with no app or daemon running: this process
/// serves (forwards to other devices need it reachable) until Ctrl+C.
pub async fn forward_here(node: &Arc<Node>, rules: Vec<Rule>) -> Result<()> {
    if let Err(e) = node.start_server().await {
        log::warn!("not reachable for forwards to other devices: {e:#}");
    }
    node.start_tunnels();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let tasks: Vec<_> = rules
        .into_iter()
        .map(|rule| {
            let node = node.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let text = rule.to_string();
                if let Err(e) = node.run_forward(rule, tx.clone()).await {
                    let _ = tx.send(format!("{text}: {e:#}"));
                }
            })
        })
        .collect();
    drop(tx);
    loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(l) => println!("{l}"),
                None => break,
            },
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    for t in tasks {
        t.abort();
    }
    Ok(())
}

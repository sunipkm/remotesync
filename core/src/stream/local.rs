//! The stream socket (`<home>/stream.sock`): programs on this device hand
//! records and files to their streams' outboxes (the protocol is
//! `remotesync_stream::proto`). One thread per program; the socket is in
//! RemoteSync's home, which only its user may enter.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Weak};

use anyhow::{Result, anyhow, bail};
use remotesync_stream::proto::{self, Reply, Request};
use remotesync_stream::unix::FdReader;

use super::Clock;
use super::outbox::{FileData, Outbox};
use crate::Locked;
use crate::node::Node;

impl Node {
    /// Listens on the stream socket.
    pub(super) fn start_stream_socket(self: &Arc<Self>) {
        let path = self.home.join(proto::SOCKET_FILE);
        // One left by a run that ended without removing it.
        if UnixStream::connect(&path).is_err() {
            let _ = std::fs::remove_file(&path);
        }
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                log::warn!("stream socket {}: {e}", path.display());
                return;
            }
        };
        let me = Arc::downgrade(self);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let me = me.clone();
                std::thread::spawn(move || {
                    let mut reply = conn.try_clone();
                    if let Err(e) = serve(&me, conn)
                        && let Ok(r) = reply.as_mut()
                    {
                        let why = format!("{e:#}");
                        log::info!("stream socket: {why}");
                        let _ =
                            r.write_all(&proto::frame(&Reply::Error { why }).unwrap_or_default());
                    }
                });
            }
        });
    }
}

/// Why a program speaking version `protocol` is refused, if it is.
fn version_refusal(protocol: u32) -> Option<String> {
    (protocol != proto::PROTOCOL).then(|| {
        format!(
            "this program supports version {protocol} of the stream protocol, and RemoteSync version {}: update {}",
            proto::PROTOCOL,
            if protocol < proto::PROTOCOL {
                "the program's remotesync-stream library"
            } else {
                "RemoteSync"
            }
        )
    })
}

pub(crate) fn answer(sock: &UnixStream, reply: &Reply) -> Result<()> {
    (&*sock).write_all(&proto::frame(reply)?)?;
    Ok(())
}

/// One program's connection.
fn serve(node: &Weak<Node>, conn: UnixStream) -> Result<()> {
    let mut r = FdReader::new(conn);
    let open = match r.message::<Request>()? {
        Some(Request::Open(open)) => open,
        Some(Request::Consume { protocol }) => {
            if let Some(why) = version_refusal(protocol) {
                answer(r.socket(), &Reply::Refused { why })?;
                return Ok(());
            }
            return super::handover::serve_consumer(node, r);
        }
        Some(Request::Provide { protocol }) => {
            if let Some(why) = version_refusal(protocol) {
                return answer(r.socket(), &Reply::Refused { why });
            }
            return crate::bus::serve_provider(node, r);
        }
        Some(Request::Follow {
            protocol,
            device,
            topics,
            every_ms,
        }) => {
            if let Some(why) = version_refusal(protocol) {
                return answer(r.socket(), &Reply::Refused { why });
            }
            return crate::bus::serve_client(node, r, &device, topics, every_ms);
        }
        Some(Request::Caller { protocol, from }) => {
            if let Some(why) = version_refusal(protocol) {
                return answer(r.socket(), &Reply::Refused { why });
            }
            let node = node.upgrade().ok_or_else(|| anyhow!("stopping"))?;
            let caller = node.tunnel_caller(from);
            return answer(r.socket(), &Reply::Caller { caller });
        }
        _ => bail!("expected a stream's opening first"),
    };
    if let Some(why) = version_refusal(open.protocol) {
        answer(r.socket(), &Reply::Refused { why })?;
        return Ok(());
    }
    let outbox: Result<Arc<Outbox>> = (|| {
        let node = node.upgrade().ok_or_else(|| anyhow!("stopping"))?;
        let device = node
            .config
            .locked()
            .find_device(&open.device)
            .ok_or_else(|| anyhow!("no device {:?}", open.device))?;
        node.stream_outbox(&open, &device)
    })();
    let ob = match outbox {
        Ok(ob) => ob,
        Err(e) => {
            answer(
                r.socket(),
                &Reply::Refused {
                    why: format!("{e:#}"),
                },
            )?;
            return Ok(());
        }
    };
    answer(
        r.socket(),
        &Reply::Opened {
            protocol: proto::PROTOCOL,
            memory: ob.def.memory,
        },
    )?;
    // Its stream stays open while this program is connected.
    let _feeding = ob.feed();
    let records = ob.is_records();
    // The clock, looked at now and then (not for every record).
    let mut clock = (Clock::here(open.gps_clock), std::time::Instant::now());
    let mut clock_now = || {
        if clock.1.elapsed().as_secs() > 60 {
            clock = (Clock::here(open.gps_clock), std::time::Instant::now());
        }
        clock.0
    };
    let now = || chrono::Utc::now().timestamp_millis();
    while let Some(req) = r.message::<Request>()? {
        match req {
            Request::Record { time_ms, len } => {
                if !records {
                    bail!("a record on a stream of files");
                }
                if len > proto::RECORD_MAX {
                    bail!("a record of {len} bytes");
                }
                let mut data = vec![0; len as usize];
                r.read_exact(&mut data)?;
                ob.push_record(time_ms.unwrap_or_else(now), clock_now(), data)?;
            }
            Request::File {
                path,
                time_ms,
                len,
                fd,
            } => {
                if records {
                    bail!("a file on a stream of records");
                }
                super::relative_path(&path)?;
                let data = if fd {
                    let fd = r
                        .take_fd()
                        .ok_or_else(|| anyhow!("{path}: no file descriptor"))?;
                    FileData::of(std::fs::File::from(fd))?
                } else {
                    if len > proto::INLINE_MAX {
                        bail!("{path}: {len} bytes; hand it over as a file descriptor");
                    }
                    let mut data = vec![0; len as usize];
                    r.read_exact(&mut data)?;
                    FileData::Bytes(data.into())
                };
                ob.push_file(path, time_ms.unwrap_or_else(now), clock_now(), len, data)?;
            }
            Request::Flush => answer(r.socket(), &Reply::Flushed)?,
            Request::Open(_)
            | Request::Consume { .. }
            | Request::Provide { .. }
            | Request::Follow { .. }
            | Request::Caller { .. } => bail!("one stream per connection"),
        }
    }
    Ok(())
}

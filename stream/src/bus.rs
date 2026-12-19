//! Live values and commands between devices: a program offers named topics
//! and commands through the local RemoteSync daemon, and programs on other
//! devices follow the topics and call the commands through theirs.
//!
//! - [`Provider`]: the program that offers them, one per device. It is told
//!   which topics are wanted, so that it does nothing while nobody follows.
//! - [`Client`]: a program that follows another device. Only the latest
//!   value of each topic travels, at a limited rate, so a slow connection
//!   shows the present and not a backlog. What must not be lost is a stream
//!   ([`crate::Stream`]).
//!
//! The device that is reached decides what a caller receives and may call:
//! Topics and Commands of its capabilities, by the beginning of the name.
//! RemoteSync does not interpret topics, values or commands.

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::other;
use crate::proto::{self, Reply, Request};
use crate::unix::FdReader;

/// Largest value of a topic: its JSON and its data.
pub const VALUE_MAX: u32 = 16 << 20;
/// Largest arguments, or result, of a command, as JSON.
pub const ARGS_MAX: usize = 48 << 10;

/// A message about topics and commands: between a program and the daemon,
/// and between devices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Message {
    /// To the provider: the topics that someone follows, by the beginning
    /// of their names (the empty text: all). Each time, the provider sends
    /// the latest value of all of them.
    Wanted { topics: Vec<String> },
    /// A topic's value: `json` bytes of JSON follow, then `data` bytes.
    Value {
        topic: String,
        time_ms: i64,
        json: u32,
        data: u32,
    },
    /// Runs a command; answered by `Result` with the same `id`.
    Call {
        id: u64,
        command: String,
        args: Value,
        /// The person or program that asks, as the calling program states.
        by: String,
        /// The calling device's name, stated by the device that is reached.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        device: String,
    },
    Result {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// To the client: whether the device is connected, and has a provider.
    State {
        connected: bool,
        provider: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// Between devices, first: what the caller follows.
    Follow { topics: Vec<String>, every_ms: u64 },
}

impl Message {
    pub fn result(id: u64, r: Result<Value, String>) -> Message {
        let (ok, error) = match r {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        Message::Result { id, ok, error }
    }

    /// The bytes that follow the message: of a value, its JSON and data.
    pub fn follows(&self) -> io::Result<(usize, usize)> {
        match self {
            Message::Value { json, data, .. } => {
                if json.checked_add(*data).is_none_or(|n| n > VALUE_MAX) {
                    return Err(other("a value is too large"));
                }
                Ok((*json as usize, *data as usize))
            }
            _ => Ok((0, 0)),
        }
    }
}

/// A topic's value.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    pub topic: String,
    /// Unix milliseconds.
    pub time_ms: i64,
    /// JSON.
    pub value: Vec<u8>,
    /// What accompanies it, such as the pixels of a preview.
    pub data: Vec<u8>,
}

impl Published {
    /// As sent: the message, and what follows it.
    pub fn frame(&self) -> io::Result<Vec<u8>> {
        let len = |v: &[u8]| u32::try_from(v.len()).map_err(other);
        let m = Message::Value {
            topic: self.topic.clone(),
            time_ms: self.time_ms,
            json: len(&self.value)?,
            data: len(&self.data)?,
        };
        m.follows()?;
        let mut out = proto::frame(&m)?;
        out.extend_from_slice(&self.value);
        out.extend_from_slice(&self.data);
        Ok(out)
    }
}

/// Reads a message, and the value it announces.
pub fn read(r: &mut FdReader) -> io::Result<Option<(Message, Option<Published>)>> {
    let Some(m) = r.message::<Message>()? else {
        return Ok(None);
    };
    let (json, data) = m.follows()?;
    let published = match &m {
        Message::Value { topic, time_ms, .. } => {
            let (mut value, mut bytes) = (vec![0; json], vec![0; data]);
            r.read_exact(&mut value)?;
            r.read_exact(&mut bytes)?;
            Some(Published {
                topic: topic.clone(),
                time_ms: *time_ms,
                value,
                data: bytes,
            })
        }
        _ => None,
    };
    Ok(Some((m, published)))
}

/// Opens the stream socket with `request`.
fn open(socket: &std::path::Path, request: &Request) -> io::Result<(FdReader, Writer)> {
    let sock = UnixStream::connect(socket)?;
    let writer = Writer(Arc::new(Mutex::new(sock.try_clone()?)));
    writer.write(&proto::frame(request)?)?;
    let mut r = FdReader::new(sock);
    match r.message::<Reply>()? {
        Some(Reply::Bus { .. }) => Ok((r, writer)),
        // An earlier daemon does not know the request.
        Some(Reply::Error { why }) if why.contains("unknown variant") => Err(other(
            "RemoteSync on this device does not support live topics: update it",
        )),
        Some(Reply::Refused { why } | Reply::Error { why }) => Err(other(why)),
        Some(_) => Err(other("unexpected reply")),
        None => Err(other("the daemon closed the connection")),
    }
}

#[derive(Clone)]
struct Writer(Arc<Mutex<UnixStream>>);

impl Writer {
    fn write(&self, frame: &[u8]) -> io::Result<()> {
        let s = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        io::Write::write_all(&mut &*s, frame)
    }
}

// ---------------------------------------------------------------- provider

/// What a provider is asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// These topics are followed now, by the beginning of their names (none:
    /// no topic). The latest value of each is to be sent, also of those
    /// followed before.
    Wanted(Vec<String>),
    /// A command, answered with [`Offer::answer`].
    Call {
        id: u64,
        command: String,
        args: Value,
        by: String,
        device: String,
    },
}

/// The program that offers this device's topics and commands.
pub struct Provider {
    reader: FdReader,
    offer: Offer,
}

/// Sends a provider's values and answers; cloned for other threads.
#[derive(Clone)]
pub struct Offer(Writer);

impl Provider {
    /// Registers with the daemon at [`crate::socket_path`].
    pub fn open() -> io::Result<Provider> {
        Provider::open_at(&crate::socket_path())
    }

    pub fn open_at(socket: &std::path::Path) -> io::Result<Provider> {
        let (reader, w) = open(
            socket,
            &Request::Provide {
                protocol: proto::PROTOCOL,
            },
        )?;
        Ok(Provider {
            reader,
            offer: Offer(w),
        })
    }

    pub fn offer(&self) -> Offer {
        self.offer.clone()
    }

    /// The next request; none once the daemon ends.
    pub fn receive(&mut self) -> io::Result<Option<Asked>> {
        loop {
            match read(&mut self.reader)? {
                None => return Ok(None),
                Some((Message::Wanted { topics }, _)) => return Ok(Some(Asked::Wanted(topics))),
                Some((
                    Message::Call {
                        id,
                        command,
                        args,
                        by,
                        device,
                    },
                    _,
                )) => {
                    return Ok(Some(Asked::Call {
                        id,
                        command,
                        args,
                        by,
                        device,
                    }));
                }
                // A later version's: not for this one.
                Some(_) => {}
            }
        }
    }
}

impl Offer {
    /// Sends a topic's value. It reaches those who follow the topic.
    pub fn value(&self, p: &Published) -> io::Result<()> {
        self.0.write(&p.frame()?)
    }

    /// Answers a command with its result, or why there is none.
    pub fn answer(&self, id: u64, r: Result<Value, String>) -> io::Result<()> {
        let mut frame = proto::frame(&Message::result(id, r))?;
        if frame.len() > ARGS_MAX {
            let why = "The result is too large to send".to_string();
            frame = proto::frame(&Message::result(id, Err(why)))?;
        }
        self.0.write(&frame)
    }
}

// ---------------------------------------------------------------- client

/// What a client receives.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Whether the device is connected, and whether a program there offers
    /// topics and commands. The daemon connects again by itself.
    State {
        connected: bool,
        provider: bool,
        why: Option<String>,
    },
    Value(Published),
    /// The answer to the call with this number.
    Result {
        id: u64,
        result: Result<Value, String>,
    },
}

/// A program that follows the topics of another device.
pub struct Client {
    reader: FdReader,
    caller: Caller,
}

/// Calls commands of the device; cloned for other threads.
#[derive(Clone)]
pub struct Caller {
    writer: Writer,
    next: Arc<AtomicU64>,
}

impl Client {
    /// Follows the topics of `device` (its name or ID) that begin with one
    /// of `topics` (the empty text: all), each at most every `every_ms`.
    pub fn open(device: &str, topics: &[&str], every_ms: u64) -> io::Result<Client> {
        Client::open_at(&crate::socket_path(), device, topics, every_ms)
    }

    pub fn open_at(
        socket: &std::path::Path,
        device: &str,
        topics: &[&str],
        every_ms: u64,
    ) -> io::Result<Client> {
        let (reader, writer) = open(
            socket,
            &Request::Follow {
                protocol: proto::PROTOCOL,
                device: device.into(),
                topics: topics.iter().map(|t| t.to_string()).collect(),
                every_ms,
            },
        )?;
        let next = Arc::new(AtomicU64::new(1));
        Ok(Client {
            reader,
            caller: Caller { writer, next },
        })
    }

    pub fn caller(&self) -> Caller {
        self.caller.clone()
    }

    /// The next update; none once the daemon ends.
    pub fn receive(&mut self) -> io::Result<Option<Update>> {
        loop {
            return Ok(Some(match read(&mut self.reader)? {
                None => return Ok(None),
                Some((_, Some(p))) => Update::Value(p),
                Some((Message::Result { id, ok, error }, _)) => Update::Result {
                    id,
                    result: match error {
                        Some(e) => Err(e),
                        None => Ok(ok.unwrap_or(Value::Null)),
                    },
                },
                Some((
                    Message::State {
                        connected,
                        provider,
                        why,
                    },
                    _,
                )) => Update::State {
                    connected,
                    provider,
                    why,
                },
                Some(_) => continue,
            }));
        }
    }
}

impl Caller {
    /// Calls a command for `by` (a person or program): the number that its
    /// answer, an [`Update::Result`], carries. Every call is answered, also
    /// when the device is not connected.
    pub fn call(&self, command: &str, args: Value, by: &str) -> io::Result<u64> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let frame = proto::frame(&Message::Call {
            id,
            command: command.into(),
            args,
            by: by.into(),
            device: String::new(),
        })?;
        if frame.len() > ARGS_MAX {
            return Err(other("the arguments are too large"));
        }
        self.writer.write(&frame)?;
        Ok(id)
    }
}

//! Why a connection or a transfer failed, in words for the user.

use crate::{sync, transport};

/// The most telling reason a connection attempt failed, across all of a
/// device's addresses. Ordered: a refusal anywhere means the machine is up
/// but RemoteSync isn't listening, the clearest thing to tell the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ConnectFailure {
    Other,
    Timeout,
    Refused,
    /// No protocol version both speak.
    Version,
}

impl ConnectFailure {
    pub(super) fn of(e: &anyhow::Error) -> ConnectFailure {
        use std::io::ErrorKind::*;
        if transport::is_version_mismatch(e) {
            return ConnectFailure::Version;
        }
        let mut timeout = false;
        for cause in e.chain() {
            if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    ConnectionRefused => return ConnectFailure::Refused,
                    TimedOut | HostUnreachable | NetworkUnreachable => timeout = true,
                    _ => {}
                }
            }
        }
        if timeout || format!("{e:#}").contains("timed out") {
            ConnectFailure::Timeout
        } else {
            ConnectFailure::Other
        }
    }
}

/// A user-facing description of why a transfer stopped. Raw transport
/// errors ("peer closed connection without sending TLS close_notify")
/// mean nothing to users; they all amount to "the connection dropped".
pub fn describe_failure(e: &anyhow::Error, peer: &str) -> String {
    for cause in e.chain() {
        if let Some(abort) = cause.downcast_ref::<sync::Abort>() {
            return match abort {
                sync::Abort::Local => "Cancelled".into(),
                sync::Abort::Remote => format!("Cancelled by {peer}"),
            };
        }
    }
    for cause in e.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            match io.kind() {
                UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected => {
                    return format!("Connection to {peer} lost");
                }
                TimedOut => return format!("Connection to {peer} timed out"),
                ConnectionRefused => return format!("{peer} refused the connection"),
                _ => {}
            }
        }
        if remotesync_net::transport::is_connection_lost(cause) {
            return format!("Connection to {peer} lost");
        }
    }
    let text = format!("{e:#}");
    let lower = text.to_lowercase();
    if lower.contains("close_notify") || lower.contains("connection lost") || lower.contains("eof")
    {
        return format!("Connection to {peer} lost");
    }
    if lower.contains("timed out") {
        return format!("Connection to {peer} timed out");
    }
    // Protocol-level rejections arrive as "rejected: <reason>".
    match text.strip_prefix("rejected: ") {
        Some("declined") => format!("Declined by {peer}"),
        Some(reason) => format!("Declined by {peer}: {reason}"),
        None => text,
    }
}

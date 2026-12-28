//! Tests of how failures are told apart.

use super::failure::ConnectFailure;
use crate::Locked;
use anyhow::anyhow;

#[test]
fn connect_failures_are_classified() {
    let refused = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
        .context("QUIC: QUIC handshake timed out; TCP");
    assert_eq!(ConnectFailure::of(&refused), ConnectFailure::Refused);
    let timeout = anyhow!("TCP connect timed out").context("QUIC: QUIC handshake timed out; TCP");
    assert_eq!(ConnectFailure::of(&timeout), ConnectFailure::Timeout);
    assert_eq!(
        ConnectFailure::of(&anyhow!("tls alert")),
        ConnectFailure::Other
    );
    // One refusal among several addresses wins: the machine is up.
    assert_eq!(
        ConnectFailure::Timeout.max(ConnectFailure::Refused),
        ConnectFailure::Refused
    );
}

/// A command such as `tunnel` leaves the chat history closed, for the
/// RemoteSync that starts while it runs.
#[tokio::test]
async fn a_command_without_chats_leaves_the_history_closed() {
    let home = tempfile::tempdir().unwrap();
    let node =
        super::Node::new(home.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    node.config.locked().chat_keep_days = 1;
    let history = home.path().join("chat").join("chat.redb");

    node.leaves_chats
        .store(true, std::sync::atomic::Ordering::Relaxed);
    node.chat_retry_failed("peer");
    node.chat_apply_retention();
    assert!(!history.exists());

    node.leaves_chats
        .store(false, std::sync::atomic::Ordering::Relaxed);
    node.chat_retry_failed("peer");
    assert!(history.exists());
}

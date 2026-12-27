//! Tests of how failures are told apart.

use super::failure::ConnectFailure;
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

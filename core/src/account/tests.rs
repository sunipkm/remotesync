//! Tests of the presence sent to the server.

use super::*;

/// An introduction asked for before this device's presence has gone to
/// the server is held (the server would refuse it), once each.
#[test]
fn introductions_wait_for_the_presence() {
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let node = Node::new(dir.path().to_path_buf(), rt.handle().clone()).unwrap();
    node.introduce("k1".into());
    node.introduce("k2".into());
    node.introduce("k1".into());
    assert_eq!(node.account.locked().held_introductions, ["k1", "k2"]);
    // A new connection to the server starts without presence again.
    node.account.locked().presence_sent = true;
    node.introduce("k3".into());
    assert_eq!(
        node.account.locked().held_introductions,
        ["k1", "k2"],
        "sent, not held"
    );
}

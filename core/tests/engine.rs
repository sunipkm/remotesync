//! The engine interface over the control socket, as the app uses it with a
//! daemon: commands, their errors, and the update stream.
//!
//! `cargo test -p remotesync-core --test engine`
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::mpsc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::api::client::{self, Remote};
use remotesync_core::api::events::{Hub, Update};
use remotesync_core::ipc;
use remotesync_core::node::{Node, UiEvent};
use serde_json::json;

#[test]
fn engine_over_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let node = Node::new(home.clone(), rt.handle().clone()).unwrap();
    node.config.locked().name = "daemon-box".into();
    node.save_config().unwrap();

    let ipc::Claim::Primary(listener) = ipc::claim(&home) else {
        panic!("couldn't claim the socket");
    };
    let hub = Hub::start(node.clone());
    ipc::serve(listener, node.clone(), Some(hub));

    assert_eq!(client::running(&home).as_deref(), Some("daemon"));
    let remote = Remote::new(&home);

    // A command and its answer.
    let state = remote.call("get_state", json!(null)).unwrap();
    assert_eq!(state["settings"]["name"], "daemon-box");
    let storage = remote.call("chat_storage", json!({})).unwrap();
    assert!(storage["messages"].is_u64());

    // Arguments in camelCase; changes land in the daemon's node.
    let mut settings = state["settings"].clone();
    settings["name"] = json!("renamed-box");
    remote
        .call("save_settings", json!({ "settings": settings }))
        .unwrap();
    assert_eq!(node.name(), "renamed-box");

    // Errors come back as sentences.
    let e = remote.call("no_such_thing", json!({})).unwrap_err();
    assert!(e.contains("no command"), "{e}");
    let e = remote.call("cancel_transfer", json!({})).unwrap_err();
    assert!(e.contains("cancel_transfer"), "{e}");
    let e = remote
        .call("transfer_place", json!({ "id": 99 }))
        .unwrap_err();
    assert!(e.contains("Nothing to show"), "{e}");

    // Updates: the state first, then events as they happen.
    let (tx, rx) = mpsc::channel();
    let r = remote.clone();
    std::thread::spawn(move || {
        let _ = r.subscribe(|u| {
            let _ = tx.send(u);
        });
    });
    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let Update::State { state } = first else {
        panic!("expected the state first, got {first:?}");
    };
    assert_eq!(state["settings"]["name"], "renamed-box");

    node.push_ui_event(UiEvent::OpenTransfers);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left).expect("no event") {
            Update::Event {
                event: UiEvent::OpenTransfers,
            } => break,
            _ => continue,
        }
    }
}

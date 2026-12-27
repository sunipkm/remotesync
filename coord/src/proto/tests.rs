//! Tests of the messages as JSON.

use super::*;

fn device(key: &str, cert: &str) -> DeviceInfo {
    DeviceInfo {
        key: key.into(),
        cert: cert.into(),
        name: "a".into(),
        platform: String::new(),
        cli: false,
        host: false,
        asleep: false,
        away: false,
        status: DeviceStatus::Approved,
        online: false,
        addr: None,
        last_seen_ms: 0,
        role: Role::Both,
        caps: None,
        user: false,
        manager: None,
        access: None,
    }
}

/// Fields at their default are left out, and read back the same.
#[test]
fn defaults_are_left_out() {
    let d = device("k", "c");
    let json = serde_json::to_string(&d).unwrap();
    assert_eq!(
        json,
        r#"{"key":"k","cert":"c","name":"a","status":"approved"}"#
    );
    assert_eq!(serde_json::from_str::<DeviceInfo>(&json).unwrap(), d);
}

/// Each certificate crosses a connection once, and comes back whole.
#[test]
fn certificates_are_sent_once() {
    let list = |certs: &[(&str, &str)]| ServerMsg::Devices {
        devices: certs.iter().map(|(k, c)| device(k, c)).collect(),
    };
    let (mut server, mut device) = (Certs::default(), Certs::default());
    let mut round = |sent: ServerMsg| {
        let mut m = sent.clone();
        server.strip(&mut m);
        let wire = serde_json::to_string(&m).unwrap();
        let mut got: ServerMsg = serde_json::from_str(&wire).unwrap();
        device.fill(&mut got);
        assert_eq!(got, sent);
        wire
    };
    assert!(round(list(&[("a", "ca")])).contains("ca"));
    let wire = round(list(&[("a", "ca"), ("b", "cb")]));
    assert!(!wire.contains("ca") && wire.contains("cb"), "{wire}");
    // A changed certificate is sent again.
    assert!(round(list(&[("a", "ca2")])).contains("ca2"));
}

/// A minor version adds message kinds and optional fields: an older
/// side must still read what it knows, and skip the rest.
#[test]
fn newer_messages_and_fields_are_tolerated() {
    let m: ServerMsg = serde_json::from_str(r#"{"t":"something_new","x":1}"#).unwrap();
    assert_eq!(m, ServerMsg::Unknown);
    let m: ClientMsg = serde_json::from_str(r#"{"t":"something_new"}"#).unwrap();
    assert_eq!(m, ClientMsg::Unknown);
    let m: ServerMsg =
        serde_json::from_str(r#"{"t":"key_created","id":"0a0b0c0d","added_later":true}"#).unwrap();
    assert_eq!(
        m,
        ServerMsg::KeyCreated {
            id: "0a0b0c0d".into()
        }
    );
    let info: ServerInfo =
        serde_json::from_str(r#"{"protocol":"1.5","protocol_min_major":1,"relay_url":null}"#)
            .unwrap();
    assert_eq!(info.protocol, Version::new(1, 5));
    assert_eq!(
        PROTOCOL.agree(Window {
            current: info.protocol,
            min_major: 1
        }),
        Ok(Version::new(1, 5))
    );
}

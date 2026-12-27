//! A managing device and its fleet.

use remotesync_coord::proto::{ClientMsg, Role, ServerMsg};

use super::{devices, server, start_device_with_key};

/// A manager (Manage, protocol 1.4), here a NAS in a service
/// account: it enrolls its fleet with its own keys and configures it,
/// within the fleet only.
#[tokio::test(flavor = "multi_thread")]
async fn a_managing_device_runs_its_fleet_and_nothing_else() {
    use remotesync_coord::caps::{Accept, Caps, Entry, Gets, Who};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let welcome = |m: &ServerMsg| match m {
        ServerMsg::Welcome { me, .. } => Some(me.clone()),
        _ => None,
    };
    let refused = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };
    running
        .app
        .admin(Request::CreateService { name: "lab".into() })
        .unwrap();
    let svc = running.app.db.account_by_login("lab").unwrap().unwrap();
    let key_of = |issued: String| issued.split_whitespace().next().unwrap().to_string();
    let mut nas = start_device_with_key(
        &public,
        "lab-nas",
        Some(key_of(
            running
                .app
                .admin(Request::CreateKey {
                    account: svc.id,
                    name: "lab-nas-key".into(),
                    hours: 1,
                    role: Role::Receiver,
                    manage: true,
                })
                .unwrap(),
        )),
    );
    let nas_me = nas.wait(welcome).await;
    let nas_id = remotesync_coord::ids::device_id(&nas_me).unwrap();
    // A plain managed device beside it, not in its fleet.
    let mut other = start_device_with_key(
        &public,
        "other-box",
        Some(key_of(
            running
                .app
                .admin(Request::CreateKey {
                    account: svc.id,
                    name: "other-key".into(),
                    hours: 1,
                    role: Role::Sender,
                    manage: false,
                })
                .unwrap(),
        )),
    );
    let other_me = other.wait(welcome).await;

    // The NAS creates a key for an instrument: entries name only the fleet.
    let fleet_caps = |gets: Gets| Caps {
        send: true,
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(nas_id.clone()),
            gets,
            extra: Default::default(),
        }]),
        ..Caps::default()
    };
    let create = |id: &str, caps: Caps| ClientMsg::CreateKey {
        id: id.into(),
        label: format!("key-{id}"),
        hours: 1,
        hash: remotesync_coord::keys::hash("s3cret"),
        role: Role::Sender,
        caps: Some(caps),
    };
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            manage: true,
            ..fleet_caps(Gets::default())
        },
    ));
    assert!(nas.wait(refused).await.contains("Manage"));
    // Remote Desktop is the sponsor's to give, as SSH In.
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            desktop: remotesync_coord::caps::Desktop::View,
            ..fleet_caps(Gets::default())
        },
    ));
    assert!(nas.wait(refused).await.contains("Remote Desktop"));
    nas.client.send(create(
        "0e0e0e0e",
        Caps {
            accept: Accept::Selection(vec![Entry {
                who: Who::Person(svc.id),
                gets: Gets::default(),
                extra: Default::default(),
            }]),
            send: true,
            ..Caps::default()
        },
    ));
    assert!(nas.wait(refused).await.contains("people"));
    // A capability this server doesn't know (from a newer app): refused,
    // not signed.
    let mut newer = fleet_caps(Gets::default());
    newer.extra.insert("radio".into(), serde_json::json!(true));
    nas.client.send(create("0d0d0d0d", newer));
    assert!(nas.wait(refused).await.contains("radio"));
    nas.client
        .send(create("0f0f0f0f", fleet_caps(Gets::default())));
    nas.wait(|m| matches!(m, ServerMsg::KeyCreated { .. }).then_some(()))
        .await;
    let mut inst = start_device_with_key(&public, "camera-1", Some("rsk_0f0f0f0f_s3cret".into()));
    let inst_me = inst.wait(welcome).await;
    assert_eq!(inst_me.manager.as_deref(), Some(nas_me.key.as_str()));

    // Its fleet: capabilities set; outside it: refused.
    nas.client.send(ClientMsg::SetCaps {
        key: inst_me.key.clone(),
        caps: fleet_caps(Gets {
            stream_in: true,
            ..Gets::default()
        }),
    });
    nas.wait(|m| {
        devices(m).and_then(|ds| {
            ds.iter()
                .find(|d| d.key == inst_me.key)
                .and_then(|d| d.caps.as_ref()?.peek())
                .filter(|b| matches!(&b.caps.accept, Accept::Selection(es) if es[0].gets.stream_in))
        })
    })
    .await;
    nas.client.send(ClientMsg::SetCaps {
        key: other_me.key.clone(),
        caps: fleet_caps(Gets::default()),
    });
    assert!(nas.wait(refused).await.contains("fleet"));
    // Its own: only Accept entries for its fleet.
    let inst_id = remotesync_coord::ids::device_id(&inst_me).unwrap();
    let own = Caps {
        accept: Accept::Selection(vec![Entry {
            who: Who::Device(inst_id),
            gets: Gets {
                stream_in: true,
                ..Gets::default()
            },
            extra: Default::default(),
        }]),
        stream_in: true,
        ..Caps::preset(Role::Receiver)
    };
    nas.client.send(ClientMsg::SetCaps {
        key: nas_me.key.clone(),
        caps: Caps {
            manage: true,
            ..own.clone()
        },
    });
    nas.wait(|m| {
        devices(m).and_then(|ds| {
            ds.iter()
                .find(|d| d.key == nas_me.key)
                .and_then(|d| d.caps.as_ref()?.peek())
                .filter(|b| matches!(&b.caps.accept, Accept::Selection(es) if es.len() == 1))
        })
    })
    .await;
    nas.client.send(ClientMsg::SetCaps {
        key: nas_me.key.clone(),
        caps: Caps {
            manage: true,
            browse: true,
            ..own
        },
    });
    assert!(nas.wait(refused).await.contains("sponsor"));
    // Removing: its fleet only.
    nas.client.send(ClientMsg::Remove {
        key: other_me.key.clone(),
    });
    assert!(nas.wait(refused).await.contains("user device"));
    nas.client.send(ClientMsg::Remove {
        key: inst_me.key.clone(),
    });
    inst.wait(|m| matches!(m, ServerMsg::Denied { .. }).then_some(()))
        .await;
}

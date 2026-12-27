//! Collaborators: what they see, and invitations.

use remotesync_coord::proto::{ClientMsg, ServerMsg};

use super::{server, sign_in, start_device};

#[tokio::test(flavor = "multi_thread")]
async fn collaborators_see_only_the_devices_that_let_them_in() {
    use remotesync_coord::proto::{Access, Contacts, Guest};
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, public) = server().await;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let mut a = start_device(&public, "alice-laptop");
    sign_in(&mut a, "11:alice").await;
    let mut b = start_device(&public, "bob-desktop");
    sign_in(&mut b, "12:bob").await;

    a.client.send(ClientMsg::Invite {
        login: "bob".into(),
    });
    let alice = b
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_in.first().cloned()))
        .await;
    b.client.send(ClientMsg::Answer {
        account: alice.id,
        accept: true,
    });
    // Bob sees Alice, and her laptop only as chat and offers need it.
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
        })
        .await;
    assert_eq!(seen.name, "");
    assert_eq!(seen.platform, "");
    assert_eq!(seen.last_seen_ms, 0);
    assert!(seen.access.is_none());
    assert!(!seen.cert.is_empty() && seen.user);
    let bob = a
        .wait(|m| contacts(m).and_then(|c| c.accepted.first().map(|x| x.account.clone())))
        .await;

    // Her laptop lets Bob in over SSH: he sees it by name, with that. A
    // person who is not her collaborator is left out.
    a.client.send(ClientMsg::Guests {
        guests: vec![
            Guest {
                account: bob.id,
                access: Access {
                    ssh: true,
                    ports: "5432".into(),
                },
            },
            Guest {
                account: 424242,
                access: Access {
                    ssh: true,
                    ports: String::new(),
                },
            },
        ],
    });
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
                .filter(|d| d.access.is_some())
        })
        .await;
    assert_eq!(seen.name, "alice-laptop");
    assert_eq!(
        seen.access,
        Some(Access {
            ssh: true,
            ports: "5432".into(),
        })
    );

    // Taken back: unnamed again.
    a.client.send(ClientMsg::Guests { guests: vec![] });
    let seen = b
        .wait(|m| {
            contacts(m)
                .and_then(|c| c.accepted.into_iter().find(|x| x.account.id == alice.id))
                .and_then(|x| x.devices.into_iter().find(|d| d.key == a.key()))
                .filter(|d| d.access.is_none())
        })
        .await;
    assert_eq!(seen.name, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invitation_waits_for_someone_who_has_not_signed_in() {
    use remotesync_coord::proto::Contacts;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_running, public) = server().await;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let mut a = start_device(&public, "alice-laptop");
    sign_in(&mut a, "11:alice").await;

    // Carol hasn't signed in: Alice sees the invitation as any other.
    a.client.send(ClientMsg::Invite {
        login: "@carol".into(),
    });
    let carol = a
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_out.first().cloned()))
        .await;
    assert_eq!(carol.login, "carol");
    let id = 1_000_000 + "carol".bytes().map(u64::from).sum::<u64>();
    assert_eq!(carol.id, id);

    // A login GitHub doesn't have is refused.
    a.client.send(ClientMsg::Invite {
        login: "nobody-here".into(),
    });
    let refused = a
        .wait(|m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(refused.contains("GitHub has no user"), "{refused}");

    // Carol signs in: the invitation is there.
    let mut c = start_device(&public, "carol-desktop");
    sign_in(&mut c, &format!("{id}:carol")).await;
    let from = c
        .wait(|m| contacts(m).and_then(|c: Contacts| c.invites_in.first().cloned()))
        .await;
    assert_eq!(from.login, "alice");
    c.client.send(ClientMsg::Answer {
        account: from.id,
        accept: true,
    });
    let accepted = a
        .wait(|m| contacts(m).and_then(|c| c.accepted.first().map(|x| x.account.clone())))
        .await;
    assert_eq!(accepted.id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn members_converse_while_they_share_an_organization() {
    use remotesync_coord::proto::{Contacts, OrgSettings};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;
    let contacts = |m: &ServerMsg| match m {
        ServerMsg::Contacts { contacts } => Some(contacts.clone()),
        _ => None,
    };
    let error = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };

    // "ann" is an owner (see `server`); "bob" and "cy" are members.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let mut cy = start_device(&public, "cy-laptop");
    sign_in(&mut cy, "8:cy").await;

    // Ann writes to Bob, without an invitation: both see the other.
    ann.client.send(ClientMsg::Converse {
        account: 7,
        org: lab,
    });
    bob.wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.iter().any(|x| x.account.id == 6)))
        .await;
    ann.wait(|m| {
        contacts(m).filter(|c: &Contacts| {
            c.accepted
                .iter()
                .any(|x| x.account.id == 7 && x.org == Some(lab))
        })
    })
    .await;
    // Ann writes to Cy, who keeps her as a collaborator (an invitation):
    // no longer through the organization.
    ann.client.send(ClientMsg::Converse {
        account: 8,
        org: lab,
    });
    cy.wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.iter().any(|x| x.account.id == 6)))
        .await;
    cy.client.send(ClientMsg::Invite {
        login: "ann".into(),
    });
    ann.wait(|m| {
        contacts(m).filter(|c: &Contacts| {
            c.accepted
                .iter()
                .any(|x| x.account.id == 8 && x.org.is_none())
        })
    })
    .await;
    // Not with someone outside the organization.
    ann.client.send(ClientMsg::Converse {
        account: 99,
        org: lab,
    });
    assert!(ann.wait(error).await.contains("is not a member"));

    // By invitation only: refused.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: OrgSettings {
            direct_messages: false,
            ..OrgSettings::default()
        },
    });
    cy.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| !o.settings.direct_messages) => Some(()),
        _ => None,
    })
    .await;
    cy.client.send(ClientMsg::Converse {
        account: 7,
        org: lab,
    });
    assert!(cy.wait(error).await.contains("by invitation only"));

    // The organization goes: so does the conversation with Bob, not the
    // one Cy kept.
    app.admin_request(Request::RemoveOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let left = ann
        .wait(|m| contacts(m).filter(|c: &Contacts| c.accepted.len() == 1))
        .await;
    assert_eq!(left.accepted[0].account.id, 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn members_invite_with_vetting_and_the_first_decision_holds() {
    use remotesync_coord::proto::{Contacts, InviteRequest, OrgRole, OrgSettings, RequestState};
    use remotesync_server::admin::Request;
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (running, public) = server().await;
    let app = &running.app;
    app.admin_request(Request::AddOrg {
        login: "lab".into(),
    })
    .await
    .unwrap();
    let lab = app.db.orgs().unwrap()[0].id;
    let error = |m: &ServerMsg| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    };
    let invited = |want: u64| {
        move |m: &ServerMsg| match m {
            ServerMsg::Invited { id, pending, error } if *id == want => {
                Some((*pending, error.clone()))
            }
            _ => None,
        }
    };
    let to_decide = |m: &ServerMsg| match m {
        ServerMsg::Requests { to_decide, .. } => Some(to_decide.clone()),
        _ => None,
    };
    let mine = |m: &ServerMsg| match m {
        ServerMsg::Requests { mine, .. } => Some(mine.clone()),
        _ => None,
    };
    let invite = |id: u64, invitee: &str| ClientMsg::InviteMember {
        id,
        org: lab,
        invitee: invitee.into(),
    };

    // "ann" owns the organization on GitHub (see `server`): an Admin.
    let mut ann = start_device(&public, "ann-laptop");
    sign_in(&mut ann, "6:ann").await;
    let mut bob = start_device(&public, "bob-laptop");
    sign_in(&mut bob, "7:bob").await;
    let mut cy = start_device(&public, "cy-laptop");
    sign_in(&mut cy, "8:cy").await;

    // Without a token, the organization takes no invitations.
    bob.client.send(invite(1, "newbie"));
    let (_, refused) = bob.wait(invited(1)).await;
    assert!(refused.unwrap_or_default().contains("no token"));
    // Only an owner's token is kept.
    assert!(
        app.admin_request(Request::OrgToken {
            login: "lab".into(),
            token: Some("someone".into()),
        })
        .await
        .is_err()
    );
    app.admin_request(Request::OrgToken {
        login: "lab".into(),
        token: Some("owner:ann".into()),
    })
    .await
    .unwrap();

    // Vetted (the default): Bob's invitation waits, and Ann sees it.
    bob.client.send(invite(2, "newbie"));
    assert_eq!(bob.wait(invited(2)).await, (true, None));
    let waiting: Vec<InviteRequest> = ann
        .wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| !r.is_empty()))
        .await;
    assert_eq!(waiting[0].invitee, "newbie");
    assert_eq!(waiting[0].from.login, "bob");
    let request = waiting[0].id;

    // Ann makes Cy an Inviter: Cy sees it too.
    ann.client.send(ClientMsg::SetRole {
        org: lab,
        account: 8,
        role: Some(OrgRole::Inviter),
    });
    cy.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| o.inviter) => Some(()),
        _ => None,
    })
    .await;
    cy.wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| r.iter().any(|x| x.id == request)))
        .await;
    // A member doesn't change roles.
    bob.client.send(ClientMsg::SetRole {
        org: lab,
        account: 7,
        role: Some(OrgRole::Admin),
    });
    assert!(bob.wait(error).await.contains("requires the Admin role"));

    // Ann approves; Cy, deciding after her, is told so.
    ann.client.send(ClientMsg::Decide {
        request,
        approve: true,
    });
    let sent = bob
        .wait(|m| {
            mine(m).and_then(|r: Vec<InviteRequest>| {
                r.into_iter()
                    .find(|x| matches!(x.state, RequestState::Sent { .. }))
            })
        })
        .await;
    assert!(matches!(sent.state, RequestState::Sent { by } if by.login == "ann"));
    cy.client.send(ClientMsg::Decide {
        request,
        approve: false,
    });
    assert_eq!(cy.wait(error).await, "Already approved by @ann");
    // And it's gone from her list.
    cy.wait(|m| to_decide(m).filter(|r: &Vec<InviteRequest>| r.is_empty()))
        .await;

    // An Inviter's own invitation needs no vetting.
    cy.client.send(invite(3, "friend@example.org"));
    assert_eq!(cy.wait(invited(3)).await, (false, None));

    // An approved invitation GitHub refuses: the member who asked sees why.
    bob.client.send(invite(4, "refused-one"));
    assert_eq!(bob.wait(invited(4)).await, (true, None));
    let r = ann
        .wait(|m| {
            to_decide(m).and_then(|r: Vec<InviteRequest>| {
                r.into_iter().find(|x| x.invitee == "refused-one")
            })
        })
        .await;
    ann.client.send(ClientMsg::Decide {
        request: r.id,
        approve: true,
    });
    assert!(ann.wait(error).await.contains("GitHub rejected"));
    bob.wait(|m| {
        mine(m).and_then(|r: Vec<InviteRequest>| {
            r.into_iter()
                .find(|x| matches!(x.state, RequestState::Failed { .. }))
        })
    })
    .await;

    // Open: a member's invitation is sent at once.
    ann.client.send(ClientMsg::OrgSettings {
        org: lab,
        settings: OrgSettings {
            vetted: false,
            ..OrgSettings::default()
        },
    });
    bob.wait(|m| match m {
        ServerMsg::Orgs { orgs } if orgs.iter().any(|o| !o.settings.vetted) => Some(()),
        _ => None,
    })
    .await;
    bob.client.send(invite(5, "another"));
    assert_eq!(bob.wait(invited(5)).await, (false, None));

    // Collaborators only within an organization; an Admin is marked.
    bob.client.send(ClientMsg::Invite {
        login: "stranger".into(),
    });
    assert!(
        bob.wait(error)
            .await
            .contains("is not a member of your organizations")
    );
    bob.client.send(ClientMsg::Converse {
        account: 6,
        org: lab,
    });
    bob.wait(|m| match m {
        ServerMsg::Contacts { contacts } => {
            let c: &Contacts = contacts;
            c.accepted
                .iter()
                .find(|x| x.account.id == 6 && x.admin)
                .map(|_| ())
        }
        _ => None,
    })
    .await;
}

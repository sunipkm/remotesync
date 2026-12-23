//! What notifies on this device (Settings → Notifications), in
//! `config.toml` (`[notifications]`), and the rule that decides, for each
//! thing that happens, whether it shows as a system notification, as an
//! in-app pop-up, or not at all.
//!
//! A switch that is off silences the alert only: the thing itself still
//! shows where it lives (an unread chat, the Transfers view, a request).
//! Calls, file offers (they expire) and a device joining or signing in to
//! the account (a sign-in the user didn't make must not go unseen) always
//! alert.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    /// Everything that can be silenced alerts (see [`Kind::always`]).
    pub enabled: bool,
    /// A message's notification and pop-up show its text, not only who
    /// sent it.
    pub show_text: bool,
    /// System notifications make the system's notification sound.
    pub sound: bool,
    /// System notifications also while the window is in front (else the
    /// in-app pop-ups only).
    pub in_front: bool,
    /// Messages from people (collaborators).
    pub people: bool,
    /// Messages in the chat of the account's own devices.
    pub my_devices: bool,
    /// Calls ring this device (off: the caller rings the person's other
    /// devices only).
    pub ring: bool,
    /// A transfer finished.
    pub transfers: bool,
    /// Someone asks to be a collaborator.
    pub collaborator_requests: bool,
    /// An organization invitation waits for this user's approval.
    pub invitations_to_approve: bool,
    /// An invitation this user made was decided.
    pub invitation_decisions: bool,
    /// Muted conversations (`person:<account ID>`, or a device ID): until
    /// when, in milliseconds since the epoch (0: until unmuted).
    pub muted: BTreeMap<String, i64>,
}

impl Default for Notifications {
    fn default() -> Self {
        Notifications {
            enabled: true,
            show_text: true,
            sound: true,
            in_front: false,
            people: true,
            my_devices: true,
            ring: true,
            transfers: true,
            collaborator_requests: true,
            invitations_to_approve: true,
            invitation_decisions: true,
            muted: BTreeMap::new(),
        }
    }
}

/// Something that may alert.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind<'a> {
    /// A message in conversation `convo`; `own`: the account's devices'.
    Message {
        convo: &'a str,
        own: bool,
    },
    Call,
    /// Files offered: the offer expires.
    Offer,
    /// A device waiting to join the account, or a new device signed in.
    Security,
    TransferFinished,
    CollaboratorRequest,
    InvitationToApprove,
    InvitationDecided,
}

impl Kind<'_> {
    /// Alerts whatever the settings say.
    pub fn always(&self) -> bool {
        matches!(self, Kind::Call | Kind::Offer | Kind::Security)
    }
}

/// How something alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    /// A system notification (Notification Center, a toast).
    pub system: bool,
    /// An in-app pop-up.
    pub in_app: bool,
}

impl Notifications {
    /// Whether conversation `convo` is muted at `now_ms`.
    pub fn is_muted(&self, convo: &str, now_ms: i64) -> bool {
        self.muted
            .get(convo)
            .is_some_and(|&until| until == 0 || until > now_ms)
    }

    /// How `kind` alerts at `now_ms`, with the window in front or not.
    /// A call's notification shows even in front (it rings).
    pub fn shown(&self, kind: &Kind, in_front: bool, now_ms: i64) -> Shown {
        let allowed = kind.always()
            || (self.enabled
                && match kind {
                    Kind::Message { convo, own } => {
                        (if *own { self.my_devices } else { self.people })
                            && !self.is_muted(convo, now_ms)
                    }
                    Kind::TransferFinished => self.transfers,
                    Kind::CollaboratorRequest => self.collaborator_requests,
                    Kind::InvitationToApprove => self.invitations_to_approve,
                    Kind::InvitationDecided => self.invitation_decisions,
                    Kind::Call | Kind::Offer | Kind::Security => true,
                });
        Shown {
            system: allowed && (!in_front || self.in_front || *kind == Kind::Call),
            in_app: allowed,
        }
    }

    /// The mutes still in force at `now_ms`.
    pub fn live_mutes(&self, now_ms: i64) -> BTreeMap<String, i64> {
        self.muted
            .iter()
            .filter(|(_, until)| **until == 0 || **until > now_ms)
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOB: Kind = Kind::Message {
        convo: "person:2",
        own: false,
    };
    const MINE: Kind = Kind::Message {
        convo: "person:1",
        own: true,
    };
    const BOTH: Shown = Shown {
        system: true,
        in_app: true,
    };
    const IN_APP: Shown = Shown {
        system: false,
        in_app: true,
    };
    const NONE: Shown = Shown {
        system: false,
        in_app: false,
    };

    /// By default: a system notification in the background, the in-app
    /// pop-up in front; a call notifies in front too.
    #[test]
    fn by_default_the_window_in_front_shows_pop_ups() {
        let n = Notifications::default();
        assert_eq!(n.shown(&BOB, false, 0), BOTH);
        assert_eq!(n.shown(&BOB, true, 0), IN_APP);
        assert_eq!(n.shown(&Kind::Call, true, 0), BOTH);
        let n = Notifications {
            in_front: true,
            ..n
        };
        assert_eq!(n.shown(&BOB, true, 0), BOTH);
    }

    /// Off silences all but calls, offers and new devices.
    #[test]
    fn off_leaves_calls_offers_and_new_devices() {
        let n = Notifications {
            enabled: false,
            ..Default::default()
        };
        for k in [
            BOB,
            MINE,
            Kind::TransferFinished,
            Kind::CollaboratorRequest,
            Kind::InvitationToApprove,
            Kind::InvitationDecided,
        ] {
            assert_eq!(n.shown(&k, false, 0), NONE, "{k:?}");
        }
        for k in [Kind::Call, Kind::Offer, Kind::Security] {
            assert_eq!(n.shown(&k, false, 0), BOTH, "{k:?}");
        }
    }

    /// Each kind's own switch, and people apart from the own devices.
    #[test]
    fn each_switch_silences_its_kind() {
        let n = Notifications {
            people: false,
            ..Default::default()
        };
        assert_eq!(n.shown(&BOB, false, 0), NONE);
        assert_eq!(n.shown(&MINE, false, 0), BOTH);
        let n = Notifications {
            my_devices: false,
            transfers: false,
            ..Default::default()
        };
        assert_eq!(n.shown(&MINE, false, 0), NONE);
        assert_eq!(n.shown(&BOB, false, 0), BOTH);
        assert_eq!(n.shown(&Kind::TransferFinished, false, 0), NONE);
    }

    /// A mute holds until its time, or until unmuted (0).
    #[test]
    fn a_mute_ends_at_its_time() {
        let mut n = Notifications::default();
        n.muted.insert("person:2".into(), 1_000);
        assert_eq!(n.shown(&BOB, false, 999), NONE);
        assert_eq!(n.shown(&BOB, false, 1_000), BOTH);
        assert_eq!(n.shown(&MINE, false, 0), BOTH);
        n.muted.insert("person:2".into(), 0);
        assert_eq!(n.shown(&BOB, false, i64::MAX), NONE);
        n.muted.insert("person:3".into(), 5);
        assert_eq!(n.live_mutes(10).len(), 1);
    }

    /// An older config.toml, without the table or with only some keys.
    #[test]
    fn missing_keys_take_the_defaults() {
        let n: Notifications = toml::from_str("people = false").unwrap_or_default();
        assert!(!n.people && n.enabled && n.ring && n.muted.is_empty());
    }
}

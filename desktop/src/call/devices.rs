//! The microphones, speakers and cameras of this computer, and which ones a
//! call uses: the ones chosen under Settings → Calls while they are
//! connected, else the system's default. Any of them may be missing.

use remotesync_core::config::{CallDevice, Calls};

/// One device: the system's ID of it, and its name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// This computer's devices for calls, and the ones in use.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Devices {
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    pub cameras: Vec<Device>,
    /// The microphone in use (its ID): none where there is none, or none
    /// that opens.
    pub microphone: Option<String>,
    /// The speakers in use.
    pub speaker: Option<String>,
}

/// What the system says of its sound devices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    /// The defaults (IDs), where known.
    pub default_microphone: Option<String>,
    pub default_speakers: Option<String>,
}

/// What a call opens: an ID each, and whether it is the system's default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub microphone: Option<Chosen>,
    pub speakers: Option<Chosen>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub id: String,
    pub default: bool,
}

/// One side: the device chosen if it is connected, else the default, else
/// the one in use already (the default is not known), else any.
fn pick(
    chosen: Option<&CallDevice>,
    listed: &[Device],
    default: Option<&str>,
    used: Option<&Chosen>,
) -> Option<Chosen> {
    let connected = |id: &str| listed.iter().any(|d| d.id == id);
    let default = default
        .filter(|d| connected(d))
        .or_else(|| used.map(|u| u.id.as_str()).filter(|u| connected(u)))
        .or_else(|| listed.first().map(|d| d.id.as_str()))?;
    let id = chosen
        .map(|c| c.id.as_str())
        .filter(|c| connected(c))
        .unwrap_or(default);
    Some(Chosen {
        id: id.to_string(),
        default: id == default,
    })
}

impl Plan {
    /// What to open of `listed`, as `chosen`; `used`: what is open now.
    pub fn of(chosen: &Calls, listed: &Listed, used: &Plan) -> Plan {
        Plan {
            microphone: pick(
                chosen.microphone.as_ref(),
                &listed.microphones,
                listed.default_microphone.as_deref(),
                used.microphone.as_ref(),
            ),
            speakers: pick(
                chosen.speakers.as_ref(),
                &listed.speakers,
                listed.default_speakers.as_deref(),
                used.speakers.as_ref(),
            ),
        }
    }
}

/// This computer's devices, as Settings shows them (none is in use).
pub fn list() -> Devices {
    let sound = super::audio::system().list();
    Devices {
        microphones: sound.microphones,
        speakers: sound.speakers,
        cameras: super::camera::list(),
        microphone: None,
        speaker: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str) -> Device {
        Device {
            id: id.into(),
            name: id.to_uppercase(),
        }
    }

    #[test]
    fn the_device_chosen_is_used_while_connected() {
        let mut listed = Listed {
            microphones: vec![device("built-in"), device("headset")],
            default_microphone: Some("built-in".into()),
            ..Default::default()
        };
        let mut calls = Calls::default();
        let used = Plan::default();
        let mic = |c: &Calls, l: &Listed, u: &Plan| {
            Plan::of(c, l, u).microphone.map(|m| (m.id, m.default))
        };
        assert_eq!(
            mic(&calls, &listed, &used),
            Some(("built-in".into(), true)),
            "the default"
        );
        assert_eq!(
            Plan::of(&calls, &listed, &used).speakers,
            None,
            "there are none"
        );
        calls.microphone = Some(CallDevice {
            id: "headset".into(),
            name: "HEADSET".into(),
        });
        assert_eq!(mic(&calls, &listed, &used), Some(("headset".into(), false)));
        // Unplugged: the default.
        listed.microphones.pop();
        assert_eq!(mic(&calls, &listed, &used), Some(("built-in".into(), true)));
        // The default is not known: what is in use stays.
        calls.microphone = None;
        listed.microphones.push(device("other"));
        listed.default_microphone = None;
        let used = Plan {
            microphone: Some(Chosen {
                id: "other".into(),
                default: true,
            }),
            speakers: None,
        };
        assert_eq!(mic(&calls, &listed, &used), Some(("other".into(), true)));
        listed.microphones.clear();
        assert_eq!(mic(&calls, &listed, &used), None);
    }
}

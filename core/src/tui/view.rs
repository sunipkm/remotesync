//! The engine's state, as the TUI reads and shows it.

use serde::Deserialize;

/// What the TUI shows of the engine's state (`api::dto::Snapshot`, as JSON).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct View {
    pub(super) me: Me,
    pub(super) settings: SettingsView,
    pub(super) peers: Vec<PeerView>,
    pub(super) transfers: Vec<TransferView>,
    pub(super) prompts: Vec<PromptView>,
    pub(super) chats: Vec<ChatView>,
    pub(super) people: Vec<PersonView>,
    pub(super) account: AccountView,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Me {
    pub(super) name: String,
    pub(super) short_id: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct SettingsView {
    pub(super) download_dir: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct PeerView {
    pub(super) id: String,
    pub(super) short_id: String,
    pub(super) name: String,
    pub(super) online: bool,
    pub(super) lan: bool,
    pub(super) contact: bool,
    pub(super) person: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct TransferView {
    pub(super) id: u64,
    pub(super) direction: String,
    pub(super) peer: String,
    pub(super) label: String,
    pub(super) state: String,
    pub(super) message: Option<String>,
    pub(super) fraction: f64,
    pub(super) done_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) rate: Option<f64>,
    pub(super) eta_secs: Option<f64>,
    pub(super) can_resume: bool,
    pub(super) can_discard: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct PromptView {
    pub(super) id: u64,
    pub(super) peer_name: String,
    pub(super) items: Vec<String>,
    pub(super) total_files: u64,
    pub(super) total_bytes: u64,
    pub(super) default_dest: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct ChatView {
    pub(super) peer: String,
    pub(super) unread: u64,
    pub(super) last: Option<LastView>,
}

#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct LastView {
    pub(super) preview: String,
    pub(super) ts: i64,
    pub(super) outgoing: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct PersonView {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) devices: Vec<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct AccountView {
    pub(super) status: String,
    pub(super) login: Option<String>,
    pub(super) id: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct MessageView {
    pub(super) id: String,
    pub(super) ts: i64,
    pub(super) outgoing: bool,
    pub(super) text: Option<String>,
    pub(super) file: Option<FileView>,
    pub(super) status: String,
    pub(super) error: Option<String>,
    pub(super) progress: Option<f64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct FileView {
    pub(super) name: String,
    pub(super) size: u64,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct EntryView {
    pub(super) name: String,
    pub(super) is_dir: bool,
    pub(super) size: u64,
    pub(super) hidden: bool,
}

impl View {
    fn peer(&self, id: &str) -> Option<&PeerView> {
        self.peers.iter().find(|p| p.id == id)
    }

    /// A conversation's name: a device's, or `@login` for a person.
    pub(super) fn chat_name(&self, conv: &str) -> String {
        if let Some(id) = conv.strip_prefix("person:") {
            return self
                .people
                .iter()
                .find(|p| p.id == id)
                .map(|p| format!("@{}", p.name))
                .unwrap_or_else(|| conv.to_string());
        }
        self.peer(conv)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| conv.chars().take(9).collect())
    }

    /// Devices in the order shown: this account's, then each collaborator's.
    /// A collaborator's devices that let this one in nowhere have no name
    /// here: one row, the most reachable of them, stands for their person.
    pub(super) fn devices(&self) -> Vec<&PeerView> {
        let mut own: Vec<&PeerView> = self.peers.iter().filter(|p| !p.contact).collect();
        let mut others: Vec<&PeerView> = self
            .peers
            .iter()
            .filter(|p| p.contact && !p.name.is_empty())
            .collect();
        let mut unnamed: Vec<&PeerView> = self
            .peers
            .iter()
            .filter(|p| p.contact && p.name.is_empty())
            .collect();
        unnamed.sort_by_key(|p| (!p.lan, !p.online));
        let mut people = std::collections::HashSet::new();
        others.extend(
            unnamed
                .into_iter()
                .filter(|p| people.insert(p.person.clone())),
        );
        own.sort_by_key(|p| p.name.to_lowercase());
        others.sort_by_key(|p| (p.person.clone(), p.name.to_lowercase()));
        own.extend(others);
        own
    }

    pub(super) fn person_name(&self, id: &str) -> Option<&str> {
        self.people
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.as_str())
    }
}

//! Links to the arranged devices: made, kept, and moved from TCP to UDP.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::Locked;
use crate::node::Node;
use crate::service::Flow;
use crate::transport::{Kind, Reach};

use super::*;

/// How often links to the arranged devices are (re)made.
const RELINK: Duration = Duration::from_secs(5);

impl Node {
    /// A link attempt failed: shows `status`, and logs `why` the first time.
    pub(super) fn link_failed(&self, device: &str, status: LinkStatus, why: String) {
        // A link that's up stays shown as up.
        if self.reachable(device) {
            log::debug!("keyboard and mouse link to {device}: another attempt: {why}");
            return;
        }
        if self
            .kvm
            .failures
            .locked()
            .insert(device.to_string(), why.clone())
            != Some(why.clone())
        {
            log::info!("keyboard and mouse link to {device}: {why}");
        }
        self.set_link_status(device, status);
    }

    pub(super) fn set_link_status(&self, device: &str, s: LinkStatus) {
        let changed = self
            .kvm
            .status
            .locked()
            .links
            .insert(device.to_string(), s.clone())
            != Some(s);
        if changed {
            self.choose_desk();
            self.notify();
        }
    }

    /// Remembers an arranged device's displays (it said so).
    pub(super) fn learn_displays(&self, device: &str, displays: Vec<Rect>) {
        if displays.is_empty() {
            return;
        }
        self.kvm
            .said
            .locked()
            .insert(device.to_string(), displays.clone());
        let mine = self
            .kvm
            .desktop()
            .ok()
            .and_then(|d| local_displays(d.as_ref()))
            .map(|l| l.1)
            .unwrap_or_default();
        let changed = {
            let mut cfg = self.config.locked();
            let mut changed = false;
            for desk in &mut cfg.keyboard_mouse.desks {
                let Some(i) = desk.screens.iter().position(|s| s.device == device) else {
                    continue;
                };
                if desk.screens[i].displays == displays {
                    continue;
                }
                // Everything else in the desk, placed.
                let others: Vec<Rect> = mine
                    .iter()
                    .copied()
                    .chain(
                        desk.screens
                            .iter()
                            .filter(|s| s.device != device)
                            .flat_map(|s| s.displays.iter().map(|d| d.at((s.x, s.y)))),
                    )
                    .collect();
                let s = &mut desk.screens[i];
                let (dx, dy) = keep_touching((s.x, s.y), &s.displays, &displays, &others);
                s.x += dx;
                s.y += dy;
                s.displays = displays.clone();
                changed = true;
                if (dx, dy) != (0, 0) {
                    // Moved to stay flush: the desk's other devices follow.
                    self.layout_edited(desk);
                }
            }
            changed
        };
        if changed {
            let _ = self.save_config();
            self.notify();
        }
    }

    /// Keeps a link open to each device in any desk while it's reachable
    /// directly (which also tells which desk is in use).
    pub(super) async fn keep_links(self: Arc<Self>) {
        loop {
            // Asleep: no links until awake.
            if *self.kvm.quit.borrow() {
                tokio::time::sleep(RELINK).await;
                continue;
            }
            self.choose_desk();
            let devices = self.desk_members();
            for device in devices {
                let (live, tcp) = self
                    .kvm
                    .links
                    .locked()
                    .get(&device)
                    .map(|l| {
                        (
                            !l.tx.is_closed() && l.probe.reach() == Reach::Local,
                            l.probe.kind() == Kind::Tcp,
                        )
                    })
                    .unwrap_or_default();
                // Up over TCP, with no input crossing it: try UDP again
                // now and then.
                let upgrade = live && tcp && !self.link_in_use(&device) && {
                    let mut tried = self.kvm.upgrade_tried.locked();
                    let due = tried
                        .get(&device)
                        .is_none_or(|t| t.elapsed() >= UPGRADE_EVERY);
                    if due {
                        tried.insert(device.clone(), Instant::now());
                    }
                    due
                };
                if !live && self.kvm.linking.locked().insert(device.clone()) {
                    self.kvm.links.locked().remove(&device);
                    let node = self.clone();
                    tokio::spawn(async move {
                        node.clone().open_link(device.clone(), false).await;
                        node.kvm.linking.locked().remove(&device);
                    });
                } else if upgrade && self.kvm.upgrading.locked().insert(device.clone()) {
                    // On UDP, this becomes the device's link (the old one
                    // ends, freeing `linking`) and runs as long as it's up.
                    let node = self.clone();
                    tokio::spawn(async move {
                        node.clone().open_link(device.clone(), true).await;
                        node.kvm.upgrading.locked().remove(&device);
                    });
                }
            }
            tokio::time::sleep(RELINK).await;
        }
    }

    /// Whether input is crossing the link to `device` now (either way).
    pub(super) fn link_in_use(&self, device: &str) -> bool {
        let st = self.kvm.status.locked();
        st.controlling.as_deref() == Some(device) || st.controlled_by.as_deref() == Some(device)
    }

    /// Makes a link to `device`. `upgrade`: one is up over TCP; this
    /// replaces it only if it gets UDP.
    pub(super) async fn open_link(self: Arc<Self>, device: String, upgrade: bool) {
        let stream = match self.open_service(&device, SERVICE, Flow::Both).await {
            Ok(s) if upgrade && (s.kind() == Kind::Tcp || self.link_in_use(&device)) => {
                log::debug!("keyboard and mouse link to {device}: still TCP");
                return;
            }
            Ok(s) => s,
            Err(_) if upgrade => return,
            Err(e) => {
                let status = match e.downcast_ref::<crate::service::Rejected>() {
                    // An older RemoteSync, without keyboard and mouse sharing.
                    Some(r) if r.0.starts_with("no service") => LinkStatus::Refused {
                        why: "Too old: update RemoteSync there".into(),
                    },
                    Some(r) => LinkStatus::Refused { why: r.0.clone() },
                    None => LinkStatus::Offline,
                };
                self.link_failed(&device, status, format!("{e:#}"));
                return;
            }
        };
        let probe = stream.probe();
        match probe.reach() {
            Reach::Local => {}
            Reach::Relay => {
                return self.link_failed(
                    &device,
                    LinkStatus::RelayOnly,
                    "only through the relay".into(),
                );
            }
            Reach::Internet => {
                return self.link_failed(
                    &device,
                    LinkStatus::NotLocal,
                    format!("not on a local network ({})", probe.kind()),
                );
            }
        }
        let (mut rd, mut wr) = tokio::io::split(stream);
        match read_frame::<_, ToSource>(&mut rd).await {
            Ok(ToSource::Ready { displays }) => self.learn_displays(&device, displays),
            Ok(ToSource::Refused(why)) => {
                self.link_failed(
                    &device,
                    LinkStatus::Refused { why: why.clone() },
                    format!("refused: {why}"),
                );
                return;
            }
            Ok(other) => {
                self.link_failed(
                    &device,
                    LinkStatus::Offline,
                    format!("unexpected {other:?}"),
                );
                return;
            }
            // It answered, but not in this version's words.
            Err(e) if e.downcast_ref::<postcard::Error>().is_some() => {
                let why = "Different version: update RemoteSync on both".to_string();
                self.link_failed(&device, LinkStatus::Refused { why }, format!("{e:#}"));
                return;
            }
            Err(e) => {
                self.link_failed(&device, LinkStatus::Offline, format!("{e:#}"));
                return;
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<ToTarget>();
        self.kvm.failures.locked().remove(&device);
        log::info!(
            "keyboard and mouse link to {device}: {} ({})",
            probe.reach(),
            probe.kind()
        );
        let id = self
            .kvm
            .next_link
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A link it replaces (an upgrade) ends as its sender goes.
        self.kvm.links.locked().insert(
            device.clone(),
            Link {
                tx,
                probe: probe.clone(),
                id,
            },
        );
        self.set_link_status(
            &device,
            LinkStatus::Connected {
                path: probe.reach().to_string(),
            },
        );
        let mut writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if write_frame(&mut wr, &m).await.is_err() {
                    break;
                }
            }
        });
        loop {
            // The writer ends when the link is let go here (the device
            // left every desk): this ends too, so a new link can be made;
            // the other side may never close it.
            let m = tokio::select! {
                m = read_frame::<_, ToSource>(&mut rd) => m,
                _ = &mut writer => break,
            };
            let Ok(m) = m else { break };
            self.kvm
                .heard
                .locked()
                .insert(device.clone(), Instant::now());
            // The answer to input handed over: in time, it's a device that
            // answers at once.
            if let Some(t) = self.kvm.entered.locked().remove(&device)
                && t.elapsed() <= ENTER_ACK
            {
                self.kvm.quick.locked().insert(device.clone());
            }
            if let Some(tx) = self.kvm.events.locked().as_ref() {
                let _ = tx.send((device.clone(), m));
            }
        }
        writer.abort();
        // Unless a newer link replaced this one.
        let ours = {
            let mut links = self.kvm.links.locked();
            let ours = links.get(&device).is_some_and(|l| l.id == id);
            if ours {
                links.remove(&device);
            }
            ours
        };
        if ours {
            self.set_link_status(&device, LinkStatus::Offline);
        }
    }

    pub(super) fn send_to(&self, device: &str, m: ToTarget) -> bool {
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| l.tx.send(m).is_ok())
    }

    /// Whether `device` can take input now: linked, not by the relay, and
    /// not cooling down after it didn't answer.
    pub(super) fn reachable(&self, device: &str) -> bool {
        if self
            .kvm
            .cool
            .locked()
            .get(device)
            .is_some_and(|until| Instant::now() < *until)
        {
            return false;
        }
        self.kvm
            .links
            .locked()
            .get(device)
            .is_some_and(|l| !l.tx.is_closed() && l.probe.reach() == Reach::Local)
    }

    /// Input was handed to `device`: its answer is awaited.
    pub(super) fn handed_to(&self, device: &str) {
        let now = Instant::now();
        self.kvm.heard.locked().insert(device.to_string(), now);
        self.kvm.entered.locked().insert(device.to_string(), now);
    }

    /// Every display in the arrangement, placed, with its computer's key:
    /// this computer's ([`ME`], its desktop box at 0, 0) first, `mine`.
    pub(super) fn arrangement(&self, mine: &[Rect]) -> Vec<(String, Rect)> {
        let mut all: Vec<(String, Rect)> = mine.iter().map(|d| (ME.to_string(), *d)).collect();
        for s in &self.arranged_screens() {
            all.extend(
                s.displays
                    .iter()
                    .map(|d| (s.device.clone(), d.at((s.x, s.y)))),
            );
        }
        all
    }

    /// Where `device`'s desktop box is in the arrangement ([`ME`]: 0, 0).
    pub(super) fn placement(&self, device: &str) -> Option<(i32, i32)> {
        if device == ME {
            return Some((0, 0));
        }
        self.arranged_screens()
            .iter()
            .find(|s| s.device == device)
            .map(|s| (s.x, s.y))
    }
}

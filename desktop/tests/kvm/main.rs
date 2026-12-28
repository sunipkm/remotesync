//! Keyboard and mouse sharing end to end: two devices of one account, each
//! on its own virtual X display (Xvfb), against an in-process server. The
//! "physical" mouse is XTest on the sharing device's display. The receiver
//! has two monitors of different heights (declared over its display, see
//! [`Monitors`]: Xvfb can't make real ones). Needs Xvfb:
//!
//!     cargo test -p remotesync-desktop --test kvm -- --ignored

#![cfg(target_os = "linux")]
// Test code: unwrap, expect and panic say what failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

mod account;
mod displays;

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::config::Relation;
use remotesync_core::kvm::LinkStatus;
use remotesync_core::node::Node;
use remotesync_core::service::{DESKTOP, Flow, Who};
use remotesync_desktop::kvm::Kvm;
use remotesync_input::{Bounds, Event, open_x11};

use account::{device, server, sign_in, until};
use displays::{Monitors, Xvfb};

const SHARER: &str = ":97";
/// The receiver's monitors: 1024×768, and a taller 896×1080 to its right,
/// tops aligned. Below the first is no monitor.
const LEFT: Bounds = Bounds {
    x: 0,
    y: 0,
    width: 1024,
    height: 768,
};
const RIGHT: Bounds = Bounds {
    x: 1024,
    y: 0,
    width: 896,
    height: 1080,
};
const RECEIVER: &str = ":98";

#[test]
#[ignore = "needs Xvfb: cargo test -p remotesync-desktop --test kvm -- --ignored"]
fn pointer_crosses_to_the_other_device_and_back() {
    on_two_displays(run());
}

/// The receiver's monitors are the same physical size, one with twice the
/// pixels: they're arranged so, and the pointer crosses at the same height.
#[test]
#[ignore = "needs Xvfb: cargo test -p remotesync-desktop --test kvm -- --ignored"]
fn monitors_are_arranged_by_their_physical_size() {
    on_two_displays(run_by_size());
}

/// Runs a test with both virtual displays, one test at a time.
fn on_two_displays(test: impl Future<Output = ()>) {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let _sharer_x = Xvfb::start(SHARER, "1280x800x24");
    let _receiver_x = Xvfb::start(RECEIVER, "1920x1080x24");
    // The clipboard follows $DISPLAY: keep it off the user's own desktop.
    // Set before any thread starts.
    unsafe { std::env::set_var("DISPLAY", SHARER) };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

async fn run() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sharer = device("sharer", &da);
    let receiver = device("receiver", &db);
    assert!(
        Kvm::of(&sharer)
            .unwrap()
            .use_input_desktop(Arc::from(open_x11(SHARER).unwrap()))
    );
    let monitors = Monitors {
        inner: open_x11(RECEIVER).unwrap(),
        displays: vec![LEFT, RIGHT],
        mm: vec![],
    };
    assert!(
        Kvm::of(&receiver)
            .unwrap()
            .use_input_desktop(Arc::new(monitors))
    );
    sign_in(&sharer, &url, "1:ann").await;
    sign_in(&receiver, &url, "1:ann").await;
    let rid = receiver.id().to_string();
    let sid = sharer.id().to_string();
    until("the two know each other", || {
        sharer.config.locked().relation(&rid) == Some(Relation::Device)
            && receiver.config.locked().relation(&sid) == Some(Relation::Device)
    })
    .await;

    let two = Two {
        sharer,
        receiver,
        rid,
        sid,
    };
    two.linked().await;
    two.shared().await;
    two.profiles().await;
    two.disconnected().await;
    two.in_a_session().await;
    two.put_back().await;
    two.pointer().await;
}

/// The desk of a device that has one.
fn desk(n: &Arc<Node>) -> Option<String> {
    n.config
        .locked()
        .keyboard_mouse
        .desks
        .first()
        .map(|d| d.id.clone())
}

/// Both devices, and their IDs.
struct Two {
    sharer: Arc<Node>,
    receiver: Arc<Node>,
    rid: String,
    sid: String,
}

impl Two {
    fn parts(&self) -> (Arc<Node>, Arc<Node>, String, String) {
        (
            self.sharer.clone(),
            self.receiver.clone(),
            self.rid.clone(),
            self.sid.clone(),
        )
    }

    /// The desk that both have.
    fn first(&self) -> String {
        desk(&self.sharer).unwrap()
    }

    /// Placed at the sharer's right edge, and linked once the receiver allows
    /// it.
    async fn linked(&self) {
        let (sharer, receiver, rid, _) = self.parts();
        // The receiver's desktop flush against the sharer's right edge (the
        // sharer's screen is 1280×800), tops aligned.
        sharer.place_screen(&rid, Some((1280, 0))).unwrap();
        sharer.start_keyboard_mouse();
        receiver.start_keyboard_mouse();
        // Not allowed there yet: the sharer is told so (the refusal arrives,
        // not a dropped stream).
        until("the receiver's refusal", || {
            sharer.keyboard_mouse_status().links.get(&rid)
                == Some(&LinkStatus::Refused {
                    why: "Not allowed".into(),
                })
        })
        .await;
        receiver
            .set_keyboard_mouse_options(true, false, false)
            .unwrap();
        until("a direct link to the receiver", || {
            matches!(
                sharer.keyboard_mouse_status().links.get(&rid),
                Some(LinkStatus::Connected { .. })
            )
        })
        .await;
        let s = sharer.arranged_screens()[0].clone();
        assert_eq!(s.displays.len(), 2, "the receiver's monitors were learned");
    }

    /// The arrangement is the same on both, and in use on both.
    async fn shared(&self) {
        let (sharer, receiver, rid, sid) = self.parts();
        // The arrangement is shared: the receiver sees the sharer to its left,
        // tops aligned, at the sharer's size. (Placed again now that both are
        // listening, rather than waiting for the minutely exchange.)
        sharer.place_screen(&rid, Some((1280, 0))).unwrap();
        until("the receiver has the arrangement", || {
            let cfg = receiver.config.locked();
            cfg.keyboard_mouse
                .desks
                .first()
                .and_then(|d| d.screens.first())
                .is_some_and(|s| {
                    s.device == sid
                        && (s.x, s.y) == (-1280, 0)
                        && s.displays
                            .first()
                            .is_some_and(|d| (d.width, d.height) == (1280, 800))
                })
        })
        .await;
        // The sharer takes control too (so the receiver could follow input
        // back, which it mustn't), and the receiver links to it.
        sharer
            .set_keyboard_mouse_options(true, false, false)
            .unwrap();
        until("the receiver's link to the sharer", || {
            matches!(
                receiver.keyboard_mouse_status().links.get(&sid),
                Some(LinkStatus::Connected { .. })
            )
        })
        .await;
        // The same desk on both, in use on both.
        assert_eq!(desk(&sharer), desk(&receiver));
        until("the receiver uses the desk", || {
            receiver
                .arranged_screens()
                .first()
                .is_some_and(|s| s.device == sid)
        })
        .await;
    }

    /// Desks saved, chosen, edited, renamed, made and deleted on one device
    /// are so on both.
    async fn profiles(&self) {
        let (sharer, receiver, rid, sid) = self.parts();
        let first = self.first();
        // Profiles. Saved under a name on the sharer: the receiver has it,
        // and uses it (the latest choice).
        let right = sharer.save_desk_as("Right").unwrap();
        until("the receiver uses the named desk", || {
            receiver
                .desks()
                .iter()
                .any(|d| d.id == right && d.name == "Right" && d.active)
        })
        .await;
        assert_eq!(
            sharer.desks().len(),
            2,
            "both profiles of the same devices stay"
        );
        assert!(
            sharer.save_desk_as("right").is_err(),
            "names are unique, in any case"
        );
        // Chosen on the receiver: the sharer switches too.
        receiver.use_desk(&first).unwrap();
        until("the sharer follows the receiver's choice", || {
            sharer.desks().iter().any(|d| d.id == first && d.active)
        })
        .await;
        // The desk not in use, edited on the sharer: it stays not in use, and
        // the receiver gets the change (the sharer now to its right).
        sharer
            .place_screen_in(&right, &rid, Some((-1920, 0)))
            .unwrap();
        until("the receiver has the edit of the desk not in use", || {
            receiver.desks().iter().any(|d| {
                d.id == right
                    && d.screens
                        .first()
                        .is_some_and(|s| s.device == sid && (s.x, s.y) == (1920, 0))
            })
        })
        .await;
        assert!(
            sharer.desks().iter().any(|d| d.id == first && d.active),
            "the desk in use stays in use"
        );
        // Renamed on the receiver, deleted on the sharer: both see both.
        receiver.rename_desk(&first, "Left").unwrap();
        until("the sharer has the new name", || {
            sharer
                .desks()
                .iter()
                .any(|d| d.id == first && d.name == "Left")
        })
        .await;
        // A new desk: empty and not in use, listed by its name; a device
        // placed in it, it reaches that device.
        let fresh = sharer.new_desk("Fresh").unwrap();
        assert!(
            sharer
                .desks()
                .iter()
                .any(|d| d.id == fresh && d.devices.is_empty() && !d.active && !d.available)
        );
        sharer
            .place_screen_in(&fresh, &rid, Some((0, 800)))
            .unwrap();
        until("the receiver has the new desk", || {
            receiver
                .desks()
                .iter()
                .any(|d| d.id == fresh && d.name == "Fresh" && !d.active)
        })
        .await;
        sharer.delete_desk(&fresh).unwrap();
        sharer.delete_desk(&right).unwrap();
        until("the receiver drops the deleted desk", || {
            receiver.desks().iter().all(|d| d.id != right)
        })
        .await;
        until("the receiver still uses the other", || {
            receiver.desks().iter().any(|d| d.id == first && d.active)
        })
        .await;
    }

    /// Disconnected on one device, no desk is in use on either, until one is
    /// chosen again.
    async fn disconnected(&self) {
        let (sharer, receiver, _, _) = self.parts();
        let first = self.first();
        // The receiver disconnects, and the sharer with it: no desk in use on
        // either, though they are still linked.
        receiver.disconnect_desks().unwrap();
        assert!(receiver.desks_disconnected());
        until("the sharer disconnects too", || sharer.desks_disconnected()).await;
        tokio::time::sleep(Duration::from_secs(6)).await; // a round of links
        for n in [&receiver, &sharer] {
            assert!(n.desks_disconnected());
            assert!(n.desks().iter().all(|d| !d.active && d.available));
        }
        // The sharer's pointer, pushed to an edge, stays with it.
        let edge = open_x11(SHARER).unwrap();
        let b = edge.bounds().unwrap();
        for at in [
            (b.x, b.y + b.height / 2),
            (b.right(), b.y + b.height / 2),
            (b.x + b.width / 2, b.y),
            (b.x + b.width / 2, b.bottom()),
        ] {
            edge.warp(b.x + b.width / 2, b.y + b.height / 2).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            edge.warp(at.0, at.1).unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert_eq!(sharer.keyboard_mouse_status().controlling, None);
            assert_eq!(receiver.keyboard_mouse_status().controlled_by, None);
        }
        edge.warp(b.x + b.width / 2, b.y + b.height / 2).unwrap();
        // Chosen again on one device: used on both again.
        sharer.use_desk(&first).unwrap();
        until("both are back at the desk", || {
            [&receiver, &sharer].iter().all(|n| {
                !n.desks_disconnected() && n.desks().iter().any(|d| d.id == first && d.active)
            })
        })
        .await;
    }

    /// While the sharer views the receiver's screen, no desk with both is used,
    /// chosen on either; after, not by itself.
    async fn in_a_session(&self) {
        let (sharer, receiver, rid, _) = self.parts();
        let first = self.first();
        let used = |n: &Arc<Node>| n.desks().iter().any(|d| d.active);
        // The screen's service, as a session holds it open.
        receiver.register_service(DESKTOP, Flow::Any, Who::Own, |mut conn| async move {
            use tokio::io::AsyncReadExt;
            let _ = conn.stream.read(&mut [0u8; 1]).await;
        });
        // One that is refused at once leaves the desk alone.
        drop(sharer.open_service(&rid, DESKTOP, Flow::Any).await.unwrap());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(used(&sharer) && used(&receiver));

        let session = sharer.open_service(&rid, DESKTOP, Flow::Any).await.unwrap();
        until("both disconnect", || {
            sharer.desks_disconnected() && receiver.desks_disconnected()
        })
        .await;
        assert!(
            receiver.desks().iter().any(|d| d.id == first
                && !d.available
                && d.session.as_deref() == Some(sharer.id()))
        );
        let refused = receiver.use_desk(&first).unwrap_err().to_string();
        assert!(refused.contains("remote desktop session"), "{refused}");
        // Chosen on a device that does not know of the session (the sharer
        // here, whose viewer is not a real one): told to disconnect again.
        sharer.use_desk(&first).unwrap();
        assert!(used(&sharer));
        until("the choice is undone", || {
            sharer.desks_disconnected() && receiver.desks_disconnected()
        })
        .await;

        drop(session);
        until("the desk can be chosen", || {
            receiver
                .desks()
                .iter()
                .any(|d| d.id == first && d.available)
        })
        .await;
        tokio::time::sleep(Duration::from_secs(6)).await; // a round of links
        assert!(!used(&sharer) && !used(&receiver));
        receiver.use_desk(&first).unwrap();
        until("both are back at the desk", || {
            used(&sharer) && used(&receiver)
        })
        .await;
    }

    /// Taken out of the desk and put back, the receiver keeps its displays.
    async fn put_back(&self) {
        let (sharer, receiver, rid, sid) = self.parts();
        // Taken out and put back while linked (it says its displays once per
        // link): it keeps the displays it said, not the placeholder.
        let displays_of = |n: &Arc<Node>, id: &str| {
            n.arranged_screens()
                .into_iter()
                .find(|s| s.device == id)
                .map(|s| s.displays)
        };
        let said = displays_of(&sharer, &rid).unwrap();
        assert_eq!(said.len(), 2, "{said:?}");
        sharer.place_screen(&rid, None).unwrap();
        sharer.place_screen(&rid, Some((1280, 0))).unwrap();
        until("the receiver back in a desk", || {
            displays_of(&sharer, &rid).is_some()
        })
        .await;
        assert_eq!(displays_of(&sharer, &rid).unwrap(), said);
        until("the receiver uses the desk again", || {
            receiver
                .arranged_screens()
                .first()
                .is_some_and(|s| s.device == sid)
        })
        .await;
        until("the links again", || {
            matches!(
                sharer.keyboard_mouse_status().links.get(&rid),
                Some(LinkStatus::Connected { .. })
            ) && matches!(
                receiver.keyboard_mouse_status().links.get(&sid),
                Some(LinkStatus::Connected { .. })
            )
        })
        .await;
    }

    /// The pointer over the edges and back, taken back by the receiver, by the
    /// escape keys, and when the receiver quits.
    async fn pointer(&self) {
        let (sharer, receiver, rid, sid) = self.parts();
        let mouse = open_x11(SHARER).unwrap();
        let screen = open_x11(RECEIVER).unwrap();
        let on_receiver =
            || sharer.keyboard_mouse_status().controlling.as_deref() == Some(rid.as_str());
        // The simulated mouse moves from where the pointer is: between moves,
        // let the capture put it back in the middle (a real mouse sends only
        // movement).
        let step = |dx: i32, dy: i32| {
            mouse.inject(&Event::Motion { dx, dy }).unwrap();
            tokio::time::sleep(Duration::from_millis(300))
        };

        // Into the sharer's right edge at y 300: onto the receiver's left
        // monitor at the same height.
        mouse.warp(600, 300).unwrap();
        step(5000, 0).await;
        until("input on the receiver", || {
            on_receiver()
                && receiver.keyboard_mouse_status().controlled_by.as_deref() == Some(sid.as_str())
        })
        .await;
        let (x, y) = screen.pointer().unwrap();
        assert!(x <= 2 && (y - 300).abs() <= 1, "entered at {x}, {y}");

        // Down off the left monitor's bottom: nothing there (no monitor, no
        // device), so the pointer stops at its edge and input stays.
        step(0, 399).await;
        step(0, 399).await;
        assert_eq!(screen.pointer().unwrap(), (1, 767));
        assert!(on_receiver());

        // Right, onto the taller monitor, and down past the other's bottom.
        step(600, 0).await;
        step(600, 0).await;
        step(0, 200).await;
        let (x, y) = screen.pointer().unwrap();
        assert!(x >= 1024 && y > 768, "on the tall monitor, low: {x}, {y}");

        // Left from down there: the short monitor isn't beside it, and the
        // sharer's screen (800 tall) doesn't reach that low. The pointer stops
        // at the tall monitor's edge and input stays.
        step(-400, 0).await;
        let (x, y) = screen.pointer().unwrap();
        assert!(
            x == 1024 && y > 768,
            "stopped at the tall monitor's left edge: {x}, {y}"
        );
        assert!(on_receiver());

        // Up, then left across the short monitor and out of its left edge:
        // back on the sharer at the same height.
        step(0, -400).await;
        let (_, y) = screen.pointer().unwrap();
        step(-640, 0).await;
        step(-640, 0).await;
        until("input back on the sharer", || {
            sharer.keyboard_mouse_status().controlling.is_none()
                && receiver.keyboard_mouse_status().controlled_by.is_none()
        })
        .await;
        let (bx, by) = mouse.pointer().unwrap();
        assert!(bx >= 1270, "returned at x {bx}");
        // The receiver's pointer was left on its left edge, the sharer beyond
        // it: it mustn't follow straight back.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            sharer.keyboard_mouse_status().controlled_by.is_none(),
            "the receiver followed input back"
        );
        assert!(
            (by - y).abs() <= 2,
            "returned at y {by}, left the receiver at {y}"
        );

        // One jump of the receiver's pointer, then still (the system settling
        // where it put it): not a touch, input stays.
        step(5000, 0).await;
        step(-50, 0).await;
        step(5000, 0).await;
        until("input on the receiver for the settling check", on_receiver).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (x, y) = screen.pointer().unwrap();
        screen.warp(x + 30, y).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(on_receiver(), "a one-off jump took input back");
        // Back through the receiver's left edge.
        step(-3000, 0).await;
        until("input back on the sharer after the settling check", || {
            sharer.keyboard_mouse_status().controlling.is_none()
        })
        .await;

        // Pushed straight back against the edge it came in by: input doesn't
        // bounce over (the pointer has to get clear of the edge first).
        step(5000, 0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!on_receiver(), "input bounced straight back");
        step(-50, 0).await;

        // Over again, then the receiver's own mouse moves: it takes over, and
        // the sharer's pointer comes back just inside the edge it left by.
        step(5000, 0).await;
        until("input on the receiver again", on_receiver).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(on_receiver(), "input stays while only it moves the pointer");
        // A hand on the mouse moves it on and on (one jump and still is the
        // system settling, not a touch).
        let (x, y) = screen.pointer().unwrap();
        for i in 1..=4 {
            screen.warp(x + 50 * i, y + 25 * i).unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        until("input taken back by the receiver", || {
            sharer.keyboard_mouse_status().controlling.is_none()
                && receiver.keyboard_mouse_status().controlled_by.is_none()
        })
        .await;
        let (bx, _) = mouse.pointer().unwrap();
        assert!(
            (1280 - 100..1280 - 10).contains(&bx),
            "back just inside the right edge: x {bx}"
        );

        // And the sharer's edge works again.
        step(5000, 0).await;
        until("input on the receiver once more", on_receiver).await;

        // The escape keys (Ctrl, Shift, Alt and Super held) bring input back
        // to the sharer, whatever the receiver does.
        for usage in [0xE0u16, 0xE1, 0xE2, 0xE3] {
            mouse.inject(&Event::Key { usage, down: true }).unwrap();
        }
        until("input back on the escape keys", || {
            sharer.keyboard_mouse_status().controlling.is_none()
                && receiver.keyboard_mouse_status().controlled_by.is_none()
        })
        .await;
        mouse.release_all();
        // Over again once that device's cool-down is over.
        tokio::time::sleep(Duration::from_millis(5500)).await;
        step(-200, 0).await;
        step(5000, 0).await;
        until("input on the receiver after escaping", on_receiver).await;

        // The receiver quits while input is on it: it says so, and input is
        // back on the sharer well before the heartbeat would have noticed.
        let quitting = receiver.clone();
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || quitting.stop_keyboard_mouse())
            .await
            .unwrap();
        until("input back when the receiver quits", || {
            sharer.keyboard_mouse_status().controlling.is_none()
        })
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "back after {:?}: told, not timed out",
            started.elapsed()
        );
        let (bx, _) = mouse.pointer().unwrap();
        assert!(
            (1280 - 100..1280 - 10).contains(&bx),
            "back just inside the right edge: x {bx}"
        );
    }
}

async fn run_by_size() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (_server, url) = server().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sharer = device("sharer", &da);
    let receiver = device("receiver", &db);
    let size = (169, 143); // 639 by 540 units
    let monitors = Monitors {
        inner: open_x11(RECEIVER).unwrap(),
        displays: vec![
            Bounds {
                x: 0,
                y: 0,
                width: 1280,
                height: 1080,
            },
            Bounds {
                x: 1280,
                y: 0,
                width: 640,
                height: 540,
            },
        ],
        mm: vec![size, size],
    };
    let sharers = Kvm::of(&sharer).unwrap();
    assert!(sharers.use_input_desktop(Arc::from(open_x11(SHARER).unwrap())));
    let receivers = Kvm::of(&receiver).unwrap();
    assert!(receivers.use_input_desktop(Arc::new(monitors)));
    sign_in(&sharer, &url, "1:ann").await;
    sign_in(&receiver, &url, "1:ann").await;
    let rid = receiver.id().to_string();
    until("the two know each other", || {
        sharer.config.locked().relation(&rid) == Some(Relation::Device)
            && receiver.config.locked().relation(sharer.id()) == Some(Relation::Device)
    })
    .await;
    receiver
        .set_keyboard_mouse_options(true, false, false)
        .unwrap();
    sharer.place_screen(&rid, Some((1280, 0))).unwrap();
    receiver.start_keyboard_mouse();
    sharer.start_keyboard_mouse();
    until(
        "the receiver's monitors, the same size side by side",
        || {
            let arranged = sharer.arranged_screens();
            let d: Vec<_> = arranged[0]
                .displays
                .iter()
                .map(|d| (d.x, d.y, d.width, d.height))
                .collect();
            d == [(0, 0, 639, 540), (639, 0, 639, 540)]
        },
    )
    .await;

    let mouse = open_x11(SHARER).unwrap();
    let screen = open_x11(RECEIVER).unwrap();
    let on_receiver = || sharer.keyboard_mouse_status().controlling.is_some();
    let step = |dx: i32, dy: i32| {
        mouse.inject(&Event::Motion { dx, dy }).unwrap();
        tokio::time::sleep(Duration::from_millis(300))
    };
    // Over at 300 units down: 600 pixels down the dense monitor.
    mouse.warp(600, 300).unwrap();
    step(5000, 0).await;
    until("input on the receiver", || {
        on_receiver() && receiver.keyboard_mouse_status().controlled_by.is_some()
    })
    .await;
    let (x, y) = screen.pointer().unwrap();
    assert!(x <= 4 && (y - 600).abs() <= 2, "entered at {x}, {y}");
    // Up 200 pixels there, and back: 100 units up here.
    step(0, -200).await;
    step(-600, 0).await;
    until("input back on the sharer", || !on_receiver()).await;
    let (x, y) = mouse.pointer().unwrap();
    assert!(x >= 1270 && (y - 200).abs() <= 2, "back at {x}, {y}");
}

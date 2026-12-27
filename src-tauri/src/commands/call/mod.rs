//! Calls, which this app plays: placed, answered and controlled.

mod test;
mod video;
mod window;

use remotesync_core::api::Res;
use std::sync::Arc;

use test::CameraFailed;
use video::{VIDEO_SINK, video_message};
use window::{call_window, share_control};

pub use test::*;
pub use video::*;
pub use window::*;

/// The call in progress (one at a time), for muting and hanging up.
static CALL: std::sync::Mutex<Option<Arc<remotesync_desktop::call::Control>>> =
    std::sync::Mutex::new(None);

/// A call's news, for the window: with whom, and what became of it.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CallUpdate {
    peer: String,
    #[serde(flatten)]
    event: remotesync_desktop::call::Event,
}

/// The call in progress as the call window shows it (`call_state`, and the
/// `call-state` event at every change).
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CallState {
    /// With whom.
    peer: String,
    /// `calling` (ringing the other side), `ringing` (the other side
    /// rings), `connecting` (answered here) or `connected`.
    stage: &'static str,
    /// When it connected (Unix time in milliseconds).
    since: Option<u64>,
    muted: bool,
    /// The other side muted, or has no microphone or no speakers.
    peer_sound: remotesync_desktop::call::PeerSound,
    /// This side's microphones, speakers and cameras, and the ones in use;
    /// none until they were opened.
    devices: Option<remotesync_desktop::call::devices::Devices>,
    /// This side shares a screen or a window.
    sharing: bool,
    /// The other device controls the shared screen.
    controlled: bool,
    /// The other device asks to control the shared screen.
    control_requested: bool,
    /// This side's camera is sent.
    camera: bool,
    /// The other device's video comes.
    peer_video: bool,
}

static CALL_STATE: std::sync::Mutex<Option<CallState>> = std::sync::Mutex::new(None);

/// The call in progress, for the call window when it opens.
#[tauri::command]
pub fn call_state() -> Option<CallState> {
    CALL_STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Changes the call's state and tells the windows.
fn update_call_state(app: &tauri::AppHandle, change: impl FnOnce(&mut Option<CallState>)) {
    use tauri::Emitter;
    let now = {
        let mut state = CALL_STATE.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut state);
        state.clone()
    };
    let _ = app.emit("call-state", now);
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The windows hear of the call (`call` and `call-state` events); once it's
/// over, it's forgotten here and its window closes.
fn call_events(app: tauri::AppHandle, peer: String) -> remotesync_desktop::call::Events {
    use remotesync_desktop::call::Event;
    use tauri::Emitter;
    Arc::new(move |event| {
        if matches!(event, Event::Ended { .. }) {
            *CALL.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        match &event {
            Event::Sharing { on: true, .. } => share_control(&app, true),
            Event::Sharing { on: false, .. } | Event::Ended { .. } => share_control(&app, false),
            _ => {}
        }
        update_call_state(&app, |state| {
            if matches!(event, Event::Ended { .. }) {
                *state = None;
                return;
            }
            let Some(s) = state.as_mut() else { return };
            match &event {
                Event::Ringing => s.stage = "ringing",
                Event::Connected { .. } => {
                    s.stage = "connected";
                    s.since = Some(unix_ms());
                }
                Event::PeerSound(sound) => s.peer_sound = *sound,
                Event::Devices(d) => s.devices = Some(d.clone()),
                Event::Sharing { on, .. } => {
                    s.sharing = *on;
                    s.controlled &= *on;
                    s.control_requested &= *on;
                }
                Event::ControlRequested => s.control_requested = true,
                Event::Controlled { on } => {
                    s.controlled = *on;
                    s.control_requested = false;
                }
                Event::Camera { on, .. } => s.camera = *on,
                Event::PeerVideo { on } => s.peer_video = *on,
                Event::Ended { .. } => {}
            }
        });
        if matches!(event, Event::Ended { .. }) {
            call_window(&app, None);
            *VIDEO_SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else if matches!(event, Event::ControlRequested) {
            call_window(&app, Some(peer.clone()));
        }
        // A video call: the camera once connected.
        if matches!(event, Event::Connected { .. })
            && WANT_CAMERA.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            std::thread::spawn(|| {
                if let Err(e) = call_camera(true) {
                    log::info!("call: the camera: {e}");
                }
            });
        }
        if let Event::Camera { on: false, why } = &event
            && !why.is_empty()
        {
            let _ = app.emit("call-camera-failed", CameraFailed::new(why.clone()));
        }
        let _ = app.emit(
            "call",
            CallUpdate {
                peer: peer.clone(),
                event,
            },
        );
    })
}

fn start_call(
    app: &tauri::AppHandle,
    peer: &str,
    stage: &'static str,
    make: impl FnOnce() -> Arc<remotesync_desktop::call::Control>,
) -> Res<()> {
    let mut call = CALL.lock().unwrap_or_else(|e| e.into_inner());
    if call.as_ref().is_some_and(|c| !c.is_over()) {
        return Err("A call is in progress. Hang up first.".into());
    }
    // The state first: the call's first news may come before `make` returns.
    update_call_state(app, |state| {
        *state = Some(CallState {
            peer: peer.to_string(),
            stage,
            since: None,
            muted: false,
            peer_sound: Default::default(),
            devices: None,
            sharing: false,
            controlled: false,
            control_requested: false,
            camera: false,
            peer_video: false,
        });
    });
    let made = make();
    // Frames to the call window's channel, once it asks for them.
    made.set_video_sink(Some(Arc::new(|f| {
        let channel = VIDEO_SINK.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(channel) = channel {
            let _ = channel.send(tauri::ipc::InvokeResponseBody::Raw(video_message(&f)));
        }
    })));
    *call = Some(made);
    drop(call);
    call_window(app, Some(peer.to_string()));
    Ok(())
}

/// The call placed is a video call: the camera starts once it connects.
static WANT_CAMERA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The incoming call that rings here (its ID), and its ringtone. (Only one rings at a time: others hear busy, or replace it.)
static RINGTONE: std::sync::Mutex<Option<(u64, remotesync_desktop::call::ring::Ring)>> =
    std::sync::Mutex::new(None);

/// Plays the ringtone for incoming call `id`, until it is answered,
/// declined or gone (or, should that not be heard of, for a little longer
/// than calls ring). A device that does not ring (Settings →
/// Notifications) gets no calls.
pub fn ring(id: u64) {
    use remotesync_desktop::call::ring::{Ring, Tune};
    let ringing = Ring::start(&remotesync_core::config::home_dir(), Tune::Ringtone);
    match ringing {
        Ok(r) => {
            *RINGTONE.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, r));
        }
        Err(e) => {
            log::warn!("call: the ringtone: {e:#}");
            return;
        }
    }
    std::thread::spawn(move || {
        std::thread::sleep(remotesync_desktop::call::RING_FOR + std::time::Duration::from_secs(5));
        stop_ringing(id);
    });
}

/// Incoming call `id` rings no longer. (Closing the speakers is not waited
/// for.)
pub fn stop_ringing(id: u64) {
    let mut ringing = RINGTONE.lock().unwrap_or_else(|e| e.into_inner());
    if ringing.as_ref().is_some_and(|(r, _)| *r == id) {
        *ringing = None;
    }
}

/// Calls `devices` (IDs: a person's online devices, which all ring; the
/// first to answer takes the call), shown as `name`: this app plays the call
/// (it runs in the user's session, with the microphone and speakers).
/// `video`: a video call (the camera starts once connected).
#[tauri::command]
pub fn call_place(
    app: tauri::AppHandle,
    devices: Vec<String>,
    name: String,
    video: Option<bool>,
) -> Res<()> {
    let home = remotesync_core::config::home_dir();
    WANT_CAMERA.store(video.unwrap_or(false), std::sync::atomic::Ordering::Relaxed);
    let events = call_events(app.clone(), name.clone());
    start_call(&app, &name, "calling", || {
        remotesync_desktop::call::place(&home, &devices, events)
    })
}

/// Answers incoming call `id`, from `from`.
#[tauri::command]
pub fn call_answer(app: tauri::AppHandle, id: u64, from: String) -> Res<()> {
    stop_ringing(id);
    WANT_CAMERA.store(false, std::sync::atomic::Ordering::Relaxed);
    let home = remotesync_core::config::home_dir();
    let events = call_events(app.clone(), from.clone());
    start_call(&app, &from, "connecting", || {
        remotesync_desktop::call::answer(&home, id, events)
    })
}

#[tauri::command]
pub fn call_decline(id: u64) -> Res<()> {
    stop_ringing(id);
    remotesync_desktop::call::decline(&remotesync_core::config::home_dir(), id)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub fn call_mute(app: tauri::AppHandle, muted: bool) -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.set_muted(muted);
    }
    update_call_state(&app, |state| {
        if let Some(s) = state.as_mut() {
            s.muted = muted;
        }
    });
    Ok(())
}

/// Shares a screen or a window with the call's other device: the system's
/// picker first. Async: it opens the sharing control, and on Windows a
/// window built while a synchronous command holds the main thread never
/// opens, and the app's window stops responding.
#[tauri::command]
pub async fn call_share() -> Res<()> {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => c
            .share(&remotesync_core::config::home_dir())
            .map_err(|e| format!("{e:#}")),
        None => Err("No call is in progress".into()),
    }
}

/// Answers the other device's request to control the shared screen.
#[tauri::command]
pub fn call_answer_control(app: tauri::AppHandle, allow: bool) -> Res<()> {
    update_call_state(&app, |state| {
        if let Some(s) = state.as_mut() {
            s.control_requested = false;
        }
    });
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match call {
        Some(c) => c.answer_control(allow).map_err(|e| format!("{e:#}")),
        None => Err("No call is in progress".into()),
    }
}

/// Takes control of the shared screen back.
#[tauri::command]
pub fn call_take_back() -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.take_back_control();
    }
    Ok(())
}

#[tauri::command]
pub fn call_stop_sharing() -> Res<()> {
    if let Some(c) = CALL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        c.stop_sharing();
    }
    Ok(())
}

#[tauri::command]
pub fn call_hang_up() -> Res<()> {
    let call = CALL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(c) = call {
        c.hang_up();
    }
    Ok(())
}

//! A call's microphone and speakers on Linux: GStreamer, on PipeWire's
//! PulseAudio server (or PulseAudio), a pipeline each. Where both are used,
//! PipeWire's echo canceller (WebRTC's audio processing,
//! `module-echo-cancel`) is loaded between them and the devices for as long
//! as they are open: without it, the other side hears itself back through
//! these speakers.

use std::cell::Cell;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::super::devices::{Device, Listed, Plan};
use super::{Captured, Open, Pull, Sound};

/// The echo canceller's devices, while a call runs.
const MIC: &str = "remotesync_call_mic";
const SPEAKERS: &str = "remotesync_call_speakers";

/// 48 kHz mono 16-bit samples.
const CAPS: &str = "audio/x-raw,format=S16LE,layout=interleaved,rate=48000,channels=1";

/// Samples the speakers take at a time (10 ms).
const CHUNK: usize = 480;

pub struct System;

impl Sound for System {
    fn list(&self) -> Listed {
        list().unwrap_or_else(|e| {
            log::info!("call: the sound devices: {e:#}");
            Listed::default()
        })
    }

    fn open(&self, plan: &Plan, captured: Captured, pull: Pull) -> Box<dyn Open> {
        let (mut from, mut to) = (
            plan.microphone.as_ref().map(|c| c.id.clone()),
            plan.speakers.as_ref().map(|c| c.id.clone()),
        );
        let mut canceller = None;
        if let (Some(m), Some(s)) = (&from, &to) {
            match Canceller::load(m, s) {
                Ok(c) => {
                    canceller = Some(c);
                    (from, to) = (Some(MIC.into()), Some(SPEAKERS.into()));
                }
                Err(e) => {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    log::warn!("call: no echo cancellation ({e:#}): use headphones");
                    if !SAID.swap(true, Ordering::Relaxed) {
                        eprintln!("No echo cancellation ({e:#}). Headphones are recommended.");
                    }
                }
            }
        }
        let works = |what: &str, p: Result<Side>| match p {
            Ok(p) => Some(p),
            Err(e) => {
                log::warn!("call: {what}: {e:#}");
                None
            }
        };
        Box::new(Both {
            microphone: from.and_then(|d| works("the microphone", microphone(&d, captured))),
            speakers: to.and_then(|d| works("the speakers", speakers(&d, pull))),
            _canceller: canceller,
        })
    }
}

/// What the PulseAudio server lists; a speaker's monitor is not a
/// microphone, and the canceller's devices are its own.
fn list() -> Result<Listed> {
    gst::init()?;
    let provider = gst::DeviceProviderFactory::by_name("pulsedeviceprovider")
        .context("GStreamer has no PulseAudio plugin (gstreamer1.0-plugins-good)")?;
    let mut listed = Listed::default();
    for d in provider.devices() {
        let property = |name: &str| {
            d.properties()
                .and_then(|p| p.get::<Option<String>>(name).ok().flatten())
        };
        let Some(id) = d
            .create_element(None)
            .ok()
            .and_then(|e| e.property::<Option<String>>("device"))
        else {
            continue;
        };
        if [MIC, SPEAKERS].contains(&id.as_str())
            || id == "auto_null"
            || id.ends_with(".monitor")
            || property("device.class").as_deref() == Some("monitor")
        {
            continue;
        }
        let default = d
            .properties()
            .and_then(|p| p.get::<bool>("is-default").ok())
            .unwrap_or(false);
        let (list, first) = if d.has_classes("Audio/Source") {
            (&mut listed.microphones, &mut listed.default_microphone)
        } else {
            (&mut listed.speakers, &mut listed.default_speakers)
        };
        if default {
            *first = Some(id.clone());
        }
        list.push(Device {
            id,
            name: d.display_name().to_string(),
        });
    }
    Ok(listed)
}

/// Dropped in this order: the canceller after what uses it.
struct Both {
    microphone: Option<Side>,
    speakers: Option<Side>,
    _canceller: Option<Canceller>,
}

impl Open for Both {
    fn microphone(&self) -> bool {
        self.microphone.as_ref().is_some_and(Side::works)
    }
    fn speakers(&self) -> bool {
        self.speakers.as_ref().is_some_and(Side::works)
    }
}

/// One side's pipeline, stopped when dropped.
struct Side {
    pipeline: gst::Pipeline,
    failed: Cell<bool>,
}

impl Side {
    fn start(pipeline: gst::Pipeline) -> Result<Side> {
        let side = Side {
            pipeline,
            failed: Cell::new(false),
        };
        side.pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| side.why())?;
        side.pipeline
            .state(gst::ClockTime::from_seconds(2))
            .0
            .map_err(|_| side.why())?;
        Ok(side)
    }

    /// The pipeline's error.
    fn why(&self) -> anyhow::Error {
        let msg = self
            .pipeline
            .bus()
            .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]));
        match msg.as_ref().map(|m| m.view()) {
            Some(gst::MessageView::Error(e)) => anyhow!("{}", e.error()),
            _ => anyhow!("it did not start"),
        }
    }

    fn works(&self) -> bool {
        if !self.failed.get()
            && let Some(msg) = self
                .pipeline
                .bus()
                .and_then(|b| b.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]))
        {
            if let gst::MessageView::Error(e) = msg.view() {
                log::warn!("call: a sound device failed: {}", e.error());
            }
            self.failed.set(true);
        }
        !self.failed.get()
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// `launch`, with the device of its element `device`, and its element `app`.
fn pipeline<T: IsA<gst::Element>>(launch: &str, device: &str) -> Result<(gst::Pipeline, T)> {
    gst::init().context("GStreamer")?;
    let p = gst::parse::launch(launch)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    p.by_name("device")
        .context("no device")?
        .set_property("device", device);
    let app = p
        .by_name("app")
        .and_then(|e| e.downcast::<T>().ok())
        .context("no app element")?;
    Ok((p, app))
}

fn microphone(device: &str, mut captured: Captured) -> Result<Side> {
    let (p, sink) = pipeline::<gst_app::AppSink>(
        &format!(
            "pulsesrc name=device client-name=RemoteSync buffer-time=60000 latency-time=10000 \
             ! audioconvert ! audioresample ! {CAPS} ! appsink name=app sync=false"
        ),
        device,
    )?;
    let mut pcm = Vec::new();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                    pcm.clear();
                    pcm.extend(
                        map.as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| i16::from_le_bytes(*b)),
                    );
                    captured(&pcm);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Side::start(p)
}

fn speakers(device: &str, mut pull: Pull) -> Result<Side> {
    let (p, src) = pipeline::<gst_app::AppSrc>(
        &format!(
            "appsrc name=app format=time block=true max-buffers=1 max-bytes=0 max-time=0 caps={CAPS} \
             ! audioconvert ! audioresample \
             ! pulsesink name=device client-name=RemoteSync sync=false buffer-time=40000 latency-time=10000"
        ),
        device,
    )?;
    // Each push waits until the device took what came before, so the pace is
    // the device's; the pipeline's stop ends it.
    p.set_state(gst::State::Paused)
        .map_err(|_| anyhow!("the device did not open"))?;
    std::thread::Builder::new()
        .name("call-speakers".into())
        .spawn(move || {
            let mut out = vec![0i16; CHUNK];
            loop {
                pull(&mut out);
                let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
                if src.push_buffer(gst::Buffer::from_mut_slice(bytes)).is_err() {
                    break;
                }
            }
        })?;
    Side::start(p)
}

/// PipeWire's echo canceller, loaded through its PulseAudio server (its
/// module's number), and unloaded when dropped.
struct Canceller(u32);

impl Canceller {
    /// Between these devices, after unloading one a call before left behind.
    fn load(microphone: &str, speakers: &str) -> Result<Canceller> {
        let listed = Command::new("pactl")
            .args(["list", "short", "modules"])
            .output()
            .context("pactl (pulseaudio-utils) is not installed")?;
        for line in String::from_utf8_lossy(&listed.stdout).lines() {
            if line.contains(MIC)
                && let Some(n) = line.split_whitespace().next().and_then(|n| n.parse().ok())
            {
                unload(n);
            }
        }
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-echo-cancel",
                "aec_method=webrtc",
                &format!("source_name={MIC}"),
                &format!("sink_name={SPEAKERS}"),
                &format!("source_master={microphone}"),
                &format!("sink_master={speakers}"),
                "source_properties=device.description=RemoteSync\\ call\\ microphone",
                "sink_properties=device.description=RemoteSync\\ call\\ speakers",
            ])
            .output()?;
        if !out.status.success() {
            bail!(
                "PipeWire's echo canceller did not load: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .map(Canceller)
            .context("pactl gave no module number")
    }
}

impl Drop for Canceller {
    fn drop(&mut self) {
        unload(self.0);
    }
}

fn unload(module: u32) {
    let _ = Command::new("pactl")
        .args(["unload-module", &module.to_string()])
        .output();
}

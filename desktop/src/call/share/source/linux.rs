//! The ScreenCast portal: its picker, and the PipeWire stream of what was
//! picked.

use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::{Picture, Source};

/// A GStreamer pipeline's BGRx pictures, and what keeps its source
/// open (the portal's session and its PipeWire connection).
struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    screen: Option<super::super::Screen>,
    _portal: Option<Portal>,
}

/// The portal's side of a share, kept while it runs.
struct Portal {
    _fd: OwnedFd,
    _session: ashpd::desktop::Session<Screencast>,
    _proxy: Screencast,
    _rt: tokio::runtime::Runtime,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Source for Pipeline {
    fn screen(&self) -> Option<super::super::Screen> {
        self.screen
    }

    fn next(&mut self, wait: Duration) -> Result<Option<(Picture, (u32, u32))>> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
        {
            match msg.view() {
                gst::MessageView::Error(e) => bail!("the capture failed: {}", e.error()),
                _ => bail!("the shared window or monitor is gone"),
            }
        }
        let nanos = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX);
        let Some(sample) = self
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(nanos))
        else {
            return Ok(None);
        };
        let caps = sample.caps().context("a picture without caps")?;
        let info = gstreamer_video::VideoInfo::from_caps(caps)?;
        let (w, h) = (info.width(), info.height());
        let buffer = sample.buffer().context("a sample without a picture")?;
        let map = buffer.map_readable()?;
        let stride = usize::try_from(*info.stride().first().unwrap_or(&0))?;
        let row = usize::try_from(w)? * 4;
        let rows = usize::try_from(h)?;
        // Packed as the encoder takes it, whatever the stride.
        let mut bgrx = Vec::with_capacity(row * rows);
        for r in 0..rows {
            let start = r * stride;
            let line = map
                .get(start..start + row)
                .ok_or_else(|| anyhow!("a picture shorter than its size"))?;
            bgrx.extend_from_slice(line);
        }
        Ok(Some((bgrx, (w, h))))
    }
}

fn launch(
    description: &str,
    portal: Option<Portal>,
    screen: Option<super::super::Screen>,
) -> Result<Box<dyn Source>> {
    gst::init()?;
    let pipeline = gst::parse::launch(description)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let sink = pipeline
        .by_name("sink")
        .context("no sink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;
    pipeline.set_state(gst::State::Playing)?;
    Ok(Box::new(Pipeline {
        pipeline,
        sink,
        screen,
        _portal: portal,
    }))
}

const TAIL: &str = "videoconvert ! video/x-raw,format=BGRx \
     ! appsink name=sink max-buffers=2 drop=true sync=false";

/// The ScreenCast portal's picker, then its PipeWire stream;
/// `REMOTESYNC_SHARE_TEST=1`: a test picture instead, without the
/// picker.
pub fn pick() -> Result<Box<dyn Source>> {
    if std::env::var_os("REMOTESYNC_SHARE_TEST").is_some() {
        return launch(
            &format!(
                "videotestsrc is-live=true pattern=ball \
                 ! video/x-raw,width=1280,height=720,framerate=30/1 ! {TAIL}"
            ),
            None,
            None,
        );
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let (proxy, session, node, fd, screen) = rt
        .block_on(async {
            let proxy = Screencast::new().await?;
            let session = proxy.create_session(Default::default()).await?;
            proxy
                .select_sources(
                    &session,
                    SelectSourcesOptions::default()
                        .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                        .set_cursor_mode(CursorMode::EMBEDDED)
                        .set_multiple(false)
                        .set_persist_mode(PersistMode::DoNot),
                )
                .await?
                .response()?;
            let streams = proxy
                .start(&session, None, Default::default())
                .await?
                .response()?;
            let first = streams
                .streams()
                .first()
                .ok_or_else(|| anyhow!("nothing was picked"))?;
            let node = first.pipe_wire_node_id();
            // A monitor, where the compositor puts it (a window has no
            // place to control).
            let screen = match (first.source_type(), first.size()) {
                (Some(t), Some((w, h))) if t == SourceType::MONITOR => Some(super::super::Screen {
                    origin: first.position(),
                    size: (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0)),
                }),
                _ => None,
            };
            let fd = proxy
                .open_pipe_wire_remote(&session, Default::default())
                .await?;
            anyhow::Ok((proxy, session, node, fd, screen))
        })
        .map_err(|e| {
            if format!("{e:#}").contains("Cancelled") {
                anyhow!("Sharing was cancelled")
            } else {
                e.context("the screen-sharing portal")
            }
        })?;
    let description = format!(
        "pipewiresrc fd={} path={node} do-timestamp=true keepalive-time=1000 ! {TAIL}",
        fd.as_raw_fd()
    );
    launch(
        &description,
        Some(Portal {
            _fd: fd,
            _session: session,
            _proxy: proxy,
            _rt: rt,
        }),
        screen,
    )
}

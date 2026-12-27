//! The devices' displays: virtual ones, with monitors declared over them.

use std::process::{Child, Command};
use std::time::Duration;

use remotesync_input::{
    Access, Bounds, Capture, Desktop, Event, Measured, around, confine, open_x11,
};

/// A display with declared monitors: the pointer kept on them as a desktop
/// keeps it ([`confine`]); everything else is the real display's.
pub struct Monitors {
    pub inner: Box<dyn Desktop>,
    pub displays: Vec<Bounds>,
    /// What each says its size is; none: unknown.
    pub mm: Vec<(u32, u32)>,
}

impl Desktop for Monitors {
    fn bounds(&self) -> anyhow::Result<Bounds> {
        Ok(around(&self.displays).unwrap())
    }
    fn displays(&self) -> anyhow::Result<Vec<Bounds>> {
        Ok(self.displays.clone())
    }
    fn measured(&self) -> anyhow::Result<Vec<Measured>> {
        let mut m: Vec<Measured> = self
            .displays
            .iter()
            .copied()
            .map(Measured::unknown)
            .collect();
        for (m, mm) in m.iter_mut().zip(&self.mm) {
            m.mm = Some(*mm);
        }
        Ok(m)
    }
    fn pointer(&self) -> anyhow::Result<(i32, i32)> {
        self.inner.pointer()
    }
    fn warp(&self, x: i32, y: i32) -> anyhow::Result<()> {
        self.inner.warp(x, y)
    }
    fn inject(&self, e: &Event) -> anyhow::Result<(i32, i32)> {
        if let Event::Motion { dx, dy } = *e {
            let p = self.inner.pointer()?;
            let to = confine(&self.displays, p, (p.0 + dx, p.1 + dy));
            return self.inner.inject(&Event::Motion {
                dx: to.0 - p.0,
                dy: to.1 - p.1,
            });
        }
        self.inner.inject(e)
    }
    fn release_all(&self) {
        self.inner.release_all()
    }
    fn capture(&self, sink: Box<dyn FnMut(Event) + Send>) -> anyhow::Result<Box<dyn Capture>> {
        self.inner.capture(sink)
    }
    fn access(&self) -> Access {
        self.inner.access()
    }
    fn request_access(&self) {
        self.inner.request_access()
    }
}

/// An Xvfb display, stopped when dropped.
pub struct Xvfb(Child);

impl Xvfb {
    pub fn start(display: &str, size: &str) -> Xvfb {
        // Wrapped at once, so it's stopped (and waited for) on every path.
        let x = Xvfb(
            Command::new("Xvfb")
                .args([display, "-screen", "0", size, "-nolisten", "tcp"])
                .spawn()
                .expect("Xvfb (needed for this test)"),
        );
        // Ready once it takes connections (a socket left by an earlier run
        // doesn't count).
        for _ in 0..100 {
            if open_x11(display).is_ok() {
                return x;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("Xvfb {display} didn't start");
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        // SIGTERM, so it removes its socket and lock file (SIGKILL leaves
        // them for the next run to trip on).
        let _ = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status();
        let _ = self.0.wait();
    }
}

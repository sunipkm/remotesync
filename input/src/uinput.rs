//! A virtual keyboard and pointer (the kernel's uinput), as Sunshine does:
//! the compositor takes them for real devices, so input from elsewhere
//! reaches everything, the lock screen included, which input through the
//! remote desktop portal doesn't (COSMIC keeps it out).
//!
//! The pointer is absolute (like a virtual machine's tablet) over the one
//! monitor, in its logical pixels: placed exactly, with no acceleration.
//! With several monitors compositors map such a device differently, so
//! it's used with one only (see `WaylandDesktop`, and [`crate::login`]).
//!
//! Needs write access to `/dev/uinput`: the package's udev rule gives it
//! to whoever is signed in at the computer (`uaccess`), and loads the
//! module.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail};
use rustix::ioctl::{IntegerSetter, NoArg, Opcode, Setter};

use crate::Bounds;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const INPUT_PROP_POINTER: u16 = 0;
const BUS_VIRTUAL: u16 = 6;
/// Keyboard keys (evdev codes) the keyboard has: all the ordinary ones.
const KEYS: std::ops::RangeInclusive<u16> = 1..=248;
/// Mouse buttons: left, right, middle, back, forward.
const BUTTONS: std::ops::RangeInclusive<u16> = 0x110..=0x114;
/// 120ths of a notch, the kernel's high-resolution wheel unit.
const NOTCH: i32 = 120;

const fn io(nr: u64) -> u64 {
    (b'U' as u64) << 8 | nr
}

const fn iow(nr: u64, size: u64) -> u64 {
    1 << 30 | size << 16 | io(nr)
}

const UI_DEV_CREATE: Opcode = io(1) as Opcode;
const UI_DEV_SETUP: Opcode = iow(3, std::mem::size_of::<Setup>() as u64) as Opcode;
const UI_ABS_SETUP: Opcode = iow(4, std::mem::size_of::<AbsSetup>() as u64) as Opcode;
const UI_SET_EVBIT: Opcode = iow(100, 4) as Opcode;
const UI_SET_KEYBIT: Opcode = iow(101, 4) as Opcode;
const UI_SET_RELBIT: Opcode = iow(102, 4) as Opcode;
const UI_SET_ABSBIT: Opcode = iow(103, 4) as Opcode;
const UI_SET_PROPBIT: Opcode = iow(110, 4) as Opcode;

#[repr(C)]
struct Setup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct AbsSetup {
    code: u16,
    absinfo: AbsInfo,
}

#[repr(C)]
struct InputEvent {
    /// The kernel's `struct timeval` here: two longs, left zero.
    time: [std::ffi::c_long; 2],
    kind: u16,
    code: u16,
    value: i32,
}

/// One virtual device; destroyed with its file.
struct Device(File);

impl Device {
    fn new(name: &str, setup: impl FnOnce(&File) -> Result<()>) -> Result<Device> {
        let f = OpenOptions::new()
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open("/dev/uinput")
            .context(
                "opening /dev/uinput (RemoteSync's package permits it for the logged-in user)",
            )?;
        setup(&f)?;
        let mut s = Setup {
            bustype: BUS_VIRTUAL,
            vendor: 0x5253,
            product: 1,
            version: 1,
            name: [0; 80],
            ff_effects_max: 0,
        };
        // (The last byte stays 0.)
        for (to, from) in s.name.iter_mut().take(79).zip(name.as_bytes()) {
            *to = *from;
        }
        ioctl_ptr::<UI_DEV_SETUP, _>(&f, s)?;
        // SAFETY: the request takes no argument.
        if let Err(e) = unsafe { rustix::ioctl::ioctl(&f, NoArg::<UI_DEV_CREATE>::new()) } {
            bail!("creating {name}: {}", std::io::Error::from(e));
        }
        Ok(Device(f))
    }

    /// Events, then a report.
    fn send(&mut self, events: &[(u16, u16, i32)]) -> Result<()> {
        let mut buf = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<InputEvent>());
        for &(kind, code, value) in events.iter().chain([(EV_SYN, SYN_REPORT, 0)].iter()) {
            let e = InputEvent {
                time: [0, 0],
                kind,
                code,
                value,
            };
            // SAFETY: a plain repr(C) value, read as its bytes.
            buf.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    (&e as *const InputEvent).cast::<u8>(),
                    std::mem::size_of::<InputEvent>(),
                )
            });
        }
        self.0.write_all(&buf)?;
        Ok(())
    }
}

fn ioctl_int<const REQ: Opcode>(f: &File, v: u16) -> Result<()> {
    // SAFETY: the request takes an int by value.
    if let Err(e) = unsafe { rustix::ioctl::ioctl(f, IntegerSetter::<REQ>::new_usize(v.into())) } {
        bail!("uinput setup: {}", std::io::Error::from(e));
    }
    Ok(())
}

fn ioctl_ptr<const REQ: Opcode, T>(f: &File, v: T) -> Result<()> {
    // SAFETY: the request reads a T of its size.
    if let Err(e) = unsafe { rustix::ioctl::ioctl(f, Setter::<REQ, T>::new(v)) } {
        bail!("uinput setup: {}", std::io::Error::from(e));
    }
    Ok(())
}

/// The virtual keyboard and pointer, over one monitor.
pub(crate) struct Uinput {
    keyboard: Device,
    pointer: Device,
    /// The monitor the pointer spans (logical pixels).
    pub(crate) monitor: Bounds,
    /// Wheel not yet a whole notch (x, y).
    wheel: (i32, i32),
}

impl Uinput {
    pub(crate) fn new(monitor: Bounds) -> Result<Uinput> {
        let keyboard = Device::new("RemoteSync keyboard", |f| {
            ioctl_int::<UI_SET_EVBIT>(f, EV_KEY)?;
            for k in KEYS {
                ioctl_int::<UI_SET_KEYBIT>(f, k)?;
            }
            Ok(())
        })?;
        let pointer = Device::new("RemoteSync pointer", |f| {
            ioctl_int::<UI_SET_PROPBIT>(f, INPUT_PROP_POINTER)?;
            ioctl_int::<UI_SET_EVBIT>(f, EV_KEY)?;
            for b in BUTTONS {
                ioctl_int::<UI_SET_KEYBIT>(f, b)?;
            }
            ioctl_int::<UI_SET_EVBIT>(f, EV_REL)?;
            for r in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                ioctl_int::<UI_SET_RELBIT>(f, r)?;
            }
            ioctl_int::<UI_SET_EVBIT>(f, EV_ABS)?;
            for (code, size) in [(ABS_X, monitor.width), (ABS_Y, monitor.height)] {
                ioctl_int::<UI_SET_ABSBIT>(f, code)?;
                ioctl_ptr::<UI_ABS_SETUP, _>(
                    f,
                    AbsSetup {
                        code,
                        absinfo: AbsInfo {
                            value: 0,
                            minimum: 0,
                            maximum: (size - 1).max(1),
                            fuzz: 0,
                            flat: 0,
                            resolution: 0,
                        },
                    },
                )?;
            }
            Ok(())
        })?;
        Ok(Uinput {
            keyboard,
            pointer,
            monitor,
            wheel: (0, 0),
        })
    }

    /// The pointer to (x, y) in layout coordinates, on the monitor.
    pub(crate) fn place(&mut self, x: i32, y: i32) -> Result<()> {
        let m = self.monitor;
        self.pointer.send(&[
            (EV_ABS, ABS_X, (x - m.x).clamp(0, m.width - 1)),
            (EV_ABS, ABS_Y, (y - m.y).clamp(0, m.height - 1)),
        ])
    }

    pub(crate) fn button(&mut self, code: u32, down: bool) -> Result<()> {
        self.pointer.send(&[(EV_KEY, code as u16, i32::from(down))])
    }

    pub(crate) fn key(&mut self, code: u32, down: bool) -> Result<()> {
        self.keyboard
            .send(&[(EV_KEY, code as u16, i32::from(down))])
    }

    /// Scrolling in 120ths of a notch, positive away from the user (up)
    /// and to the right, as [`crate::Event::Wheel`] has it.
    pub(crate) fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.wheel.0 += dx;
        self.wheel.1 += dy;
        let (nx, ny) = (self.wheel.0 / NOTCH, self.wheel.1 / NOTCH);
        self.wheel.0 -= nx * NOTCH;
        self.wheel.1 -= ny * NOTCH;
        let mut e = Vec::new();
        if dy != 0 {
            e.push((EV_REL, REL_WHEEL_HI_RES, dy));
        }
        if dx != 0 {
            e.push((EV_REL, REL_HWHEEL_HI_RES, dx));
        }
        if ny != 0 {
            e.push((EV_REL, REL_WHEEL, ny));
        }
        if nx != 0 {
            e.push((EV_REL, REL_HWHEEL, nx));
        }
        if e.is_empty() {
            return Ok(());
        }
        self.pointer.send(&e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As linux/uinput.h has them (and the structs' sizes with them).
    #[test]
    fn ioctl_numbers_match_the_kernel() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_RELBIT, 0x4004_5566);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(UI_SET_PROPBIT, 0x4004_556e);
        assert_eq!(std::mem::size_of::<InputEvent>(), 24);
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// Makes the devices (needs /dev/uinput access) and finds them among
    /// the kernel's input devices; moves nothing.
    #[test]
    #[ignore = "needs /dev/uinput: cargo test -p remotesync-input -- --ignored"]
    fn devices_appear() {
        let u = Uinput::new(Bounds {
            x: 0,
            y: 0,
            width: 1504,
            height: 1003,
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let listed = std::fs::read_to_string("/proc/bus/input/devices").unwrap();
        assert!(listed.contains("RemoteSync keyboard"), "{listed}");
        assert!(listed.contains("RemoteSync pointer"));
        drop(u);
    }
}

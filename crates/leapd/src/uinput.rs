//! Kernel input devices for mirroring: a multitouch screen, a keyboard, and
//! a wheel pointer.
//!
//! uinput devices reach Denial through libinput like real hardware, so
//! gestures, the on-screen keyboard and the lock screen all see real touches
//! and keys. Denial maps a new touchscreen to the built-in panel and runs its
//! native coordinates through the output's transform; the touchscreen here
//! therefore reports native panel axes, and `Devices::handle` turns the
//! viewer's upright coordinates into them.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail};
use leap_proto::Input;

use crate::mirror::Transform;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_TOOL_FINGER: u16 = 0x145;
const BTN_TOUCH: u16 = 0x14a;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const INPUT_PROP_DIRECT: u32 = 0x01;
const BUS_VIRTUAL: u16 = 0x06;

/// Touch coordinates run 0..=RANGE on both native axes.
const RANGE: i32 = 32767;
/// Units per millimetre: RANGE is about 15 cm, a phone-sized panel.
const RESOLUTION: i32 = 218;
const SLOTS: usize = 10;

const fn iow(number: u64, size: usize) -> libc::c_ulong {
    ((1u64 << 30) | ((size as u64) << 16) | ((b'U' as u64) << 8) | number) as libc::c_ulong
}
const fn io(number: u64) -> libc::c_ulong {
    (((b'U' as u64) << 8) | number) as libc::c_ulong
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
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
struct UinputAbsSetup {
    code: u16,
    absinfo: AbsInfo,
}

const UI_DEV_CREATE: libc::c_ulong = io(1);
const UI_DEV_DESTROY: libc::c_ulong = io(2);
const UI_DEV_SETUP: libc::c_ulong = iow(3, std::mem::size_of::<UinputSetup>());
const UI_ABS_SETUP: libc::c_ulong = iow(4, std::mem::size_of::<UinputAbsSetup>());
const UI_SET_EVBIT: libc::c_ulong = iow(100, 4);
const UI_SET_KEYBIT: libc::c_ulong = iow(101, 4);
const UI_SET_RELBIT: libc::c_ulong = iow(102, 4);
const UI_SET_ABSBIT: libc::c_ulong = iow(103, 4);
const UI_SET_PROPBIT: libc::c_ulong = iow(110, 4);

/// One uinput device.
struct Device {
    file: File,
    batch: Vec<u8>,
}

/// Debugging without /dev/uinput: LEAPD_INPUT_LOG=/path makes each device
/// a plain file (/path.0 touch, .1 keyboard, .2 pointer) that receives the
/// raw input_event stream the kernel would have.
pub fn log_path() -> Option<std::path::PathBuf> {
    std::env::var_os("LEAPD_INPUT_LOG").map(Into::into)
}

impl Device {
    fn open() -> Result<File> {
        if let Some(path) = log_path() {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 3;
            let mut name = path.into_os_string();
            name.push(format!(".{index}"));
            return OpenOptions::new()
                .create(true)
                .append(true)
                .open(&name)
                .with_context(|| format!("{name:?}"));
        }
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")
            .context("/dev/uinput")
    }

    fn ioctl(file: &File, request: libc::c_ulong, value: libc::c_ulong) -> Result<()> {
        if log_path().is_some() {
            return Ok(());
        }
        // SAFETY: uinput ioctls taking an integer.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, value) } < 0 {
            bail!("uinput ioctl {request:#x}: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn ioctl_ptr<T>(file: &File, request: libc::c_ulong, value: &T) -> Result<()> {
        if log_path().is_some() {
            return Ok(());
        }
        // SAFETY: uinput ioctls reading one T.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, value as *const T) } < 0 {
            bail!("uinput ioctl {request:#x}: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn create(file: File, name: &str, product: u16) -> Result<Device> {
        let mut setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1eaf,
                product,
                version: 1,
            },
            name: [0; 80],
            ff_effects_max: 0,
        };
        setup.name[..name.len()].copy_from_slice(name.as_bytes());
        Self::ioctl_ptr(&file, UI_DEV_SETUP, &setup)?;
        Self::ioctl(&file, UI_DEV_CREATE, 0)?;
        Ok(Device {
            file,
            batch: Vec::with_capacity(24 * 16),
        })
    }

    fn abs(file: &File, code: u16, minimum: i32, maximum: i32, resolution: i32) -> Result<()> {
        Self::ioctl(file, UI_SET_ABSBIT, code as _)?;
        Self::ioctl_ptr(
            file,
            UI_ABS_SETUP,
            &UinputAbsSetup {
                code,
                absinfo: AbsInfo {
                    value: 0,
                    minimum,
                    maximum,
                    fuzz: 0,
                    flat: 0,
                    resolution,
                },
            },
        )
    }

    fn event(&mut self, kind: u16, code: u16, value: i32) {
        // struct input_event: a zero timeval (the kernel stamps it), then
        // type, code, value.
        self.batch
            .extend_from_slice(&[0u8; std::mem::size_of::<libc::timeval>()]);
        self.batch.extend_from_slice(&kind.to_ne_bytes());
        self.batch.extend_from_slice(&code.to_ne_bytes());
        self.batch.extend_from_slice(&value.to_ne_bytes());
    }

    fn sync(&mut self) -> Result<()> {
        self.event(EV_SYN, SYN_REPORT, 0);
        let result = self.file.write_all(&self.batch);
        self.batch.clear();
        result.context("writing input events")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = Self::ioctl(&self.file, UI_DEV_DESTROY, 0);
    }
}

pub struct Devices {
    touch: Device,
    keyboard: Device,
    pointer: Device,
    /// The viewer's contact id in each slot.
    slots: [Option<u32>; SLOTS],
    tracking: i32,
    /// Leftover wheel fractions, in 1/120 detents.
    wheel: (f32, f32),
}

impl Devices {
    pub fn create() -> Result<Devices> {
        let file = Device::open()?;
        for bit in [EV_SYN, EV_KEY, EV_ABS] {
            Device::ioctl(&file, UI_SET_EVBIT, bit as _)?;
        }
        Device::ioctl(&file, UI_SET_KEYBIT, BTN_TOUCH as _)?;
        Device::ioctl(&file, UI_SET_KEYBIT, BTN_TOOL_FINGER as _)?;
        Device::ioctl(&file, UI_SET_PROPBIT, INPUT_PROP_DIRECT as _)?;
        Device::abs(&file, ABS_X, 0, RANGE, RESOLUTION)?;
        Device::abs(&file, ABS_Y, 0, RANGE, RESOLUTION)?;
        Device::abs(&file, ABS_MT_SLOT, 0, SLOTS as i32 - 1, 0)?;
        Device::abs(&file, ABS_MT_TRACKING_ID, 0, 65535, 0)?;
        Device::abs(&file, ABS_MT_POSITION_X, 0, RANGE, RESOLUTION)?;
        Device::abs(&file, ABS_MT_POSITION_Y, 0, RANGE, RESOLUTION)?;
        let touch = Device::create(file, "leap touchscreen", 1)?;

        let file = Device::open()?;
        for bit in [EV_SYN, EV_KEY] {
            Device::ioctl(&file, UI_SET_EVBIT, bit as _)?;
        }
        // Every ordinary key, plus the phone's own (power, volume, back...).
        for code in 1..=248u16 {
            Device::ioctl(&file, UI_SET_KEYBIT, code as _)?;
        }
        let keyboard = Device::create(file, "leap keyboard", 2)?;

        let file = Device::open()?;
        for bit in [EV_SYN, EV_KEY, EV_REL, EV_ABS] {
            Device::ioctl(&file, UI_SET_EVBIT, bit as _)?;
        }
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            Device::ioctl(&file, UI_SET_KEYBIT, code as _)?;
        }
        for code in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
            Device::ioctl(&file, UI_SET_RELBIT, code as _)?;
        }
        Device::abs(&file, ABS_X, 0, RANGE, 0)?;
        Device::abs(&file, ABS_Y, 0, RANGE, 0)?;
        let pointer = Device::create(file, "leap pointer", 3)?;

        Ok(Devices {
            touch,
            keyboard,
            pointer,
            slots: [None; SLOTS],
            tracking: 0,
            wheel: (0.0, 0.0),
        })
    }

    fn native(x: f32, y: f32, transform: Transform) -> (i32, i32) {
        let (nx, ny) = transform.logical_to_native(
            f64::from(x.clamp(0.0, 1.0)),
            f64::from(y.clamp(0.0, 1.0)),
        );
        (
            (nx * f64::from(RANGE)).round() as i32,
            (ny * f64::from(RANGE)).round() as i32,
        )
    }

    fn active(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }

    pub fn handle(&mut self, input: Input, transform: Transform) -> Result<()> {
        match input {
            Input::TouchDown { id, x, y } => {
                if self.slots.contains(&Some(id)) {
                    return self.handle(Input::TouchMove { id, x, y }, transform);
                }
                let Some(slot) = self.slots.iter().position(Option::is_none) else {
                    return Ok(());
                };
                let first = self.active() == 0;
                self.slots[slot] = Some(id);
                self.tracking = (self.tracking + 1) % 65535;
                let (nx, ny) = Self::native(x, y, transform);
                let touch = &mut self.touch;
                touch.event(EV_ABS, ABS_MT_SLOT, slot as i32);
                touch.event(EV_ABS, ABS_MT_TRACKING_ID, self.tracking);
                touch.event(EV_ABS, ABS_MT_POSITION_X, nx);
                touch.event(EV_ABS, ABS_MT_POSITION_Y, ny);
                if first {
                    touch.event(EV_KEY, BTN_TOUCH, 1);
                    touch.event(EV_KEY, BTN_TOOL_FINGER, 1);
                    touch.event(EV_ABS, ABS_X, nx);
                    touch.event(EV_ABS, ABS_Y, ny);
                }
                touch.sync()
            }
            Input::TouchMove { id, x, y } => {
                let Some(slot) = self.slots.iter().position(|slot| *slot == Some(id)) else {
                    return Ok(());
                };
                let (nx, ny) = Self::native(x, y, transform);
                let touch = &mut self.touch;
                touch.event(EV_ABS, ABS_MT_SLOT, slot as i32);
                touch.event(EV_ABS, ABS_MT_POSITION_X, nx);
                touch.event(EV_ABS, ABS_MT_POSITION_Y, ny);
                if slot == self.slots.iter().position(Option::is_some).unwrap_or(slot) {
                    touch.event(EV_ABS, ABS_X, nx);
                    touch.event(EV_ABS, ABS_Y, ny);
                }
                touch.sync()
            }
            Input::TouchUp { id } => {
                let Some(slot) = self.slots.iter().position(|slot| *slot == Some(id)) else {
                    return Ok(());
                };
                self.slots[slot] = None;
                let last = self.active() == 0;
                let touch = &mut self.touch;
                touch.event(EV_ABS, ABS_MT_SLOT, slot as i32);
                touch.event(EV_ABS, ABS_MT_TRACKING_ID, -1);
                if last {
                    touch.event(EV_KEY, BTN_TOUCH, 0);
                    touch.event(EV_KEY, BTN_TOOL_FINGER, 0);
                }
                touch.sync()
            }
            Input::TouchCancel => {
                let held: Vec<u32> = self.slots.iter().flatten().copied().collect();
                for id in held {
                    self.handle(Input::TouchUp { id }, transform)?;
                }
                Ok(())
            }
            Input::Key { code, pressed } => {
                if code == 0 || code > 248 {
                    return Ok(());
                }
                self.keyboard.event(EV_KEY, code, i32::from(pressed));
                self.keyboard.sync()
            }
            Input::Scroll { x, y, dx, dy } => {
                // The pointer maps over the logical desktop, upright: with the
                // phone as the only screen, that is the picture itself.
                let to_range = |value: f32| (value.clamp(0.0, 1.0) * RANGE as f32).round() as i32;
                let pointer = &mut self.pointer;
                pointer.event(EV_ABS, ABS_X, to_range(x));
                pointer.event(EV_ABS, ABS_Y, to_range(y));
                self.wheel.0 += dx * 120.0;
                self.wheel.1 += dy * 120.0;
                let (hi_x, hi_y) = (self.wheel.0.trunc() as i32, self.wheel.1.trunc() as i32);
                self.wheel.0 -= hi_x as f32;
                self.wheel.1 -= hi_y as f32;
                // evdev wheels count up as scrolling up; the protocol's dy is
                // positive downward.
                if hi_y != 0 {
                    pointer.event(EV_REL, REL_WHEEL_HI_RES, -hi_y);
                    if hi_y.abs() >= 120 {
                        pointer.event(EV_REL, REL_WHEEL, -hi_y / 120);
                    }
                }
                if hi_x != 0 {
                    pointer.event(EV_REL, REL_HWHEEL_HI_RES, hi_x);
                    if hi_x.abs() >= 120 {
                        pointer.event(EV_REL, REL_HWHEEL, hi_x / 120);
                    }
                }
                pointer.sync()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_linux() {
        // From <linux/uinput.h> on 64-bit Linux.
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_DEV_SETUP, 0x405c5503);
        assert_eq!(UI_ABS_SETUP, 0x401c5504);
        assert_eq!(UI_SET_EVBIT, 0x40045564);
        assert_eq!(UI_SET_ABSBIT, 0x40045567);
        assert_eq!(UI_SET_PROPBIT, 0x4004556e);
    }

    #[test]
    fn touches_land_in_native_axes() {
        // Upright top-left on a panel rotated 90 is native (0, 1).
        assert_eq!(Devices::native(0.0, 0.0, Transform::Rotate90), (0, RANGE));
        assert_eq!(Devices::native(1.0, 0.5, Transform::Normal), (RANGE, RANGE / 2 + 1));
    }
}

//! The local terminal while a remote one runs: raw mode in, VT sequences
//! both ways (which Windows consoles need asking for).

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

static RAW: AtomicBool = AtomicBool::new(false);

pub struct RawMode {
    #[cfg(windows)]
    saved: (u32, u32),
}

impl RawMode {
    pub fn enter() -> Result<RawMode> {
        crossterm::terminal::enable_raw_mode()?;
        RAW.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        {
            Ok(RawMode {
                saved: windows::enable_vt(),
            })
        }
        #[cfg(not(windows))]
        Ok(RawMode {})
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(windows)]
        windows::restore(self.saved);
        restore();
    }
}

/// The terminal's size, 80x24 when it has none (some pseudo-terminals
/// report 0x0).
pub fn size() -> leap_proto::Pty {
    match crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => leap_proto::Pty { cols, rows },
        _ => leap_proto::Pty { cols: 80, rows: 24 },
    }
}

/// Leaves raw mode if it is on; safe to call any time.
pub fn restore() {
    if RAW.swap(false, Ordering::Relaxed) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    /// Arrow keys and friends arrive as VT sequences, and the remote shell's
    /// colors and cursor movement render. Returns the modes to restore.
    pub fn enable_vt() -> (u32, u32) {
        // SAFETY: console mode calls on this process's standard handles.
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            let output = GetStdHandle(STD_OUTPUT_HANDLE);
            let (mut in_mode, mut out_mode) = (0, 0);
            GetConsoleMode(input, &mut in_mode);
            GetConsoleMode(output, &mut out_mode);
            SetConsoleMode(input, in_mode | ENABLE_VIRTUAL_TERMINAL_INPUT);
            SetConsoleMode(output, out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            (in_mode, out_mode)
        }
    }

    pub fn restore((in_mode, out_mode): (u32, u32)) {
        // SAFETY: as above.
        unsafe {
            SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), in_mode);
            SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), out_mode);
        }
    }
}

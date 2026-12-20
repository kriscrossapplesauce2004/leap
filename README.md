# leap

adb and scrcpy, for [Denial Mobile](https://denialwm.org/mobile/) phones.

Denial phones run mainline Linux (Arch Linux ARM, linux-perpetua) and already
speak SSH over USB, so leap doesn't reinvent a transport. It's a small daemon
on the phone (`leapd`) that `ssh` starts on demand, speaking one multiplexed
binary protocol over that SSH session's stdin and stdout. On your computer
there's a CLI (`leap`) and a GPUI window (`leap-viewer`) for mirroring.

```
leap info                       what the phone is, what leapd can do there
leap shell                      login shell (a real pty: vim, htop, resize)
leap shell -- pacman -Qi mesa   one command; exit code comes back
leap shell -s -- notify-send hi run inside the Denial session, as its user
leap push a.png b.png ~/Pictures
leap pull /var/log/pacman.log
leap logs -f -u deniald         journalctl, coloured when you're on a tty
leap logs -k                    kernel messages
leap shot                       PNG screenshot (via grim)
leap install foo.pkg.tar.zst    push + pacman -U
leap reboot [rescue|bootloader|poweroff]
leap clip get / leap clip set "text" / echo text | leap clip set
leap mirror                     the screen in a window, with touch, keys, sound
leap record out.h264 --seconds 10
```

Plugged in over USB, the phone is always `10.77.71.2`, which is the default.
Over Wi-Fi, pass `-H` with an address, `user@address` or a `~/.ssh/config`
alias, or set `LEAP_HOST`. Your keys, agent and ssh config work as usual.
leap runs ssh with `BatchMode=yes`, so put your key on the phone first
(`fastboot flash ssh-key ~/.ssh/id_ed25519.pub` from the rescue, as
phonewave describes).

## Mirroring

`leap mirror` opens `leap-viewer`:

- Left mouse is one finger. Ctrl + drag adds a second finger mirrored through
  the centre of the screen, for pinch and rotate.
- Right click is Back (sent to the focused app, like a phone's Back key).
  Middle click is Super, which opens Denial's applications by default.
- The wheel scrolls where the pointer is.
- Typing goes to the phone. Keys are sent as the US-layout key that types the
  same character, so text from any desktop layout comes out right on the
  phone's default keymap.
- The toolbar has Power, Volume, Back and Apps (Super). Hold Power as you
  would the real button. Shot saves a full-resolution PNG to `~/Pictures`.
- Sound plays through your default output with about 60 ms of buffer.
- The clipboard is shared both ways. When the viewer connects, the desktop's
  clipboard is copied to the phone.
- Rotating the phone reshapes the window.

Options: `--size 720` (shorter side in pixels, 0 for native), `--fps`,
`--mbps`, `--no-control`, `--no-audio`, `--software`.

The phone captures with `ext-image-copy-capture-v1` into DMA-BUFs, scales on
the GPU, and encodes H.264 on the SoC's encoder (Qualcomm Iris via V4L2). This
is phonewave's screen-record pipeline, adapted to send each frame as soon as
it's coded. Without a usable render node or encoder it falls back to
`wlr-screencopy` into shared memory and OpenH264 on the CPU. Frames are only
sent when the screen changes. When the network backs up, capture waits
instead of building a queue, so latency stays flat.

Touch goes through uinput: a 10-finger multitouch screen in the panel's
native axes, so Denial maps it like the real one, through the output's
rotation. There's also a keyboard and an absolute pointer for the wheel.

## Install

### On the phone

Build the package on the phone from a clone:

```
sudo pacman -S --needed base-devel rust git
git clone <this repository> && cd leap/packaging/arch && makepkg -si
```

The package installs `leapd`, a udev rule that gives `/dev/uinput` to the
`input` group (which phonewave puts the phone's user in), and loads the
`uinput` module at boot.

Without the package, `leap bootstrap path/to/leapd` copies an aarch64 leapd
(from CI, or `cargo build --release -p leapd --target aarch64-unknown-linux-gnu`)
to `~/.local/bin` on the phone. Everything works except touch and keys until
uinput is reachable:

```
leap shell -t -- 'sudo modprobe uinput && sudo chgrp input /dev/uinput && sudo chmod 660 /dev/uinput'
```

Optional on the phone: `grim` for `leap shot`, `pipewire` (`pw-record`) for
sound, `sudo` for `leap reboot` as a non-root user.

### On your computer

Linux and Windows are supported, on x86_64 and on ARM (aarch64). CI
(`.github/workflows/build.yml`) builds `leap` and `leap-viewer` for all four,
plus `leapd` for the phone. The aarch64 Linux build carries all three
binaries, so one download covers the phone and an ARM Linux PC (Snapdragon
laptops, Asahi Macs, a Raspberry Pi). To build them
yourself:

```
cargo build --release -p leap -p leap-viewer
```

On Linux the viewer needs the usual GPUI build dependencies (Wayland, xkbcommon,
X11/xcb, Vulkan, fontconfig, ALSA headers; see the workflow for a Debian/Ubuntu
list). GPUI 0.3 needs Rust 1.100 or newer. Release builds for Windows compile
Direct3D shaders with `fxc.exe`, so build those on Windows. Keep `leap-viewer`
next to `leap` or on `PATH`.

Windows reaches the phone over Wi-Fi only. The phone's USB network is CDC ECM,
which Windows has no driver for. Linux hosts use the cable.

## Protocol

`ssh phone leapd serve` writes `LEAP/1\n`, then both sides exchange frames:
a little-endian u32 length followed by a [postcard](https://postcard.jamesmunns.com/)
`Frame { channel, msg }`. Channel 0 is the handshake (`Hello`/`Welcome` with
version and device info). The client opens other channels with `Open(Request)`
and they run concurrently (a shell, a transfer, the video, the sound, the
clipboard), each answered with `Accepted` or `Error`. See
`crates/proto/src/lib.rs`.

| crate | what |
| --- | --- |
| `crates/proto` | messages, framing, the channel multiplexer |
| `crates/client` | starts ssh, handshakes, opens channels |
| `crates/leapd` | the phone side |
| `crates/leap` | the CLI |
| `crates/viewer` | the mirroring window |

## Status

Tested against a stand-in phone: headless sway at 1080x2400, over real SSH,
with leapd built for x86_64 and for aarch64 (the latter under qemu-user).
That covered:

- Shell, pty, exit codes, stdin, push/pull, logs, screenshots, install
- Clipboard sync both ways, on Wayland and X11 desktops
- The software video path, including rotation mid-stream, through the
  viewer on both Wayland and X11
- Touch, multitouch pinch, keys and wheel, checked at the raw evdev stream
  (`LEAPD_INPUT_LOG=/path` writes it to files instead of uinput)
- The sound plumbing, byte for byte

Not yet run on a real phone:

- The GPU and Iris encoder path
- Real `/dev/uinput`
- `pw-record` capturing real sound
- `leap reboot`
- The Windows viewer (x86_64 type-checks here; CI builds x86_64 and ARM)
- The aarch64 Linux viewer on real ARM hardware (it ran under qemu-user,
  mirroring the stand-in phone)

## Known limits

- Push and pull copy files, not directories.
- Sound is raw 48 kHz PCM, about 1.5 Mbit/s. Fine over USB, heavier over weak
  Wi-Fi. Use `--no-audio` there.
- The wheel moves a virtual pointer, which assumes the phone's screen is its
  only output.
- Keys with no US-layout equivalent (é, ß, …) aren't sent. Paste them through
  the shared clipboard instead.

## Debugging

`LEAPD_DEBUG=1` makes leapd log to stderr, which reaches you through ssh.
Other leapd environment variables:

- `LEAPD_NO_GPU=1` forces the software video path.
- `LEAP_OUTPUT=DSI-1` picks the output.
- `LEAP_WAYLAND_DISPLAY=/run/user/1000/wayland-1` picks the session.
- `LEAP_AUDIO_COMMAND` replaces the `pw-record` command.

On the computer, `LEAP_LOCAL="leapd serve"` talks to a local leapd instead of
ssh, which is how the tests above run without a phone.

## License

MIT. The GPU capture and V4L2 encoder code is adapted from phonewave's
screen-record (MIT). See `LICENSE`.

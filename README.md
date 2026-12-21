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
The phone's SSH takes keys only; `leap pair` (which `leap setup` runs first)
gets yours onto it and remembers the phone, so after that a bare `leap shell`
finds it on USB or Wi-Fi.

```
leap setup                      pair, then put leapd on the phone (see Install)
leap pair                       just the key and the remembering (see Pairing)
leap hotspot on|off             the phone as a Wi-Fi hotspot (see Pairing)
leap tether on|reverse|off      share internet over the cable (see Tethering)
```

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

### Quick: one line, then `leap setup`

```
curl -fsSL https://raw.githubusercontent.com/kriscrossapplesauce2004/leap/main/install.sh | sh
leap setup
```

The binaries live on this repository's `binaries` branch (one commit,
replaced on every build, so it stays small). `install.sh` shallow-clones it
into `~/.local/share/leap` (`/usr/local/share/leap` as root) and links `leap`
and `leap-viewer` into `~/.local/bin`; without git it downloads the same files.
`leap setup` then copies the phone's leapd from there to `~/.local/bin` on the
phone and, through sudo there (it asks for the phone password once),
installs the udev rule that lets mirroring touch and type. Run both again to
update. `PREFIX=dir` installs elsewhere.

Or skip the script: clone the branch anywhere that allows running programs
and put your platform's directory on PATH. `git pull` updates it.

```
git clone --depth 1 -b binaries https://github.com/kriscrossapplesauce2004/leap ~/leap
export PATH="$HOME/leap/linux-$(uname -m):$PATH"
```

These binaries run on old distros: `leap` is static (musl), and
`leap-viewer` needs glibc 2.31 or newer plus the system's xcb, xkbcommon,
Vulkan or GL, and ALSA libraries.

`leap setup` pairs first: see Pairing for how your key gets onto the phone.

### ChromeOS

Two ways, both handled by `install.sh`:

- In the Linux container (Crostini): run the one-liner there. It apt-installs
  the viewer's libraries too, so `leap mirror` works. When ChromeOS asks
  whether to connect the phone to Linux, say no: leave the cable with ChromeOS.
  Crostini reaches the phone through ChromeOS's network, which means
  `10.77.71.2` answers once the phone is ChromeOS's active connection (after
  `leap tether on`). Until then use the phone's Wi-Fi address:
  `leap -H 192.168.1.50 setup`, `leap -H 192.168.1.50 tether on`.
- In ChromeOS's root shell (developer mode, `sudo su`): the one-liner installs
  leap and a Wayland-only viewer into `/usr/local`, which is writable and
  allowed to run programs. `leap mirror` opens its window through Chrome's own
  Wayland server (`/run/chrome/wayland-0`); ChromeOS has no X11 libraries,
  hence the separate build. ChromeOS's GPU drivers can't draw into a Wayland
  window, so there the viewer paints on the CPU into shared memory (no
  clipboard sync in that mode yet; touchscreen fingers go over as multitouch,
  keys as raw key codes). `/root` is read-only, so
  `leap` there is a wrapper that keeps its SSH key and known hosts in
  `/usr/local/etc/leap`. The installer makes a key and prints it: put it on
  the phone. This shell sees the USB cable directly.

### Windows

In PowerShell:

```
irm https://raw.githubusercontent.com/kriscrossapplesauce2004/leap/main/install.ps1 | iex
```

That installs `leap.exe` (x64 or ARM64) to `%LOCALAPPDATA%\leap\bin` and puts
it on your PATH. It needs Windows' OpenSSH client (built into Windows 10 and
11; Settings > System > Optional features if it's missing).

Windows reaches the phone over Wi-Fi only (the phone's USB network is CDC ECM,
which Windows has no driver for), so join the phone's hotspot and run
`leap setup`; see Pairing. There's no prebuilt `leap-viewer.exe`: GPUI's
Direct3D shaders need the Windows SDK's `fxc.exe`, so build it on Windows
(`cargo build --release -p leap-viewer`, then put it next to `leap.exe`) or
take it from CI.

### macOS

The one-line `install.sh` works on macOS too (Apple silicon and Intel) and
installs the CLI to `~/.local/bin`. macOS has the USB network driver built in,
so the cable works like on Linux. The viewer needs Apple's tools: on the Mac,
`xcode-select --install`, then `cargo build --release -p leap-viewer` (GPUI's
runtime shaders mean the Command Line Tools are enough) and put
`target/release/leap-viewer` next to `leap`. `leap tether reverse` is Linux
only; `leap tether on` works.

### On the phone, as a package

Instead of `leap setup`, build the package on the phone from a clone:

```
sudo pacman -S --needed base-devel rust git
git clone https://github.com/kriscrossapplesauce2004/leap && cd leap/packaging/arch && makepkg -si
```

The package installs `leapd`, a udev rule that gives `/dev/uinput` to the
`input` group (which phonewave puts the phone's user in), and loads the
`uinput` module at boot. `leap setup` does the same by hand (`leapd setup`,
as root, writes the rule to `/etc`).

Optional on the phone: `grim` for `leap shot`, `pipewire` (`pw-record`) for
sound, `sudo` for `leap reboot`, `leap setup` and `leap tether` as a
non-root user.

### From source

`packaging/dist.sh` builds everything the `binaries` branch holds (static
musl `leap`, a glibc 2.31 viewer, the macOS and Windows CLIs, the phone's
leapd) from one x86_64 Debian/Ubuntu box, and `packaging/publish-binaries.sh`
pushes it. For your own machine:

```
cargo build --release -p leap -p leap-viewer
cargo build --release -p leapd --target aarch64-unknown-linux-gnu
```

On Linux the viewer needs the usual GPUI build dependencies (Wayland,
xkbcommon, X11/xcb, Vulkan, fontconfig, ALSA headers; see
`.github/workflows/build.yml` for a Debian/Ubuntu list). GPUI 0.3 needs Rust
1.100 or newer. Keep `leap-viewer` next to `leap` or on `PATH`.
`leap bootstrap path/to/leapd` copies any leapd to the phone without the sudo
step.

## Pairing

Denial's SSH accepts keys only, and a fresh phone has none, so `leap pair`
gets this computer's key onto it (making one with `ssh-keygen` if you have
none). It offers both ways at once and takes whichever happens first:

- On the phone's own terminal, type the line leap prints, like
  `curl -s 10.77.71.1:7171 | sh`. leap serves a five-line script (to the
  phone's address only) that adds the key, then reports the phone's account
  name back, so you don't have to type it anywhere.
- Restart the phone holding a volume key until Denial's install screen
  shows. If `fastboot` (Android platform-tools) is installed, leap sees the
  phone there, runs `fastboot flash ssh-key` and `fastboot reboot`, and waits
  for it to come back.

Then it remembers the phone in `~/.config/leap/phone` (`%APPDATA%\leap` on
Windows): the account name, and the Wi-Fi address if you paired over Wi-Fi.
From then on leap uses the cable when it's in and that address when it isn't.
`-H` and `LEAP_HOST` still override everything.

Can't reach the phone? `leap pair` says how. Without USB (Windows, or no
cable), the easy way in is the phone's hotspot: on a computer that reaches the
phone, `leap hotspot on` makes one (sharing the phone's mobile data) and
prints its name and password. Without such a computer, type the
`nmcli device wifi hotspot …` line leap prints into a terminal on the phone.
Join that network and run `leap pair`: the phone is this computer's gateway
there (10.42.0.1), and leap finds it. Phonewave moves the phone's SSH to its
Wi-Fi address by itself. `leap hotspot off` puts the phone back on its usual
Wi-Fi. On a shared Wi-Fi network, `leap pair -H YOU@ADDRESS` works too (the
phone answers no mDNS, so leap can't find it there by name).

On ChromeOS, leap opens its port in ChromeOS's firewall while it waits (root
shell). From Crostini the phone can't reach the container, so add a port
forward for TCP 7171 in ChromeOS's Linux settings, or use fastboot
(`sudo apt install fastboot`, and connect the phone to Linux when it shows up
on the install screen).

## Tethering

The USB cable can carry internet either way. The phone remembers the choice
across plug-ins and reboots, until you change it.

```
leap tether on        the phone shares its Wi-Fi or mobile data with the computer
leap tether reverse   the computer shares its connection with the phone
leap tether off       neither (the default)
leap tether           show what's shared
```

`on` makes the phone a router on the cable: it masquerades the computer's
traffic and hands out itself as gateway and DNS over DHCP. Your computer picks
that up like any wired network (NetworkManager, ChromeOS and Windows all do).
It's a drop-in next to phonewave's own `10-phone-usb.network`, so `off` puts
phonewave's setup back exactly. The link drops for a couple of seconds when
this changes, so the computer asks for a new lease.

`reverse` gives the phone a default route via the computer that wins over its
Wi-Fi and mobile data, and sets the computer up to forward and masquerade the
phone's traffic (an nftables table, or iptables). On a systemd computer a
`leap-tether.service` keeps that across reboots; `leap tether off` removes
it. If the computer's firewall drops forwarded traffic (Docker, ufw), leap
opens it for the phone's `10.77.71.0/30` with iptables, or warns. Reverse
needs a Linux computer: ChromeOS and Crostini can't share their network.

Both ask for sudo on the phone; `reverse` asks on the computer too.

Things to know:

- With `on` and no internet on the phone, the computer's wired route goes
  nowhere. Most computers prefer a wired network that works, so turn tether
  off rather than leave it on without signal.
- With `reverse`, unplugging falls back to Wi-Fi and mobile data by itself
  (leap tells the kernel to skip the cable's route while the link is down;
  phonewave otherwise keeps it). But plugged into a computer that isn't
  sharing, the phone's traffic goes into the cable and nowhere else: run
  `leap tether off`, or `leap tether reverse` from that computer.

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
- Tethering against real systemd-networkd (the drop-in files, `leap setup`
  and the computer's nftables half were checked on the stand-in)
- `install.sh` on a real Chromebook, `install.ps1` on real Windows
- `leap pair` against a real phone (both ways in were checked on the
  stand-in, with a fake `fastboot`) and `leap hotspot` against real
  NetworkManager (checked against a fake `nmcli`)
- macOS: the CLI is cross-built and its code signature verified here, but
  nothing has run on a Mac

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

`RUST_LOG=info leap-viewer …` (or before `leap mirror`) shows which GPU the
viewer picks and why it skips the others, the first thing to check when it
says it can't open a window. When it can't, on Wayland it switches by itself
to drawing on the CPU; `LEAP_VIEWER_SHM=1` goes straight there.

On the computer, `LEAP_LOCAL="leapd serve"` talks to a local leapd instead of
ssh, which is how the tests above run without a phone.

## License

MIT. The GPU capture and V4L2 encoder code is adapted from phonewave's
screen-record (MIT). See `LICENSE`.

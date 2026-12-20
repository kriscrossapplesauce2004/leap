#!/bin/sh
# leap installer.
#
#   curl -fsSL https://raw.githubusercontent.com/kriscrossapplesauce2004/leap/main/install.sh | sh
#
# Works on a Linux desktop, in ChromeOS's Linux container (Crostini), in a
# ChromeOS root shell (developer mode) and on macOS (the CLI; build the
# viewer on the Mac). Windows: install.ps1. Options, as environment variables:
#
#   PREFIX=DIR          install under DIR/bin (default: ~/.local, or /usr/local
#                       for root and for the ChromeOS root shell)
#   LEAP_TARBALL=FILE   install from this tarball instead of downloading
#   LEAP_VERSION=vX.Y.Z install this release instead of the latest
#   LEAP_NO_DEPS=1      don't apt-get the viewer's libraries in Crostini
#
# From a git clone, `./install.sh` does the same; `PREFIX=$PWD ./install.sh`
# puts the binaries in the clone's bin/ (add that to PATH).

set -eu

REPO=kriscrossapplesauce2004/leap

say() { printf 'leap: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }

case $(uname -s) in
Linux) os=linux ;;
Darwin) os=macos ;;
*) die "no leap build for $(uname -s); on Windows run install.ps1 (see the README)" ;;
esac

case $(uname -m) in
x86_64 | amd64) arch=x86_64 ;;
aarch64 | arm64 | armv8*) arch=aarch64 ;;
*) die "no leap build for $(uname -m) yet (x86_64 and aarch64 only)" ;;
esac

# Where are we? (LEAP_WHERE=linux|crostini|chromeos overrides, for testing.)
if [ -n "${LEAP_WHERE:-}" ]; then
    where=$LEAP_WHERE
elif [ "$os" = macos ]; then
    where=macos
elif [ -e /dev/.cros_milestone ] || [ -d /opt/google/cros-containers ]; then
    where=crostini
elif grep -qs CHROMEOS_RELEASE /etc/lsb-release; then
    where=chromeos
else
    where=linux
fi

uid=$(id -u)
if [ -z "${PREFIX:-}" ]; then
    if [ "$where" = chromeos ] || [ "$uid" = 0 ]; then
        PREFIX=/usr/local
    else
        PREFIX=$HOME/.local
    fi
fi

if [ "$where" = chromeos ]; then
    [ "$uid" = 0 ] || die "in ChromeOS's shell, run this as root (sudo su), in developer mode"
    case $PREFIX in
    /usr/local | /usr/local/*) ;;
    *) say "warning: most of ChromeOS is read-only or noexec; /usr/local is the place that works" ;;
    esac
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/leap-install.XXXXXX")
trap 'rm -rf "$tmp"' EXIT INT TERM

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fL --retry 3 --progress-bar -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --show-progress -O "$2" "$1"
    else
        die "need curl or wget to download leap"
    fi
}

asset=leap-$arch-$os.tar.gz
if [ -n "${LEAP_TARBALL:-}" ]; then
    tarball=$LEAP_TARBALL
    [ -f "$tarball" ] || die "no such file: $tarball"
else
    if [ -n "${LEAP_VERSION:-}" ]; then
        url=https://github.com/$REPO/releases/download/$LEAP_VERSION/$asset
    else
        url=https://github.com/$REPO/releases/latest/download/$asset
    fi
    say "downloading $url"
    tarball=$tmp/$asset
    fetch "$url" "$tarball" || die "download failed"
fi

mkdir "$tmp/x"
tar -xzf "$tarball" -C "$tmp/x" || die "that tarball is broken"
src=$tmp/x
[ -d "$src/leap" ] && src=$src/leap # tolerate a top-level directory
[ -f "$src/leap" ] || die "the tarball has no leap binary"

bin=$PREFIX/bin
share=$PREFIX/share/leap
mkdir -p "$bin" "$share" || die "can't create $bin (try PREFIX=somewhere/writable)"

put() { # put FILE DEST: atomic, so a running copy isn't clobbered mid-run
    cp "$1" "$2.new" && chmod 755 "$2.new" && mv -f "$2.new" "$2"
}

put "$src/leapd-aarch64" "$share/leapd-aarch64"

if [ "$where" = chromeos ]; then
    # ChromeOS's own shell: /root and ~/.ssh are read-only, so leap gets a
    # wrapper that keeps its SSH key and known_hosts under PREFIX/etc/leap.
    # No viewer here: ChromeOS shows no X11 or Wayland apps from this shell
    # (run the installer in Crostini for `leap mirror`).
    etc=$PREFIX/etc/leap
    mkdir -p "$etc" "$PREFIX/lib/leap"
    put "$src/leap" "$PREFIX/lib/leap/leap"
    # leap setup looks for leapd-aarch64 next to the binary it runs as.
    ln -sf "$share/leapd-aarch64" "$PREFIX/lib/leap/leapd-aarch64"
    cat >"$bin/leap.new" <<EOF
#!/bin/sh
# leap, with its SSH files and settings where ChromeOS lets us write.
export LEAP_CONFIG_DIR="$etc"
exec "$PREFIX/lib/leap/leap" \\
    -o IdentityFile="$etc/id_ed25519" \\
    -o UserKnownHostsFile="$etc/known_hosts" \\
    -o StrictHostKeyChecking=accept-new \\
    "\$@"
EOF
    chmod 755 "$bin/leap.new" && mv -f "$bin/leap.new" "$bin/leap"
    command -v ssh >/dev/null 2>&1 || say "warning: no ssh here; leap needs it"
    if [ ! -f "$etc/id_ed25519" ]; then
        if command -v ssh-keygen >/dev/null 2>&1; then
            ssh-keygen -q -t ed25519 -N '' -C leap-chromeos -f "$etc/id_ed25519"
        else
            say "warning: no ssh-keygen; put a private key at $etc/id_ed25519"
        fi
    fi
else
    put "$src/leap" "$bin/leap"
    if [ -f "$src/leap-viewer" ]; then
        put "$src/leap-viewer" "$bin/leap-viewer"
    fi
    if [ "$where" = crostini ] && [ -z "${LEAP_NO_DEPS:-}" ] && command -v apt-get >/dev/null 2>&1; then
        say "installing the viewer's libraries (apt)"
        sudo=
        [ "$uid" = 0 ] || sudo=sudo
        $sudo apt-get update -qq || true
        $sudo apt-get install -y -qq --no-install-recommends \
            openssh-client curl libxkbcommon0 libxkbcommon-x11-0 libxcb1 libasound2 \
            libwayland-client0 libwayland-egl1 libwayland-cursor0 \
            libvulkan1 mesa-vulkan-drivers libegl1 libgl1-mesa-dri ||
            say "warning: apt-get failed; leap works, leap mirror may not until those libraries are in"
    fi
fi

say "installed leap $("$bin/leap" --version 2>/dev/null | cut -d' ' -f2) in $bin"

case :$PATH: in
*:"$bin":*) ;;
*) say "add $bin to your PATH:  export PATH=\"$bin:\$PATH\"" ;;
esac

# What next.
{
    echo
    case $where in
    *)
        echo "  With the phone on USB (or this computer on the phone's hotspot):"
        ;;
    esac
    echo
    echo "    leap setup        pair (gets your SSH key onto the phone, walking you"
    echo "                      through it), then put leapd there (sudo asks once)"
    echo "    leap tether on    share the phone's internet with this computer"
    [ "$where" = linux ] && echo "    leap tether reverse   share this computer's internet with the phone"
    case $where in
    chromeos | macos) ;;
    *) echo "    leap mirror       see and drive the phone's screen" ;;
    esac
    echo "    leap hotspot on   the phone makes a Wi-Fi hotspot (shows how to join)"
    echo "    leap shell        a shell on the phone"
    if [ "$where" = crostini ]; then
        echo
        echo "  Crostini: don't hand the phone to Linux when ChromeOS offers; leave the"
        echo "  cable with ChromeOS. Linux reaches 10.77.71.2 through ChromeOS once the"
        echo "  phone is ChromeOS's active connection (after 'leap tether on'). Until"
        echo "  then use the phone's Wi-Fi address:  leap -H ADDRESS tether on"
    fi
    echo
} >&2

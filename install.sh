#!/bin/sh
# leap installer.
#
#   curl -fsSL https://raw.githubusercontent.com/kriscrossapplesauce2004/leap/main/install.sh | sh
#
# Works on a Linux desktop, in ChromeOS's Linux container (Crostini), in a
# ChromeOS root shell (developer mode) and on macOS (the CLI; build the
# viewer on the Mac). Windows: install.ps1. Options, as environment variables:
#
#   PREFIX=DIR          install under DIR (default: ~/.local, or /usr/local
#                       for root and for the ChromeOS root shell)
#   LEAP_TARBALL=FILE   install from a dist tarball instead of downloading
#   LEAP_NO_DEPS=1      don't apt-get the viewer's libraries in Crostini
#
# The binaries live on the repository's `binaries` branch. With git, this
# shallow-clones this platform's files into PREFIX/share/leap and links
# PREFIX/bin/leap to them; run the script again to update (it fetches and
# resets the clone). Without git, and in ChromeOS's own shell, it downloads
# the same files. Nothing else is touched. LEAP_SOURCE=git|download forces one.

set -eu

REPO=kriscrossapplesauce2004/leap
# Overridable for testing: where the binaries branch is.
REPO_URL=${LEAP_REPO_URL:-https://github.com/$REPO}
RAW_URL=${LEAP_RAW_URL:-https://raw.githubusercontent.com/$REPO}
BRANCH=${LEAP_BRANCH:-binaries}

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
        wget -q --show-progress -O "$2" "$1" 2>/dev/null || wget -O "$2" "$1"
    else
        die "need git, curl or wget to get leap"
    fi
}

plat=$os-$arch
bin=$PREFIX/bin
store=$PREFIX/share/leap
mkdir -p "$bin" "$(dirname "$store")" || die "can't create $bin (try PREFIX=somewhere/writable)"

# ChromeOS's own shell needs two small files: download them. Elsewhere git
# when it's there (an update is then a small fetch), else download.
source=${LEAP_SOURCE:-}
if [ -z "$source" ]; then
    if [ "$where" != chromeos ] && command -v git >/dev/null 2>&1; then
        source=git
    else
        source=download
    fi
fi

if [ -n "${LEAP_TARBALL:-}" ]; then
    [ -f "$LEAP_TARBALL" ] || die "no such file: $LEAP_TARBALL"
    mkdir "$tmp/x"
    tar -xzf "$LEAP_TARBALL" -C "$tmp/x" || die "that tarball is broken"
    [ -f "$tmp/x/leap" ] || die "the tarball has no leap binary"
    rm -rf "$store"
    mkdir -p "$store/$plat"
    for file in leap leap-viewer; do
        [ -f "$tmp/x/$file" ] && cp "$tmp/x/$file" "$store/$plat/$file"
    done
    cp "$tmp/x/leapd-aarch64" "$store/leapd-aarch64"
elif [ "$source" = git ]; then
    sparse() { # check out only this platform's files
        git -C "$store" sparse-checkout set --no-cone \
            "/$plat/" /leapd-aarch64 /LICENSE /README.md /SOURCE
    }
    if [ -d "$store/.git" ]; then
        say "updating $store"
        git -C "$store" fetch --depth 1 --progress origin "$BRANCH" || die "git fetch failed"
        git -C "$store" reset -q --hard FETCH_HEAD
        git -C "$store" clean -qfdx
    else
        rm -rf "$store"
        say "getting leap for $plat with git into $store (this platform's files only)"
        if git clone --depth 1 --single-branch -b "$BRANCH" --filter=blob:none \
            --no-checkout --progress "$REPO_URL" "$store" &&
            sparse && git -C "$store" checkout -q "$BRANCH"; then
            :
        else
            say "this git can't fetch just part of it; cloning everything (about 26 MB)"
            rm -rf "$store"
            git clone --depth 1 --single-branch -b "$BRANCH" --progress "$REPO_URL" "$store" ||
                die "git clone failed"
        fi
    fi
else
    say "downloading leap for $plat into $store"
    mkdir -p "$tmp/store/$plat"
    say "  leap"
    fetch "$RAW_URL/$BRANCH/$plat/leap" "$tmp/store/$plat/leap" || die "download failed"
    say "  leapd (for the phone)"
    fetch "$RAW_URL/$BRANCH/leapd-aarch64" "$tmp/store/leapd-aarch64" || die "download failed"
    if [ "$where" = chromeos ]; then
        # Chrome's Wayland, no X11 libraries: the build without X11.
        say "  leap-viewer (Wayland only, for ChromeOS)"
        fetch "$RAW_URL/$BRANCH/$plat/leap-viewer-wayland" "$tmp/store/$plat/leap-viewer-wayland" ||
            say "warning: couldn't get leap-viewer; leap mirror won't work"
    elif [ "$os" = linux ]; then
        say "  leap-viewer"
        fetch "$RAW_URL/$BRANCH/$plat/leap-viewer" "$tmp/store/$plat/leap-viewer" ||
            say "warning: couldn't get leap-viewer; leap mirror won't work"
    fi
    rm -rf "$store"
    mv "$tmp/store" "$store"
fi
[ -f "$store/$plat/leap" ] || die "no leap for $plat in $store"
chmod 755 "$store/$plat"/* "$store/leapd-aarch64"

if [ "$where" = chromeos ]; then
    # ChromeOS's own shell: /root and ~/.ssh are read-only, so leap gets a
    # wrapper that keeps its SSH key and known_hosts under PREFIX/etc/leap.
    # The viewer talks to Chrome's own Wayland server, whose socket this
    # shell doesn't know about by itself.
    etc=$PREFIX/etc/leap
    mkdir -p "$etc"
    cat >"$bin/leap.new" <<EOF
#!/bin/sh
# leap, with its SSH files and settings where ChromeOS lets us write.
export LEAP_CONFIG_DIR="$etc"
if [ -x "$store/$plat/leap-viewer-wayland" ]; then
    export LEAP_VIEWER="$store/$plat/leap-viewer-wayland"
fi
# ChromeOS's GPU drivers can't present to Wayland: draw on the CPU.
export LEAP_VIEWER_SHM="\${LEAP_VIEWER_SHM:-1}"
if [ -z "\${WAYLAND_DISPLAY:-}" ] && [ -S /run/chrome/wayland-0 ]; then
    export WAYLAND_DISPLAY=/run/chrome/wayland-0
    export XDG_RUNTIME_DIR="\${XDG_RUNTIME_DIR:-/run/chrome}"
fi
exec "$store/$plat/leap" \\
    -o IdentityFile="$etc/id_ed25519" \\
    -o UserKnownHostsFile="$etc/known_hosts" \\
    -o StrictHostKeyChecking=accept-new \\
    "\$@"
EOF
    chmod 755 "$bin/leap.new" && mv -f "$bin/leap.new" "$bin/leap"
    command -v ssh >/dev/null 2>&1 || say "warning: no ssh here; leap needs it"
    if [ ! -f "$etc/id_ed25519" ]; then
        # A leftover public half alone would be offered and then fail.
        rm -f "$etc/id_ed25519.pub"
        if command -v ssh-keygen >/dev/null 2>&1; then
            ssh-keygen -q -t ed25519 -N '' -C leap-chromeos -f "$etc/id_ed25519"
        else
            say "warning: no ssh-keygen; put a private key at $etc/id_ed25519"
        fi
    fi
else
    # Links into the clone: leap finds leap-viewer and leapd-aarch64 next to
    # where it really lives, and an update is just a fetch.
    for file in leap leap-viewer; do
        if [ -f "$store/$plat/$file" ]; then
            ln -sfn "$store/$plat/$file" "$bin/$file"
        fi
    done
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

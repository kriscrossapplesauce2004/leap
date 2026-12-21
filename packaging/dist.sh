#!/bin/sh
# Builds everything leap ships into target/dist, from an x86_64 Debian/Ubuntu
# box: target/dist/tree is the layout of the `binaries` branch that install.sh
# clones (packaging/publish-binaries.sh pushes it), and the archives are the
# same files for a GitHub release or for passing around:
#
#   leap-x86_64-linux.tar.gz    leap (static), leap-viewer (glibc 2.31+), leapd-aarch64
#   leap-aarch64-linux.tar.gz   the same for ARM computers
#   leap-x86_64-windows.zip     leap.exe and leapd-aarch64 (no viewer: GPUI's
#   leap-aarch64-windows.zip    Direct3D shaders need fxc.exe, i.e. Windows)
#   leap-{aarch64,x86_64}-macos.tar.gz   leap and leapd-aarch64 (the viewer needs
#                               Apple's tools: CI builds it on a Mac)
#
# Needs: rustup targets x86_64/aarch64-unknown-linux-musl and
# aarch64-unknown-linux-gnu, x86_64-pc-windows-gnu (plus mingw-w64) and
# aarch64-pc-windows-gnullvm, aarch64/x86_64-apple-darwin, cargo-zigbuild (pip install ziglang), an
# aarch64-linux-gnu-gcc cross toolchain, and the viewer's -dev libraries for
# amd64 and arm64 (multiarch; see .github/workflows/build.yml for the list).

set -eu
cd "$(dirname "$0")/.."

GLIBC=2.31
dist=target/dist
mkdir -p "$dist"

# leap is pure Rust: static musl runs anywhere, ChromeOS's shell included.
for arch in x86_64 aarch64; do
    cargo zigbuild --release -p leap --target "$arch-unknown-linux-musl"
done

cargo build --release -p leap --target x86_64-pc-windows-gnu
cargo zigbuild --release -p leap --target aarch64-pc-windows-gnullvm

# macOS: lld signs arm64 binaries ad hoc (which Apple silicon requires);
# rustc's strip would run after that and break the signature, so don't.
for arch in aarch64 x86_64; do
    CARGO_PROFILE_RELEASE_STRIP=false cargo zigbuild --release -p leap --target "$arch-apple-darwin"
done

# The viewer links the system's xcb, xkbcommon and ALSA. Linking against
# zig's glibc $GLIBC stubs keeps it runnable on older distros (Debian
# bookworm, Crostini's); the build box's own libraries need newer glibc
# symbols themselves, which is no concern of ours, hence
# --allow-shlib-undefined. CXXSTDLIB=c++ links zig's libc++ statically
# (OpenH264 is C++), so no newer libstdc++ is needed either.
export CXXSTDLIB=c++
# First without X11, for ChromeOS's own shell (Wayland only, no xcb or
# xkbcommon-x11 there). Cargo keeps both feature sets' builds side by side.
mkdir -p target/wayland
for arch in x86_64 aarch64; do
    if [ "$arch" = aarch64 ]; then
        export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig \
            PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
        flags="-C link-arg=-Wl,--allow-shlib-undefined -L /usr/lib/aarch64-linux-gnu"
    else
        flags="-C link-arg=-Wl,--allow-shlib-undefined"
    fi
    RUSTFLAGS="$flags" cargo zigbuild --release -p leap-viewer --no-default-features \
        --target "$arch-unknown-linux-gnu.$GLIBC"
    cp "target/$arch-unknown-linux-gnu/release/leap-viewer" "target/wayland/leap-viewer-$arch"
    unset PKG_CONFIG_ALLOW_CROSS PKG_CONFIG_PATH PKG_CONFIG_LIBDIR
done
RUSTFLAGS="-C link-arg=-Wl,--allow-shlib-undefined" \
    cargo zigbuild --release -p leap-viewer --target "x86_64-unknown-linux-gnu.$GLIBC"
PKG_CONFIG_ALLOW_CROSS=1 \
PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig \
PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig \
RUSTFLAGS="-C link-arg=-Wl,--allow-shlib-undefined -L /usr/lib/aarch64-linux-gnu" \
    cargo zigbuild --release -p leap-viewer --target "aarch64-unknown-linux-gnu.$GLIBC"
unset CXXSTDLIB

# leapd runs on the phone (Arch Linux ARM, current glibc and mesa).
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
PKG_CONFIG_ALLOW_CROSS=1 \
PKG_CONFIG_PATH=/usr/lib/aarch64-linux-gnu/pkgconfig \
    cargo build --release -p leapd --target aarch64-unknown-linux-gnu

for arch in x86_64 aarch64; do
    stage=$(mktemp -d)
    cp "target/$arch-unknown-linux-musl/release/leap" "$stage/leap"
    cp "target/$arch-unknown-linux-gnu/release/leap-viewer" "$stage/leap-viewer"
    cp target/aarch64-unknown-linux-gnu/release/leapd "$stage/leapd-aarch64"
    cp LICENSE "$stage/"
    tar -czf "$dist/leap-$arch-linux.tar.gz" -C "$stage" leap leap-viewer leapd-aarch64 LICENSE
    rm -rf "$stage"
done
for arch in aarch64 x86_64; do
    stage=$(mktemp -d)
    cp "target/$arch-apple-darwin/release/leap" "$stage/leap"
    cp target/aarch64-unknown-linux-gnu/release/leapd "$stage/leapd-aarch64"
    cp LICENSE "$stage/"
    tar -czf "$dist/leap-$arch-macos.tar.gz" -C "$stage" leap leapd-aarch64 LICENSE
    rm -rf "$stage"
done
for target in x86_64-pc-windows-gnu aarch64-pc-windows-gnullvm; do
    stage=$(mktemp -d)
    cp "target/$target/release/leap.exe" "$stage/"
    cp target/aarch64-unknown-linux-gnu/release/leapd "$stage/leapd-aarch64"
    cp LICENSE "$stage/LICENSE.txt"
    zip="$PWD/$dist/leap-${target%%-*}-windows.zip"
    rm -f "$zip"
    (cd "$stage" && zip -q "$zip" leap.exe leapd-aarch64 LICENSE.txt)
    rm -rf "$stage"
done
# The binaries branch: one directory per platform, leapd shared.
tree=$dist/tree
rm -rf "$tree"
mkdir -p "$tree"
cp target/aarch64-unknown-linux-gnu/release/leapd "$tree/leapd-aarch64"
for arch in x86_64 aarch64; do
    mkdir -p "$tree/linux-$arch" "$tree/macos-$arch" "$tree/windows-$arch"
    cp "target/$arch-unknown-linux-musl/release/leap" "$tree/linux-$arch/leap"
    cp "target/$arch-unknown-linux-gnu/release/leap-viewer" "$tree/linux-$arch/leap-viewer"
    cp "target/wayland/leap-viewer-$arch" "$tree/linux-$arch/leap-viewer-wayland"
    cp "target/$arch-apple-darwin/release/leap" "$tree/macos-$arch/leap"
done
cp target/x86_64-pc-windows-gnu/release/leap.exe "$tree/windows-x86_64/leap.exe"
cp target/aarch64-pc-windows-gnullvm/release/leap.exe "$tree/windows-aarch64/leap.exe"
cp LICENSE "$tree/"
(cd "$dist" && sha256sum leap-*-linux.tar.gz leap-*-macos.tar.gz leap-*-windows.zip >SHA256SUMS)
ls -l "$dist"

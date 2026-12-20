#!/bin/sh
# Pushes target/dist/tree (from packaging/dist.sh) as the `binaries` branch:
# a single commit, replaced each time, so the branch never piles up history
# and install.sh's shallow clone stays small.
set -eu
cd "$(dirname "$0")/.."

tree=target/dist/tree
[ -f "$tree/leapd-aarch64" ] || { echo "run packaging/dist.sh first" >&2; exit 1; }
source=$(git rev-parse --short HEAD)
url=${LEAP_PUBLISH_URL:-$(git remote get-url origin)}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -R "$tree/." "$work/"
cat >"$work/README.md" <<README
# leap binaries

Built by \`packaging/dist.sh\` from main at $source; this branch is replaced on
every build. Install with \`install.sh\` from main, or clone this branch and put
your platform's directory on PATH:

    git clone --depth 1 -b binaries $url ~/leap
    export PATH="\$HOME/leap/linux-\$(uname -m):\$PATH"

| directory | what |
| --- | --- |
| linux-x86_64, linux-aarch64 | leap (static), leap-viewer (glibc 2.31+) |
| macos-aarch64, macos-x86_64 | leap |
| windows-x86_64, windows-aarch64 | leap.exe |
| leapd-aarch64 | the phone's daemon; \`leap setup\` copies it over |
README
echo "$source" >"$work/SOURCE"
(
    cd "$work"
    git init -q -b binaries
    git add -A
    chmod +x leapd-aarch64 linux-*/* macos-*/*
    git update-index --chmod=+x leapd-aarch64 linux-*/leap* macos-*/leap
    git -c user.name="$(git -C "$OLDPWD" config user.name)" \
        -c user.email="$(git -C "$OLDPWD" config user.email)" \
        commit -q -m "leap binaries from $source" ${LEAP_COMMIT_TRAILER:+-m "$LEAP_COMMIT_TRAILER"}
    git push -f "$url" binaries:binaries
)

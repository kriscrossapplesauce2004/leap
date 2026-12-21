# leap binaries

Built by `packaging/dist.sh` from main at b4f689d; this branch is replaced on
every build. Install with `install.sh` from main, or clone this branch and put
your platform's directory on PATH:

    git clone --depth 1 -b binaries https://github.com/kriscrossapplesauce2004/leap ~/leap
    export PATH="$HOME/leap/linux-$(uname -m):$PATH"

| directory | what |
| --- | --- |
| linux-x86_64, linux-aarch64 | leap (static), leap-viewer (glibc 2.31+) |
| macos-aarch64, macos-x86_64 | leap |
| windows-x86_64, windows-aarch64 | leap.exe |
| leapd-aarch64 | the phone's daemon; `leap setup` copies it over |

# playawake

While the process is running and audio is playing anywhere, the screen stays awake
(plus 60 seconds after silence; pass a different value, in seconds, as the first argument).

A tray icon shows the state (keeping awake / idle / paused) with a menu: "Pause"
(temporarily lift the inhibit) and "Quit".

## Install

Each release ships prebuilt zips on the Releases page:

- `playawake-linux-amd64.zip` — contains `playawake`
- `playawake-windows-amd64.zip` — contains `playawake.exe` (statically linked, no runtime to install)

Unzip and run the binary; see autostart below.

## Build from source

### Linux (PipeWire)
Build dependencies (Debian/Ubuntu): `libpipewire-0.3-dev clang pkg-config`
(Arch: `pipewire clang pkgconf`; Fedora: `pipewire-devel clang pkgconf-pkg-config`).

    cargo build --release             # or: ./build.sh
    ./target/release/playawake        # or: playawake 120

Autostart: System Settings → Autostart → Add Application.

### Windows
    cargo build --release             # or: build.cmd
    target\release\playawake.exe

The release build runs without a console window. Autostart: a shortcut in `shell:startup`;
stop it with "Quit" in the tray menu. The inhibit is released automatically when the process exits.

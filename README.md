# wlptrctl

Small Wayland virtual-pointer control daemon and client. Emits scroll, pointer,
and button events through `zwlr_virtual_pointer_v1`.
## Build

```sh
cargo build --release
```

## Install

```sh
cargo install --path .
```

## Daemon

Run once inside the Wayland session:

```sh
wlptrctl daemon
```

It listens on `$XDG_RUNTIME_DIR/wlptrctl.sock`.

## Usage

```sh
wlptrctl scroll <vertical-steps> <horizontal-steps> [start|stop] [--rate <steps/s>] [--delay <ms>]
wlptrctl move <dx> <dy>
wlptrctl button <left|right|middle|NUM> <press|release|click>
```

Examples:

```sh
wlptrctl scroll 1 0
wlptrctl scroll -1 0
wlptrctl scroll 0 1
wlptrctl move 50 0
wlptrctl button left press
wlptrctl button left release
wlptrctl button left click
wlptrctl button middle click
wlptrctl button right click
```

## Held scrolling

Hyprland cancels key repeat whenever a scroll event arrives, so a repeating
bind to `wlptrctl scroll` scrolls once and stops. Instead, let the daemon do the
repeating: bind `start` to the key press and `stop` to the key release.

- `start` scrolls one step straight away, then repeats after the delay until
  a matching `stop`. Only one held scroll runs at a time; a new `start` replaces
  the current one, and any other command cancels it.
- `stop` only ends a held scroll in the same direction; `scroll 0 0 stop` ends
  any.
- `--rate` (1-1000 steps/s) and `--delay` (0-5000 ms) are only valid with
  `start`. They default to the keyboard's repeat settings, read when the daemon
  starts (falling back to 25 steps/s after 600 ms).
- As a safeguard against a lost release, a held scroll stops by itself after
  10 seconds.

Hyprland (Lua config) example:

```lua
hl.bind("SUPER + D", hl.dsp.exec_cmd("wlptrctl scroll 1 0 start"))
hl.bind("SUPER + D", hl.dsp.exec_cmd("wlptrctl scroll 1 0 stop"), { release = true, transparent = true })
```

The release bind must be `transparent`. After every key release Hyprland
shadows non-transparent release binds whose key is still held, so if you let go
of SUPER before D, a plain release bind is skipped, no stop is sent, and the
scroll runs until the 10-second safeguard. Release binds match the modifiers
held at press time, so `ignore_mods` isn't needed for that case.

Restart the daemon after upgrading: the client and daemon must be the same
version.

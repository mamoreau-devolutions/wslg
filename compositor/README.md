# wslg-compositor

A Rust replacement for WSLg's Weston and FreeRDP: a headless [Smithay] Wayland compositor that shows
each Linux window as a RemoteApp window of the Windows RDP client, served with [IronRDP].

WSLGd runs it instead of Weston when `WSLG_USE_RUST_COMPOSITOR=1` is set in the `[system-distro-env]`
section of `%USERPROFILE%\.wslgconfig`. It takes the same Wayland socket, vsock listener
(`USE_VSOCK`), ready notification (`WSLGD_NOTIFY_SOCKET`) and environment as Weston.

## What it does

- **Windows**: xdg toplevels become RemoteApp windows (Enhanced RemoteApp). Pop-ups (menus, combo
  boxes, tooltips) are owned windows without a frame or taskbar button, placed by their positioner
  inside the client's work area; a click outside a grabbing pop-up, or switching to another app,
  dismisses it.
- **Window management**: close, minimize, maximize, fullscreen and restore from the client and from
  the app; `xdg_toplevel.move` and `resize` start a local move or resize on the client (MS-RDPERP
  1.3.2.5); Alt+F4 closes the focused window. Titles name the distro, as "gedit (Ubuntu)", unless
  `WESTON_RDP_APPEND_DISTRONAME_TITLE` is false, and windows show their app's icon from its desktop
  entry, found by Wayland app ID or X11 class (WSLg's default icon when none can be read). The
  client stacks windows as the compositor does (z-order sync), and its taskbar groups, pins and
  relaunches them by app (Get Application ID, and the app list's window association).
- **Shadows**: when the client resizes windows from their edges (it reports resize margin support),
  windows leave out the shadows their apps draw around them and give their size as resize margins,
  as Weston does by default; otherwise the shadows are sent, with their transparency.
- **Subsurfaces** show with their window, which grows to hold those outside it (libdecor title
  bars); the pointer goes to the surface under it whose input region takes the point.
- **X11 windows** that leave their decorations to the window manager get a title bar the
  compositor draws, with minimize, maximize and close buttons, and resize from their outer four
  pixels, where the pointer shows the cursor theme's resize arrows (Adwaita, as with Weston, or
  `XCURSOR_THEME`); dialogs open over their owner, and windows that ask for a position get it.
- **Drag and drop** between Linux apps and within one; the drag icon shows with the pointer.
- **Desktop and keyboard**: the output takes the client's desktop size, the keymap follows the
  client's keyboard layout (at connection and as the user switches), and Caps Lock and Num Lock
  follow the client's. Characters the client types as Unicode, such as what an input method
  commits, reach Wayland and X11 apps: through their key on the layout, or a spare key bound to
  them in the keymap. Weston ignores Unicode input. Wayland apps that report their text cursor
  (`zwp_text_input_v3`) have the client's input method open its composition and candidate
  windows there, through the MS-RDPETXT text input channels.
- **High DPI**: as with Weston, the output scale is the client's desktop scale factor rounded down
  (2 at 200%). Apps draw at the scale (GTK sharp at 2x; X11 apps doubled), and input, positions,
  cursors and title bars follow it. With `WESTON_RDP_FRACTIONAL_HI_DPI_SCALING`, the exact factor
  applies (1.5 at 150%): apps draw at the whole part and their content is resized smoothly.
- **Desktop mode**: a client that connects without RemoteApp (no `INFO_RAIL`, as with WSLg's
  `wslg_desktop.rdp`, which WSLGd uses when `WSL2_WESTON_SHELL_DESKTOP=1`) gets one desktop
  instead of RemoteApp windows: the compositor stacks the windows over a plain background, sends
  the changed areas through the graphics pipeline, and moves and resizes windows itself. The
  topmost window is the active one; minimizing is turned off, as there is no taskbar to restore
  from. The client's alternate shell, if it names one, is run at connection. The desktop follows
  the size of the client's window (Display Control, MS-RDPEDISP, through a
  Deactivation-Reactivation Sequence), and maximized windows follow it.
- **Layer shell** (wlr-layer-shell): panels, docks, launchers, wallpapers and notifications are
  frameless windows placed by their anchors and margins, and stay in their layer: background and
  bottom below windows, top above them (under fullscreen windows), overlay above all. On a
  desktop, panels' exclusive zones are left out of the work area, so windows open and maximize
  beside them. Clicking a layer surface gives it the keyboard only if it asks for it, and one that
  asks for all of it above windows gets it when it shows. With RemoteApp they are placed on the
  client's primary monitor and reserve nothing, as the client has its own taskbar.
- **Launching**: a RAIL Execute request runs its program through the shell, in the system distro,
  as Weston does.
- **X11 apps** (`--xwayland`, which WSLGd passes): Xwayland runs rootless with Smithay's window
  manager on display `:0`, with `-shm` and `-ac` as WSLg's Weston uses it.
- **Graphics**: when `WSL2_SHARED_MEMORY_MOUNT_POINT` is set, window content goes through shared
  memory the host maps (RemoteApp graphics redirection, as with Weston). Otherwise it goes through
  the graphics pipeline (MS-RDPEGFX): whole windows as RLE planar bitmaps with alpha, smaller
  changes as uncompressed damage rectangles.
- **Clipboard**: text both ways, with each side's line endings, and images: `image/png` or
  `image/bmp` on Linux, `CF_DIB` on Windows (MS-RDPECLIP), between Windows, Wayland apps and X11
  apps.
- **App list**: the user distro's desktop entries, read from `/mnt/wslg/distro`, go to the Start
  menu through WSLg's RemoteApplicationList channel, with their icons (WSLg's default icon for apps
  without one). Icons are looked up as the icon theme specification does: the hicolor theme's sizes
  in the XDG, Flatpak and Snap icon folders, then `pixmaps`, then other themes, PNG or SVG; a snap
  whose icon is inside the snap gets the icon named after the snap. Apps installed or removed while connected update the Start menu.
- **Audio**: PulseAudio's `module-rdp-sink` and `module-rdp-source` connect to the sockets named in
  `PULSE_AUDIO_RDP_SINK` and `PULSE_AUDIO_RDP_SOURCE`; output plays on the client (MS-RDPEA) and the
  client's microphone feeds the source (MS-RDPEAI). As with Weston, output goes on the
  AUDIO_PLAYBACK_DVC dynamic channel, or on the RDPSND static channel when the client declines it
  or `WESTON_RDP_DISABLE_AUDIO_PLAYBACK_DYNAMIC_VIRTUAL_CHANNEL` is set.

## Settings

Like Weston, the compositor reads these `WESTON_RDP_*` variables, which `.wslgconfig` sets:
`CLIPBOARD`, `AUDIO_PLAYBACK`, `AUDIO_CAPTURE`, `APPLIST`, `SHARED_MEMORY`, `WINDOW_ZORDER_SYNC`,
`WINDOW_SNAP_ARRANGE` and `APPEND_DISTRONAME_TITLE` (`false` turns each off),
`DISABLE_AUDIO_PLAYBACK_DYNAMIC_VIRTUAL_CHANNEL` (`true` keeps audio on the static channel),
`MONITOR_REFRESH_RATE`, `HI_DPI_SCALING`, `FRACTIONAL_HI_DPI_SCALING`,
`FRACTIONAL_HI_DPI_SCALING_ROUNDUP`, `DEBUG_DESKTOP_SCALING_FACTOR`, `DISPLAY_POWER_BY_SCREENUPDATE`,
`COPY_WARNING_TITLE` (off unless set), `DEBUG_LEVEL` and `DEBUG_CLIPBOARD_LEVEL`, and
`WESTON_RDPRAIL_SHELL_APP_LIST_PATH`. `src/settings.rs` describes each.

As with Weston, the session goes idle after five minutes without input, and tells the client its
display may sleep (RAIL Power Display Request); input wakes it.

## Not yet

- The IME composition window at the caret of X11 apps: they report no caret, so the client
  composes where its input method puts it.
- In desktop mode: more than one monitor (the desktop takes the primary one of a client's
  layout); a taskbar of windows, as panels cannot list or activate windows without the
  foreign-toplevel protocol.
- A layer surface that asks for the keyboard exclusively gets it when it shows, but other windows
  can still take it back.

## Options

| Option | Meaning |
| --- | --- |
| `--socket=NAME` | Wayland socket name (default `wayland-0`). |
| `--vsock-port PORT` | Listen for RDP on this vsock port instead of the socket in `USE_VSOCK`. |
| `--xwayland` | Run Xwayland on display `:0`. |
| `--xwayland-display N` | Run Xwayland on display `:N`. |
| `--list-apps` | Print the apps the app list would send, and exit. |

Logs go to stderr (WSLGd drops stdout); `RUST_LOG` filters them, by default
`info,wslg_compositor=debug` (or the level `WESTON_RDP_DEBUG_LEVEL` sets).

## Building and testing

IronRDP and Smithay are git dependencies pinned to commits. To build against a local IronRDP checkout
while changing both, add a patch section to `.cargo/config.toml` (not committed):

```toml
[patch."https://github.com/Devolutions/IronRDP"]
ironrdp-server = { path = "/path/to/IronRDP/crates/ironrdp-server" }
# ...and the other ironrdp-* crates the manifest names.
```

It can run in a user distro for testing, with an RDP client on the host connecting over vsock:
`wslg-compositor --vsock-port 50300 --socket=wayland-test`, then for example
`ironrdp-agent connect --server <VM ID> --hvsocket-service-id 0000C47C-FACB-11E6-BD58-64006A7986D3`
and `WAYLAND_DISPLAY=wayland-test` for the app. A listener in the system distro must use a port
below 1024 to be reachable from the host.

[Smithay]: https://github.com/Smithay/smithay
[IronRDP]: https://github.com/Devolutions/IronRDP

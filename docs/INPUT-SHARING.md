# Input Sharing

This document is intended for developers working on the `remotesync-input` and `remotesync-desktop` crates.
It describes how one computer's keyboard and mouse control the other computers of an account, the platform backends, and the known limitations.
User-facing behavior is described in [GUIDE.md](GUIDE.md#input-sharing).

## Crates and Boundaries

| Crate                | Path       | Role                                                                                                                                                                    |
| -------------------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `remotesync-input`   | `input/`   | Platform layer: display bounds and the pointer, capturing local input, injecting remote input, the clipboard's text, idle time, keeping displays on, and the lock state |
| `remotesync-desktop` | `desktop/` | Input sharing across a desk (`kvm`), keeping a desk's displays on, idle time for presence, and the Windows console agent (`console`)                                    |

- The desktop app installs `remotesync-desktop` into the engine with `remotesync_desktop::install()`, through the `remotesync_core::desktop::Part` trait.
  The engine reaches input sharing through `remotesync_core::kvm::Sharing`.
- `remotesync-core` does not depend on either crate, so the headless client contains no input code.
- Input sharing is supported only between devices of the same account, and only over direct paths (local, or punched), never through the relay.

### The `Desktop` Trait

Each platform implements `remotesync_input::Desktop`:

| Method                     | Function                                                                                                                                         |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| `bounds`, `displays`       | The box around all displays, and each display, in pointer coordinates                                                                            |
| `pointer`, `warp`          | The pointer position, and moving it without a motion event                                                                                       |
| `inject`                   | Injecting an `Event` as if it came from local devices; motion is confined to the displays                                                        |
| `release_all`              | Releasing every key and button injected (when input leaves, or the peer disappears)                                                              |
| `capture`                  | Taking local input: until the returned capture is dropped, input goes to a sink instead of the desktop, and the pointer is hidden and held still |
| `access`, `request_access` | Reporting, and requesting, the platform permissions input sharing requires                                                                       |
| `set_exits`                | Where the pointer can leave this computer; on Wayland these become barriers                                                                      |
| `alive`                    | Whether the desktop session the process opened still exists                                                                                      |
| `locked`                   | Whether the screen is locked and rejects injected input                                                                                          |

**Keys** travel as physical keys (USB HID usages, `keymap.rs`), not characters, so each computer applies its local keyboard layout.
`keymap.rs` maps each key between HID usages, Linux evdev codes (X11 keycodes are evdev codes plus 8), macOS virtual key codes and PC scan codes.

**Key repeat** (`repeat.rs`): the sharing computer drops its local repeats.
The receiving computer repeats a held key with its local delay and rate where the system does not repeat injected keys (macOS, Windows).

## Platform Backends

| Platform | Injecting                                                                                                                                      | Capturing                                                                                                                                                                                                   | Permissions                                                                                                     |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| X11      | XTest                                                                                                                                          | Grabs the pointer and keyboard on the root window, with an invisible cursor; motion is measured by returning the pointer to the center after each move                                                      | None                                                                                                            |
| Wayland  | Remote desktop portal (with screen casting, to place the pointer on monitors); with one monitor, a virtual keyboard and pointer through uinput | Input capture portal barriers, over libei; on desktops without that portal (COSMIC, wlroots), edge strips                                                                                                   | Remote desktop: once, remembered with a restore token. Input capture: each run. uinput: the package's udev rule |
| macOS    | Quartz events posted at the HID level                                                                                                          | An event tap that swallows local input while the pointer is hidden and held still                                                                                                                           | Accessibility (injecting), Input Monitoring (capturing)                                                         |
| Windows  | `SendInput`, with keys as scan codes                                                                                                           | Low-level keyboard and mouse hooks (`WH_KEYBOARD_LL`, `WH_MOUSE_LL`) that swallow local input; motion is measured against a pointer held at the center of a monitor, under an invisible full-desktop window | None                                                                                                            |

### Wayland

A Wayland program cannot observe or move the pointer, or take the keyboard and mouse, without the desktop's portals and the user's consent (`wayland.rs`).

- **Receiving** uses the remote desktop portal.
  Its consent is remembered with a restore token, so it is requested once.
- **Sharing** uses the input capture portal.
  `set_exits` places barriers where the pointer can leave.
  Pressing against one hands input to RemoteSync over libei until it is released.
  The portal cannot remember consent, so it is requested when the barriers are first set in each run.
- **Edge strips** (`wayland/strips.rs`) replace the input capture portal on desktops without it (COSMIC, and wlroots desktops such as Sway).
  An invisible strip, one pixel wide, is placed along each edge the pointer can leave, through the wlr layer shell.
  The pointer touching a strip activates it.
  Taking input then locks the pointer there (pointer constraints), reads its motion (relative pointer), and takes the keyboard, while the desktop's shortcuts are inhibited.
  The strips run on a separate Wayland connection and thread, and share activation and the input sink with the portal path.
- **Virtual keyboard and pointer** (`wayland/uinput.rs`): with one monitor, injected input goes through uinput devices, which the compositor treats as physical devices.
  Their input reaches the lock screen, which input through the remote desktop portal does not.
  The pointer is absolute over the monitor, in logical pixels, without acceleration.
  Compositors map such a device differently with several monitors, so it is used with one monitor only.
  Access to `/dev/uinput` is granted by the package's udev rule (`packaging/linux/60-remotesync-uinput.rules`) to the user logged in at the computer (`uaccess`), and the package loads the module.
- The monitor layout comes from the compositor (xdg-output), in the logical coordinates the portals use.

### Windows Console Agent

On Windows, a node can run as a service in session 0, which has no desktop (*Keep running when logged out*).

- The service's supervisor (`core/src/winservice.rs`) starts an agent in the console session, running as `SYSTEM`, which performs input on the real desktop, including administrator windows, UAC prompts and the lock screen.
- To the node, the agent is a `Desktop` like any other: `console::AgentDesktop` forwards each call over the service's pipe, and the agent (`console::serve`) runs it and sends captured input back as it arrives.
- The pipe carries frames of a little-endian `u32` length and a postcard message: a `Call` from the node, and a `Msg` back (an answer, in order, or a captured event at any time).
- `core/src/console` defines the same messages with the input payloads replaced by stand-ins, so the service can relay frames without the input types.
  A test in `remotesync-desktop` verifies that the two definitions match.

### Linux Sessions

A daemon started at boot has no desktop session.
The app, running in the user's session, hands the session's environment to the daemon as it attaches (`core/src/desktop.rs`, `adopt`), and the daemon restarts itself with it.

## Desks and Layout

`kvm/layout.rs` and `kvm/geometry.rs`.

- A **desk** is one arrangement of devices, for one place where they are used together.
  A laptop may belong to a desk at work and a desk at home.
- A desk may have a name (`Desk::name`).
  Named desks are profiles: several may hold the same devices, and are never merged.
  Unnamed desks of the same devices, as two devices create before their first exchange, are merged into the one changed last.
- The desk in use is chosen first from the complete desks, whose devices this computer all reaches directly, and otherwise from the desks with any device reached.
  A desk with a device missing may leave the others apart, as the middle one of three computers does.
  Of either, the one chosen last (`Desk::chosen`) is used, then the one with the most devices reached, then the one used last.
  Choosing a desk is a change of the desk, so the choice reaches all its devices.
  With no desk reachable, the desk last arranged remains in use for a while, and arranging a device that belongs to no desk starts a new one.
- A computer disconnects from all desks with `disconnect_desks` (`KeyboardMouse::disconnected`, stored on each computer).
  The setting lists the devices of the desk that was in use and every desk device reachable at that time.
  The computer then tells each listed device over the `remotesync.desk-disconnect/1` service, and each device of a desk it shares with that computer disconnects in the same way, without telling others.
  A device that does not offer the service declines it, and remains connected.
  A disconnection releases at once a display held on for the desk.
  A desk is then used only when a device outside that list is reachable, which indicates that the computer was moved to another desk.
  Links remain open, because they show which devices are reachable, and input from a listed device is returned to it as `TakenBack`.
  While another desk is in use, listed devices that are out of reach are removed from the list, so that returning to them connects their desk again.
  The setting also holds the network the computer was on, identified by the hardware and IPv4 addresses of the default router (`kvm/network.rs`).
  After one minute on another network with no listed device reachable, the disconnection ends.
  Connecting a cable at the same desk may change the network, but leaves the listed devices reachable.
  The disconnection remains while the router's hardware address is unknown, as on some VPNs.
  Choosing a desk, on this computer or later on another of its devices, ends the disconnection.
  Because the choice reaches all the desk's devices, a desk chosen on any of them connects all of them again, as the disconnection disconnected them.
  Arranging a screen on a desk, which puts the desk in use, counts as choosing it.
- A deleted desk (`Desk::deleted`) keeps its devices in `Desk::left` and no screens, so that the deletion reaches each of them.
  A named desk without devices is listed, as a new desk is before its devices are placed.
- A desk not in use is edited with `place_screen` and the desk's ID.
  The desk remains not in use, and keeps the time it was last used.
- Each device is a rectangle the size of its screen, placed flush against the others.
  The pointer crosses wherever two rectangles touch, at the same point.
- Each device stores its view of the desk (`Desk::screens`, with itself at 0, 0) and the desk's version: the time of the last change (Unix milliseconds) and the device that made it.
- Devices exchange their desks over the `remotesync.layout/3` service when one changes and every 60 seconds.
  The latest change wins on every device.
  A device that does not offer `remotesync.layout/3` is reached over `remotesync.layout/2`, which carries desks without their names and choices.
  A desk received over `remotesync.layout/2` leaves the name and the choice of the receiver's copy unchanged.
  A desk is sent only to its devices, and to devices just removed from it.
- Monitors are not part of the shared desk: each device reports its monitors.
- The arrangement uses units of 1/96 inch (`kvm/screens.rs`), so displays of the same physical size are equal in it.
  `Desktop::measured` supplies the physical sizes: the EDID on Windows, Quartz on macOS and RandR on X11.
  If one display of a device reports no plausible size, as on Wayland, all its displays are sized by their scaling.
  Displays that touch on the desktop touch in the arrangement.
  Pointer motion remains in desktop coordinates.
  Each device converts positions between the two, display by display, so the messages between devices carry units only.
  A computer with several monitors moves as one piece, and the pointer leaves through any monitor edge with nothing of the same computer beyond it.

## Control Handoff

`kvm/share.rs`, `kvm/receive.rs`, `kvm/links.rs` and `kvm/wire.rs`.

- **Links.** Each device keeps a link to each device arranged with it, remade every 5 seconds when down.
  A link starts over TCP when necessary and moves to UDP when possible.
  A TCP link with no input crossing it retries UDP every 60 seconds.
- **The sharing computer** owns the arrangement.
  A watcher thread polls the pointer.
  At an edge with a screen beyond it, the sharer captures local input (`Desktop::capture`) and streams it to the receiving device.
- **The receiving computer** injects what arrives through the `remotesync.input/1` service, only if *Allow control from the account's devices* is enabled there.
- **The most recently used computer has control.**
  A computer whose keyboard and mouse are on another device does not share its keyboard and mouse: its edges lead nowhere.
  Using a receiving computer's local mouse takes control back (`ToSource::TakenBack`): the sharer releases everything, and the receiving computer has control again.
- **Escape combination.** Ctrl, Shift, Alt and Super held together return input to the sharing computer from wherever it is, regardless of the receiving computer's state (`ESCAPE`).
- **Liveness.** A receiving computer with input sends `ToSource::Alive` every second.
  A sharer that stops hearing it takes its keyboard and mouse back, and leaves that device's edges alone for 5 seconds (`COOL_DOWN`).
- **Clipboard.** The sharer's clipboard text (up to 1 MB) travels with `ToTarget::Enter`.
  The receiver's clipboard text travels back with `AtEdge` or `TakenBack` if it changed.

**Wire format.** One stream per pair of devices, carrying length-prefixed (`u32`, big-endian) postcard frames.
Pointer motion after a pause is sent at once and opens a 4 ms window.
Motion within the window is summed and sent as one message when it ends (`write_link` in `desktop/src/kvm/wire.rs`).
Any other message sends the pending motion first, so the order of events is preserved.

| Message                                      | Direction         | Meaning                                                                                                                  |
| -------------------------------------------- | ----------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `ToTarget::Enter { x, y, clipboard }`        | Sharer → receiver | Input enters at (x, y) of the receiver's desktop box, with the sharer's clipboard text                                   |
| `ToTarget::Input(Event)`                     | Sharer → receiver | One input event; pointer motion is combined over 4 ms (`MOTION_EVERY`)                                                   |
| `ToTarget::Leave`                            | Sharer → receiver | Input left the receiver: release everything                                                                              |
| `ToSource::Ready { displays }`               | Receiver → sharer | Ready, with the receiver's displays                                                                                      |
| `ToSource::Refused(reason)`                  | Receiver → sharer | Control rejected                                                                                                         |
| `ToSource::AtEdge { edge, x, y, clipboard }` | Receiver → sharer | The pointer is pushing out through an edge with nothing of the receiver beyond it; the sharer decides where it goes next |
| `ToSource::TakenBack { clipboard }`          | Receiver → sharer | The receiver's local mouse was used; control returns to it                                                               |
| `ToSource::Alive`                            | Receiver → sharer | Still present, with input                                                                                                |

## Presence and Displays

- **Idle time** (`input/src/idle.rs`) determines *Away*.
  Use means keyboard or mouse input, local or injected, or something keeping the display on, such as a video.
  - On Linux: Wayland's idle notifications (ext-idle-notify, on COSMIC, KDE and wlroots desktops), else GNOME's idle monitor and its session's inhibitors, else X11's screensaver extension (input only).
  - On macOS: the time since the last input, and display-sleep assertions.
  - On Windows: the time since the last input, and whether a program requests the display (asked from the user's session by the console agent).
- **Keeping displays on** (`input/src/awake.rs`, `desktop/src/kvm/awake.rs`): while any device of a desk is in use, the others keep their displays on, and a display that turned off wakes when input arrives.
  - A device in use announces it to the desk's linked devices every 30 seconds over the `remotesync.desk-in-use/1` service.
    A device that heard it within 75 seconds keeps its display on, unless *Keep screens on while this desk is in use* is disabled there.
  - On macOS, a `PreventUserIdleDisplaySleep` assertion is held, and user activity is declared when input arrives, which wakes a dark display.
  - Windows holds the display-required execution state from a dedicated thread.
  - Linux uses the session's screensaver inhibitor (`org.freedesktop.ScreenSaver`, else GNOME's session manager).
  - What this holds is not counted as use.

## Lock and Login Screens

`input/src/lock.rs`.

| Platform                | Lock screen                                   | How                                                                                                                       |
| ----------------------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Windows                 | Accepts input                                 | Through the console agent, which runs on the secure desktop                                                               |
| macOS                   | Accepts input                                 | Injected input reaches the lock screen                                                                                    |
| X11                     | Accepts input                                 | XTest reaches the lock screen                                                                                             |
| Wayland                 | Accepts input with one monitor                | Through the virtual keyboard and pointer; the remote desktop portal's input does not reach the lock screen                |
| Linux, login screen     | Accepts input with *Type at the login screen* | Through the login-screen helper's virtual keyboard and absolute pointer, for the node of the administrator who enabled it |
| Windows, login screen   | Accepts input with *Type at the login screen* | Through the console agent, for the node of the administrator who enabled it                                               |

- On Wayland with several monitors, a computer whose screen locks while it is controlled returns the keyboard and mouse, and rejects them while locked.
- The lock state on Linux comes from logind's `LockedHint` of the user's active graphical session (set by GNOME's and KDE's lock screens), polled in the background, and from that session's `Lock` signal, which COSMIC's lock screen uses.
  No signal reports the end of a COSMIC lock, so the state is held for a period.
- **The Linux login screen** (before anyone logs in) belongs to the display manager's user, whose session the user's node cannot reach.
  With *Type at the login screen*, a root helper serves the setting owner's node instead: a login-screen desktop (`input/src/login.rs`) with a virtual keyboard and an absolute pointer over the display DRM shows, input only, through the console agent's protocol.
  The helper's rules and trust checks are in [SERVICE.md](SERVICE.md#login-screen-linux).

## Testing

`desktop/tests/kvm.rs` runs two devices against a server in one process, each on a separate Xvfb display, and verifies that the pointer crosses to the other device and back:

```sh
cargo test -p remotesync-desktop --test kvm -- --ignored
```

The test requires Xvfb.
Other platforms are tested manually.

## Limitations

- **Wayland pointer position.**
  The pointer position is known only while it presses against a barrier, or while injected input moves it.
  Local mouse movement on a controlled Wayland computer is not observed, so it cannot take control back with its local mouse.
- **Wayland consent.**
  The input capture portal requests consent in every run, since it cannot remember it.
- **Multiple monitors on Wayland** use the remote desktop portal, whose input does not reach the lock screen.
- **Windows elevated windows.**
  Without *Keep running when logged out*, Windows does not permit input into programs running as administrator, or onto the lock screen.
- **Trackpad gestures** are not transmitted.
  On macOS, gestures are held back while the keyboard and mouse are elsewhere.
  On Windows, three-finger gestures are processed before applications receive them.
- **Scrolling** on X11 and Windows does not distinguish trackpad from mouse.

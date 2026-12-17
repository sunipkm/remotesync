# Input at the Linux Login Screen

This document is a proposal intended for developers working on RemoteSync.
It describes a privileged helper that lets one designated node control the Linux login screen with input from the account's other devices, before anyone logs in.
It is a prerequisite for unattended Linux hosting in [remote-desktop.md](remote-desktop.md), whose capture would extend the same helper.

## Problem

With *Keep running when logged out*, a Linux node runs from boot as its user (`remotesync@<user>.service`, see [SERVICE.md](../SERVICE.md)).
Before anyone logs in, the display shows the login screen (GDM), whose session belongs to the `gdm` user:

- the udev rule (`packaging/linux/60-remotesync-uinput.rules`) grants `/dev/uinput` through `uaccess` to the user of the active session, which is `gdm`, so the node cannot create a virtual keyboard or pointer;
- the node has no display session to read the screen layout from.

Input sharing therefore works on the lock screen, after a user logged in, but not on the login screen.
Programs that appear to work at the login screen avoid it instead: Sunshine on a computer with automatic login, for example, runs in a session that GDM starts at boot.

## Rules

These rules were agreed before the design:

- **One designated node controls the login screen**: the node of the administrator who turns the setting on.
- **Only that administrator turns the setting off** in RemoteSync; other administrators cannot take it over.
  Root retains access to the configuration, so administrators settle disagreements among themselves.
- **The setting ends with its owner**: when the owner's account is deleted, or the owner turns off *Keep running when logged out*.
- **Each logged-in session belongs to its user's node**, as today: the helper serves only while the login screen is active.
- The node can do only what a person at the keyboard can: typing a password still requires the password.

## Design

### The Helper

- The helper is the RemoteSync program run as `remotesync login-screen-helper` by a system unit, `remotesync-login-screen.service`, installed by the packages and disabled by default.
- It runs as root, in order to open `/dev/uinput` and the DRM device regardless of which session is active.
- It listens on a Unix socket, `/run/remotesync/login-screen.sock`, and has no network access.
- It serves the input layer's `Desktop` interface over that socket with the console agent's protocol (`core/src/console`, `desktop/src/console`), so the node's input sharing uses it as a desktop, as on Windows.

| `Desktop` call              | The helper                                                                                         |
| --------------------------- | -------------------------------------------------------------------------------------------------- |
| `displays`, `bounds`        | The CRTC positions and modes of the active connectors, read from DRM (`/dev/dri/card*`)            |
| `pointer`, `warp`           | The position of an absolute virtual pointer, which the helper sets and therefore knows             |
| `inject`                    | Keys and buttons on a virtual keyboard; motion moves the absolute pointer, clamped to the displays |
| `release_all`               | Releases every key and button it holds                                                             |
| `capture`                   | Not supported: input is shared only towards the login screen, not from it                          |
| Clipboard, idle, keep awake | Not supported at the login screen                                                                  |

### Trust

The helper serves a connection only if all of the following hold:

1. **The connecting process belongs to the owner**: the socket's peer credentials (`SO_PEERCRED`) give the owner's user ID.
2. **The connecting process is the owner's node**: `/proc/<pid>/cgroup` places it in the owner's `remotesync@<user>.service` unit.
   Only root and systemd move processes between the system's units, so a program the user starts elsewhere cannot pass this check.
3. **The login screen is active**: logind's active session on `seat0` has the class `greeter`.
   When a user logs in, the helper releases everything it holds, removes its virtual devices and closes the connection; the user's own node takes the session over.
4. **The owner still exists**: the owner's account exists and their unit is enabled.
   Otherwise the helper turns the setting off.

A program running as the owner can still read the owner's keys from the RemoteSync home and, where `kernel.yama.ptrace_scope` is 0, attach to the node.
Ubuntu's default of 1 prevents attaching to a process that is not a descendant.
This matches the Linux trust boundary in [SERVICE.md](../SERVICE.md#security): Linux has no protected node.

### Enabling and Disabling

- The setting is offered to administrators (members of `sudo` or `wheel`) whose *Keep running when logged out* is on.
- Turning it on runs `pkexec remotesync login-screen on`, which records the owner's user ID (`PKEXEC_UID`) in `/etc/remotesync/login-screen.toml` and enables the unit.
- Turning it off runs `pkexec remotesync login-screen off`, which succeeds only for the recorded owner.
- The app shows whether the setting is on, and who owns it, to every administrator.

### Input Path

- The helper creates two `uinput` devices when the owner's node connects: a keyboard with every key the protocol carries, and an absolute pointer with buttons and wheels spanning the displays.
- The compositor of the login screen (GNOME Shell on Wayland, or the X server) picks them up as new input devices on `seat0`, as it does for any device.
- Keys are evdev key codes, translated from the protocol's USB HID usages as the Linux input layer translates them today; the login screen's own keyboard layout applies.
- An absolute pointer avoids pointer acceleration, which a relative device receives from libinput and the helper cannot turn off at the login screen; it also gives the helper the exact pointer position for edges.

## Packaging

- The packages ship the unit, disabled, and a polkit policy for `remotesync login-screen`.
- The unit runs with `NoNewPrivileges=yes`, `PrivateNetwork=yes`, `RestrictAddressFamilies=AF_UNIX`, `ProtectSystem=strict`, `ProtectHome=yes`, `DeviceAllow=/dev/uinput rw` and `DeviceAllow=char-drm r`, and a writable `RuntimeDirectory=remotesync`.
- `remotesync-cli` ships the same unit, for headless machines with a display attached.

## Implementation

1. **The helper**: the unit, the socket, the trust checks, the `uinput` devices and DRM display reading, serving the console agent's protocol.
2. **The node**: on Linux, while no session of its user is active and the setting names it, input sharing uses the helper as its desktop; it reconnects when the login screen returns.
3. **The setting**: `remotesync login-screen on|off|status`, the polkit policy, and the switch in *Settings → Remote Access*.
4. **Tests**: the trust checks with test credentials and cgroups; an end-to-end test on a virtual machine with GDM, on Wayland and X.
5. **Documentation**: SERVICE.md, INPUT-SHARING.md, GUIDE.md and the notice, which must state that the owner's devices can type at the login screen.

## Open Questions

- **Absolute pointer mapping**: whether GNOME Shell on Wayland maps an absolute pointer to the whole desktop or to one monitor at the login screen, and whether the X server does the same; the relative pointer with position tracking is the fallback.
- **The greeter's session class**: confirming that logind reports `greeter` for GDM's login screen on current Ubuntu and Fedora, and how other display managers (SDDM, LightDM) appear.
- **Fast user switching**: a second user's login screen appears while the first user's session continues; whether the helper serves it, given that the first user's node also holds its session.
- **Headless computers**: without a connected display, DRM reports no active CRTC, and there is no login screen to control; the setting is then not offered.

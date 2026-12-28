# Privacy and Security Notice

This document is intended for maintainers changing the app's Privacy & Security notice.
It holds the notice's text, which the app shows as a banner on the chat list until accepted, and under *Settings → About*.
The sheet lists the general points, then the platform-specific points, with this computer's platform first and expanded.

The app's copy of the text is in `ui/src/lib/notice.ts`.
When the text changes, update both copies, and raise `NOTICE_VERSION` in `notice.ts` so that the banner is shown again.

## Banner

Privacy & Security

The sheet it opens has the same title.

## General

- Other devices in your account can browse, copy and write the folders this device shares, and can delete files in writable folders when mirroring.
  By default, the home folder is shared and writable.
  Sharing only the folders other devices need, under *Settings → Shared Folders*, is recommended.
- Collaborators can send messages and offer files and folders.
  Each transfer, which may contain several files and folders, must be accepted, and is saved to a folder you choose.
  Chat attachments of up to 10 MB are received without confirmation, and stored with the chat history.
  Collaborators have no access to your files.
- On a server that serves GitHub organizations, the members of each of your organizations see your login and name in its directory once you have signed in.
  They do not see your devices, or your other organizations.
  Unless the organization's Admins require invitations, they can write to you without one, and then have a collaborator's access.
- Messages reach every online device in your account.
  A file offered to you is delivered to the first of your devices that accepts it.
- With *Allow control from the account's devices* enabled, other devices in your account on the same local network can move the pointer, click and type on this computer.
  Collaborators' devices never receive input control.
- When control passes between devices, the text on the clipboard is transferred to the device receiving control.
  During a Remote Desktop session that controls a computer, text copied on either computer is transferred to the other.
- SSH and tunnels are disabled until enabled under *Settings → Remote Access*.
- All connections are end-to-end encrypted.
  Devices connect directly when possible.
  Otherwise, the relay forwards traffic it cannot decrypt.
  The server coordinates connections and stores account data, but cannot read files or messages.

## macOS

- **Accessibility:** permits RemoteSync to click and type in any application.
  Required for other devices to control this Mac.
- **Input Monitoring:** permits RemoteSync to receive all keyboard and mouse input.
  Required to forward input to another computer when the pointer crosses a screen edge, and for *Immersive Mode* in Remote Desktop.
- Input from other devices reaches the lock screen, but macOS prevents RemoteSync from reading text typed into password fields.

## Windows

- **Keyboard and mouse input:** while input sharing is configured, RemoteSync receives all keyboard and mouse input on this computer.
  Required to forward input to another computer when the pointer crosses a screen edge.
- With *Keep running when logged out* enabled, a RemoteSync component runs with system privileges.
  Other devices in your account can then type into the lock screen and into administrator prompts, and approve them.
- With *Type at the login screen* enabled by an administrator, that administrator's other devices can also type at the login screen while no user is logged in.
- With *Keep running when logged out* enabled, a firewall rule allows incoming connections to RemoteSync on every network profile.
  RemoteSync accepts connections only from authenticated devices in your account or belonging to your collaborators.

## Linux (X11)

- X11 permits any program to observe and simulate keyboard and mouse input, and to read the clipboard, without additional permission.
  RemoteSync uses this access.
  Other programs have it as well.
- Input from other devices reaches the lock screen, so the password can be typed from another computer.
- With *Type at the login screen* enabled by an administrator, a RemoteSync component runs with administrator privileges.
  That administrator's other devices can then type at the login screen, before anyone logs in.

## Linux (Wayland)

- **Virtual keyboard and pointer:** the package permits the logged-in user to create virtual input devices.
  Any program run by that user can use them to type and click, including on the lock screen.
  RemoteSync uses them so that other devices can unlock this computer.
- **Clipboard:** RemoteSync reads and writes the clipboard of every application, not only the application in the foreground.
- **Sharing this keyboard and mouse:**
  - On GNOME and KDE, the desktop requests permission each time RemoteSync starts.
  - On desktops without that request, such as COSMIC, no permission is requested.
    RemoteSync takes the keyboard and pointer when the pointer reaches a screen edge with another device beyond it.
- **Receiving control without the virtual keyboard and pointer:** the desktop requests permission once, and records it.
- With *Type at the login screen* enabled by an administrator, a RemoteSync component runs with administrator privileges.
  That administrator's other devices can then type at the login screen, before anyone logs in.

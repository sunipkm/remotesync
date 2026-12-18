# UI Text Survey

This document is intended for the maintainer reviewing every hint, empty state, tooltip and message the app shows.
Each text is checked against the rule: plain labels, without text that describes the UI itself or a sentence that repeats what a label or control already says.
Each line is marked with ✓, ✗ or a revised wording.
The marked wording is then applied.

- **Remove**: says nothing the control does not say, or explains the UI.
- **Shorten**: carries information, in too many words.
- **Keep**: states something the reader would not otherwise know (a consequence, a requirement, a limit).

---

## Remove

| Where                                    | Text                                                                                                                                                              |
| ---------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Keyboard and Mouse, arrangement          | "Move across where the screens touch." Remove                                                                                                                     |
| Keyboard and Mouse, arrangement (empty)  | "Your other devices appear here once they're signed in." remove                                                                                                   |
| Keyboard and Mouse, arrangement (empty)  | "Your devices on this network appear here." remove                                                                                                                |
| Shared Folders                           | "Personal device access only."                                                                                                                                    |
| General → Keep running in the background | "Closing the window leaves RemoteSync running."                                                                                                                   |
| Remote Access → SSH and tunnels (off)    | "Lets personal devices remotely access this device over SSH."                                                                                                     |
| Remote Access → Listening ports          | "Personal devices can connet to services on these ports" (you chose this wording; it may stay)                                                                    |
| Remote Access → Incoming ports           | "Access a services on a remote device bound to an incoming port." (as above)                                                                                      |
| Devices → device page (receive-only)     | "It only receives files: nothing to browse." (the Browse button is already disabled) remove                                                                       |
| Devices → keys                           | "Creates a one-time key enroll a command line device." (twice: list and dialog)                                                                                   |
| Devices → refresh button tooltip         | "Refresh availability of personal devices and collaborators."                                                                                                     |
| Conversation, empty self chat            | "Send yourself notes, links and files, synchronized across personal devices.."                                                                                    |
| Transfers, empty                         | "No transfers yet."                                                                                                                                               |
| Sign-in                                  | "RemoteSync Server Address" (under a field whose placeholder is `https://sync.example.org`)                                                                       |
| Browse, nothing to browse                | "None of your other devices can be browsed." → "No Device Available."                                                                                             |
| Chat list, nobody yet                    | "Enroll a personal device, or invite a collaborator by their GitHub username." (the heading and the Add a Collaborator button say it) [update text there as well] |
| Divider tooltip                          | "Drag to resize. Collapses to profile images only."                                                                                                               |
| Attachment viewer tooltip                | "Click or press Escape to close"                                                                                                                                  |
| Account → Server admins                  | ~~"Contact them about anything to do with this server."~~ (removed)                                                                                               |
| Account                                  | ~~"CLI devices and their keys are under Devices."~~ (removed)                                                                                                     |

## Shorten

| Where                                                    | Now                                                                                                                                                                                       | Proposed                                                     |
| -------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| Messages after turning on the background service (macOS) | "RemoteSync now keeps running in the background"                                                                                                                                          | "Running in the background"                                  |
| … turning it off                                         | "RemoteSync now runs only while the app is open"                                                                                                                                          | "Runs only with the app open"                                |
| … Linux/Windows                                          | "RemoteSync now keeps running when you sign out" / "…runs only while you're signed in"                                                                                                    | "Runs when signed out" / "Runs only while signed in"         |
| macOS background service hint                            | "From login, also with the app closed."                                                                                                                                                   | "From login."                                                |
| Linux/Windows service hint                               | "Starts with the computer. Asks for an administrator."                                                                                                                                    | "Requires administrator privileges."                         |
| Finder Quick Action installed                            | "Installed the Finder Quick Action "Send with RemoteSync" (right-click > Quick Actions). If it doesn't show up, enable it in System Settings > Keyboard > Keyboard Shortcuts > Services." | "Added to Finder's Quick Actions"                            |
| Explorer / file manager entries removed                  | "Removed the Explorer context-menu entry." / "…file-manager context-menu entries." / "…Finder Quick Action."                                                                              | "Removed"                                                    |
| SSH entries hint                                         | "ssh, scp, rsync, git and VS Code reach your devices as name.rs.internal. Kept up to date."                                                                                               | "Devices configured as SSH hosts with `<name>.rs.internal`." |
| Command line hint                                        | "remotesync in Terminal, with completions and man pages."                                                                                                                                 | "Completions and man pages."                                 |
| Devices, server unreachable                              | "Can't reach the server. Retrying; devices on this network still work."                                                                                                                   | "Server unreachable. Local devices still work."              |
| Prompt, later button tooltip                             | "Decide later: it waits under Devices"                                                                                                                                                    | "Decide later"                                               |
| Updates button tooltip                                   | "Downloads it, checks its signature, installs it and restarts RemoteSync"                                                                                                                 | remove                                                       |
| Remote browser filter tooltip                            | "Type to filter this folder; press Enter to search its subfolders too"                                                                                                                    | "Enter: earch subfolders"                                    |
| Send / Browse "Mirror" tooltips                          | "Delete files at the destination that aren't in the source (rsync --delete), within the folders being sent" (and the Browse twin)                                                         | "Remove files not in source (rsync --delete)"                |
| Send / Browse "Include ignored" tooltips                 | "Override .gitignore rules: send ignored files too, and let Mirror delete ignored files at the destination"                                                                               | "Ignores .gitignore"                                         |
| Send dialog, to a collaborator                           | "They choose where to save it when they accept."                                                                                                                                          | "Saved at the chosen location."                              |
| Device key dialog                                        | "Each key signs in one device, once."                                                                                                                                                     | "Keys are uniquely assigned to devices."                     |
| Role badge tooltips                                      | "Can send files, never receive them" / "Can receive files, never send or be browsed"                                                                                                      | "Sends only" / "Receives only"                               |
| Admin badge tooltip                                      | "One of this server's admins"                                                                                                                                                             | "Server admin"                                               |
| Relay tooltip                                            | "Through the server: slower"                                                                                                                                                              | "Slower"                                                     |

## Keep (A Consequence or Requirement You'd Otherwise Not Know)

| Where                              | Text                                                                                                                                                         |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Chat → Keep messages               | "Older messages are deleted on this device only."                                                                                                            |
| Network → Port                     | "For devices on this network. Takes effect after a restart." (could be just "Takes effect after a restart.") [Shorten]                                       |
| General → Skip files in .gitignore | "Not accessed."                                                                                                                                              |
| Permission rows                    | "Accessibility and Input Monitoring. Then restart RemoteSync." / "Input capture, asked once." / "Remote desktop, asked once."                                |
| Trackpad (Windows / X11)           | "Functions as mouse." / "Functions as mouse."                                                                                                                |
| Allow control, while controlled    | "Change it from this computer"                                                                                                                               |
| Transfers → discard confirmation   | "Files and folders created during this transfer, including partial transfers, will be deleted. Files present before beginning of transfer are not accessed." |
| Sign out confirmation              | "This device disconnects from your account. Other personal devices and collaborators won't be able to reach it until you sign in again."                     |
| Device key, shown once             | "Shown once. On the device, run: …"                                                                                                                          |
| Waiting message tooltip            | "Queued: Delivered when collaborator comes online"                                                                                                           |
| Errors                             | "Couldn't load messages: …", "Couldn't check for updates: …", "Couldn't copy: select the key and copy it"                                                    |

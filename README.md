# RemoteSync

This document is intended for users, administrators and developers evaluating RemoteSync.
RemoteSync transfers files, synchronizes folders, provides chat and carries SSH between your computers, and exchanges files with collaborators.
It runs on Windows, macOS and Linux.

Signing in with GitHub registers a computer as a device of your account.
Devices connect directly when possible, on the local network or through NAT traversal, and otherwise through the relay.
All traffic is end-to-end encrypted.
The server does not track usage beyond aggregate compute, storage, and network resources consumed, and only collects information necessary for its operation.
See [Data stored and collected](docs/SERVER.md#data-stored-and-collected) for a complete list of information collected.

| Feature              | Description                                                                              |
| -------------------- | ---------------------------------------------------------------------------------------- |
| **File transfer**    | Drag and drop, the tray menu, or *Send with RemoteSync* in the file manager              |
| **Synchronization**  | rsync-style delta transfer, with resumption and per-file verification                    |
| **Chat**             | Between your devices and with collaborators, with history replicated across your devices |
| **SSH and tunnels**  | `ssh laptop.rs.internal`, `rss laptop`, and TCP/UDP port forwarding                      |
| **Input sharing**    | One keyboard and mouse across computers on the same local network                        |
| **Headless devices** | `remotesync-cli` for servers, storage and instruments, with per-device capabilities      |
| **Streams**          | Records and files from instruments into a storage system, delivered after outages        |

RemoteSync requires a central coordination and relay server, accessible from all your devices (preferably on the internet).
GitHub authentication is used for user identification.
The scope of a RemoteSync server can be limited by requiring users to be members of a [GitHub Organization](https://docs.github.com/en/organizations).
Apart from GitHub authentication, no third-party services are used in RemoteSync.
Server setup is described in [docs/SERVER.md](docs/SERVER.md) for system administrators.

## Installation

| Platform                          | Package                                                                                                |
| --------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Windows                           | `RemoteSync_<version>_x64-setup.exe` (for everyone on the computer, or the current user only)          |
| macOS 15 or later (Apple silicon) | `RemoteSync_<version>_aarch64.dmg`                                                                     |
| Linux                             | `RemoteSync_<version>_amd64.deb`, `RemoteSync-<version>-1.x86_64.rpm`                                  |
| Linux, headless                   | `remotesync-cli_<version>_amd64.deb`, `remotesync-cli_<version>_arm64.deb` (Debian 12+, Ubuntu 22.04+) |
| Linux, host device                | `remotesync-host_<version>_amd64.deb` (Debian 12+, Ubuntu 22.04+)                                      |
| Windows, host device              | `RemoteSync-Host_<version>_x64-setup.zip` (Windows 10+)                                                |
| Server                            | `remotesync-server_<version>_amd64.deb`, `remotesync-server_<version>_arm64.deb`                       |

Packages are published on the [releases page](https://github.com/sunipkm/remotesync/releases).
The desktop app supports self-update.
The `remotesync-cli` and `remotesync-host` packages are updated with `sudo remotesync update`, or [automatically](docs/GUIDE.md#updates).
The app, `remotesync-cli` and `remotesync-host` packages are mutually exclusive: each includes the command-line interface.
A [host device](docs/GUIDE.md#host-devices) is a computer without the app whose screen your devices view and control.

## Getting Started

Install the application depending on your platform.
On macOS and Linux, the server's installation script installs it (`curl -fsSL https://<server>/install | sh`).
On Linux, the script installs the `.deb` with apt, or the `.rpm` with dnf or zypper.
With pacman (Arch Linux and its derivatives), it builds a package from the `.deb` with makepkg and installs it with pacman, and must be run as a regular user, who is asked for the administrator password.
An installation made with pacman is updated by running the script again, not by the app's self-update.
Then open the app, enter the server address and select **Sign in with GitHub**.
Your other devices are notified of the new device.
RemoteSync supports communication features exposed in the GUI through the command line interface, and provides additional capabilities such as SSH, file copy and port forwarding through the RemoteSync Shell (`rss`).

```sh
remotesync devices                            # list devices and collaborators
remotesync push laptop ./photos               # send to laptop's download folder
remotesync push laptop ./site --to Home/www --delete   # mirror into a folder
remotesync pull laptop Home/Documents/thesis --to ~/work
remotesync push @maya ./draft.pdf             # offer to a collaborator
remotesync msg me "note"                      # message your devices

rss laptop                                    # SSH through RemoteSync
rss cp ./photos laptop:Home/Pictures
```

On a headless Linux computer:

```sh
sudo apt install ./remotesync-cli_<version>_arm64.deb
remotesync login https://sync.example.org --key rsk_…   # key from Devices → Add a Managed Device
sudo systemctl enable --now remotesync@$USER
```

> [!NOTE]
> RemoteSync only provides an end-to-end encrypted connection between the two devices and tunnels unmodified SSH and SCP traffic, which are also encrypted.
> SSH authentication is handled by the SSH daemon on the target device.
> Device capabilities (RemoteSync equivalent of an ACL) are set only through the GUI.
> Headless devices sponsored by a user through an enrollment key cannot self-modify capabilities.

See the [user guide](docs/GUIDE.md) for a list of all available features.

## Security

RemoteSync is a peer-to-peer messaging system with a central directory, not a virtual network.
A device responds only to requests for which it has a handler (file transfer, chat, folder listing), and each handler authorizes the caller.
No other service on the computer is reachable, except ports explicitly opened for tunnels and SSH.

- All connections use TLS 1.3 with mutual authentication by device keys, including relayed connections.
  The server cannot read files, messages or keys.
- Your devices have access to the folders you share.
  Collaborators can only chat and offer files and folders that have to be explicitly accepted.
- The server determines which devices belong to an account.
  Control of your GitHub account or of the server is sufficient to add a device to your account.
  Limiting exposure through a GitHub Organization is recommended.

See [docs/SECURITY.md](docs/SECURITY.md) for the complete model.

## Documentation

| Document                                       | Contents                                                                                  |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------- |
| [docs/GUIDE.md](docs/GUIDE.md)                 | User guide                                                                                |
| [docs/SECURITY.md](docs/SECURITY.md)           | Security and trust model                                                                  |
| [docs/SERVER.md](docs/SERVER.md)               | Server installation and administration                                                    |
| [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)     | Building, code conventions, testing and releases                                          |
| [docs/DESIGN.md](docs/DESIGN.md)               | Connectivity design                                                                       |
| [docs/PROTOCOL.md](docs/PROTOCOL.md)           | Protocol versioning                                                                       |
| [docs/CAPABILITIES.md](docs/CAPABILITIES.md)   | Capabilities of managed devices                                                           |
| [docs/STREAMS.md](docs/STREAMS.md)             | Streams of records and files, and the `remotesync-stream` library                         |
| [docs/INPUT-SHARING.md](docs/INPUT-SHARING.md) | Input sharing: the `input` and `desktop` crates                                           |
| [docs/SERVICE.md](docs/SERVICE.md)             | The background service: per-user nodes, the Windows service and console agent, front ends |
| [CONTRIBUTING.md](CONTRIBUTING.md)             | Code conventions and documentation style                                                  |

## Building

RemoteSync is a [Tauri](https://tauri.app) application with a Rust backend and frontend built on React and TypeScript.
Building requires Rust and Node.js 20 or later.
On Debian-based Linux, `scripts/build-linux.sh --deps` installs the required system packages.

```sh
npm ci
npm run tauri dev                    # development build with hot reload
cargo test --workspace && npm test
```

Release builds are described in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## License and Credits

RemoteSync is licensed under the MIT License.
Connections across networks use [iroh](https://github.com/n0-computer/iroh) (MIT/Apache-2.0).
The interface uses the [Inter](https://rsms.me/inter/) typeface (SIL Open Font License 1.1) and [Phosphor](https://phosphoricons.com) icons (MIT).

# RemoteSync

RemoteSync transfers files, synchronizes folders, provides chat and carries SSH between your
computers, and exchanges files with collaborators. It runs on Windows, macOS and Linux.

Signing in with GitHub registers a computer as a device of your account. Devices connect
directly when possible, on the local network or through NAT traversal, and otherwise through
the relay. All traffic is end-to-end encrypted.

| Feature | Description |
|---|---|
| **File transfer** | Drag and drop, the tray menu, or *Send with RemoteSync* in the file manager |
| **Synchronization** | rsync-style delta transfer, with resumption and per-file verification |
| **Chat** | Between your devices and with collaborators, with history replicated across your devices |
| **SSH and tunnels** | `ssh laptop.rs.internal`, `rss laptop`, and TCP/UDP port forwarding |
| **Input sharing** | One keyboard and mouse across computers on the same local network |
| **Headless devices** | `remotesync-cli` for servers, storage and instruments, with per-device capabilities |

RemoteSync requires a central coordination server accessible from all your devices (preferably
on the internet). The server also runs the relay. Setup is described in
[docs/SERVER.md](docs/SERVER.md). No third-party services are used.

## Installation

| Platform | Package |
|---|---|
| Windows | `RemoteSync_<version>_x64-setup.exe` |
| macOS (Apple silicon) | `RemoteSync_<version>_aarch64.dmg` |
| Linux | `RemoteSync_<version>_amd64.deb`, `RemoteSync-<version>-1.x86_64.rpm` |
| Linux, headless | `remotesync-cli_<version>_amd64.deb`, `remotesync-cli_<version>_arm64.deb` (Debian 12+, Ubuntu 22.04+) |
| Server | `remotesync-server_<version>_amd64.deb`, `remotesync-server_<version>_arm64.deb` |

Packages are published on the [releases page](https://github.com/sunipkm/remotesync/releases).
The desktop app updates itself. The app and `remotesync-cli` packages are mutually exclusive;
the app includes the command-line interface.

## Getting started

Open the app, enter the server address and select **Sign in with GitHub**. Your other devices
are notified of the new device.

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
remotesync login https://sync.example.org --key rsk_…   # key from Devices → Add a CLI Device
sudo systemctl enable --now remotesync@$USER
```

See the [user guide](docs/GUIDE.md) for all features.

## Security

RemoteSync is a peer-to-peer messaging system with a central directory, not a virtual network.
A device responds only to requests for which it has a handler (file transfer, chat, folder
listing), and each handler authorizes the caller. No other service on the computer is
reachable, except ports explicitly opened for tunnels and SSH.

- All connections use TLS 1.3 with mutual authentication by device keys, including relayed
  connections. The server cannot read files, messages or keys.
- Your devices can access the folders you share. Collaborators can only chat and offer files.
- The server determines which devices belong to an account. Control of your GitHub account or
  of the server is sufficient to add a device to your account.

See [docs/SECURITY.md](docs/SECURITY.md) for the complete model.

## Documentation

| Document | Contents |
|---|---|
| [docs/GUIDE.md](docs/GUIDE.md) | User guide |
| [docs/SECURITY.md](docs/SECURITY.md) | Security and trust model |
| [docs/SERVER.md](docs/SERVER.md) | Server installation and administration |
| [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) | Building, code conventions, testing and releases |
| [docs/DESIGN.md](docs/DESIGN.md) | Connectivity design |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Protocol versioning |
| [docs/cli-devices.md](docs/cli-devices.md) | Capabilities of command-line devices |

## Building

RemoteSync is a [Tauri](https://tauri.app) application with a Rust backend and a React and
TypeScript frontend. Building requires Rust and Node.js 20 or later; on Linux,
`scripts/build-linux.sh --deps` installs the required system packages.

```sh
npm ci
npm run tauri dev                    # development build with hot reload
cargo test --workspace && npm test
```

Release builds are described in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## License and credits

RemoteSync is licensed under the MIT License. Connections across networks use
[iroh](https://github.com/n0-computer/iroh) (MIT/Apache-2.0). The interface uses the
[Inter](https://rsms.me/inter/) typeface (SIL Open Font License 1.1) and
[Phosphor](https://phosphoricons.com) icons (MIT).

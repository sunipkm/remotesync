# RemoteSync

Send files, sync folders, chat and SSH between your own computers, and share files with the
people you work with. Windows, macOS and Linux.

Sign in with GitHub and the computer becomes one of your devices. Devices connect directly
when possible, on the local network or through NAT, and otherwise through your own relay
server. Traffic is end-to-end encrypted.

| | |
|---|---|
| **Send** | Drag and drop, the tray menu, or *Send with RemoteSync* in your file manager |
| **Sync** | rsync-style: only changes move, transfers resume, every file is verified |
| **Chat** | With yourself across devices and with collaborators; history on all your devices |
| **SSH and tunnels** | `ssh laptop.rs.internal`, `rss laptop`, port forwarding |
| **Keyboard and mouse** | One keyboard and mouse across your computers on the same network |
| **Headless devices** | `remotesync-cli` for servers, NAS boxes and instruments, with per-device permissions |

RemoteSync needs a server of your own: a small Linux VM runs the coordination server and
relay ([docs/SERVER.md](docs/SERVER.md)). No third-party services are used.

## Install

| Platform | Package |
|---|---|
| Windows | `RemoteSync_<version>_x64-setup.exe` |
| macOS (Apple silicon) | `RemoteSync_<version>_aarch64.dmg` |
| Linux | `RemoteSync_<version>_amd64.deb` or `RemoteSync-<version>-1.x86_64.rpm` |
| Linux, no desktop | `remotesync-cli_<version>_amd64.deb` or `_arm64.deb` (Debian 12+, Ubuntu 22.04+) |
| Server | `remotesync-server_<version>_arm64.deb` or `_amd64.deb` |

Packages are on the [releases page](https://github.com/sunipkm/remotesync/releases). The
app updates itself. The app and `remotesync-cli` packages can't be installed together; the
app includes the command line.

## Getting started

Open the app, enter your server's address and choose **Sign in with GitHub**. The computer is
now one of your devices, and your other devices are notified.

```sh
remotesync devices                            # your devices and collaborators'
remotesync push laptop ./photos               # to laptop's download folder
remotesync push laptop ./site --to Home/www --delete   # mirror into a folder
remotesync pull laptop Home/Documents/thesis --to ~/work
remotesync push @maya ./draft.pdf             # to a collaborator
remotesync msg me "note to my devices"

rss laptop                                    # ssh, through RemoteSync
rss cp ./photos laptop:Home/Pictures
```

On a computer without a desktop:

```sh
sudo apt install ./remotesync-cli_<version>_arm64.deb
remotesync login https://sync.example.org --key rsk_…   # key from Devices → Add a CLI Device
sudo systemctl enable --now remotesync@$USER
```

The [user guide](docs/GUIDE.md) covers everything else.

## Security

RemoteSync is peer-to-peer messaging with a central directory, not a network. A device acts
only on requests it has a handler for (a file, a chat message, a folder listing), and each
handler checks who is asking. Nothing else on the machine is reachable, except ports you
open for tunnels and SSH.

- Every connection is TLS 1.3 with mutual authentication by device keys, including through
  the relay. The server never sees files, chat or keys.
- Your devices can browse the folders you share. Collaborators can only chat and offer files.
- The server decides which devices belong to which account. Whoever controls your GitHub
  account or the server can add a device to your account.

Details: [docs/SECURITY.md](docs/SECURITY.md).

## Documentation

| Document | Contents |
|---|---|
| [docs/GUIDE.md](docs/GUIDE.md) | Using RemoteSync: devices, collaborators, chat, sync, SSH, keyboard and mouse |
| [docs/SECURITY.md](docs/SECURITY.md) | Trust and security model |
| [docs/SERVER.md](docs/SERVER.md) | Running the server |
| [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) | Building, code rules, testing, releases |
| [docs/DESIGN.md](docs/DESIGN.md) | Connectivity design |
| [docs/PROTOCOL.md](docs/PROTOCOL.md) | Protocol versions |
| [docs/cli-devices.md](docs/cli-devices.md) | Command-line device capabilities |

## Building

A [Tauri](https://tauri.app) app: Rust backend, React and TypeScript frontend. Requires Rust and
Node.js 20+; on Linux, `scripts/build-linux.sh --deps` installs the system packages.

```sh
npm ci
npm run tauri dev                    # run with hot reload
cargo test --workspace && npm test
```

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for release builds.

## License and credits

MIT. Connections across networks use [iroh](https://github.com/n0-computer/iroh)
(MIT/Apache-2.0). The UI font is [Inter](https://rsms.me/inter/) (SIL Open Font License 1.1);
icons are [Phosphor](https://phosphoricons.com) (MIT).

# Development

This document is intended for developers building, testing, signing and releasing RemoteSync.
The protocols are described in [PROTOCOL.md](PROTOCOL.md), and the architecture in [DESIGN.md](DESIGN.md).

## Repository Layout

RemoteSync is a [Tauri](https://tauri.app) application with a Rust backend and a React and TypeScript frontend.

| Path         | Contents                                                                                           |
| ------------ | -------------------------------------------------------------------------------------------------- |
| `net/`       | Transport: device identity, the iroh endpoint (local and punched paths, relay), TCP, NAT traversal |
| `coord/`     | Coordination protocol: messages, device IDs, capabilities, client                                  |
| `core/`      | Engine: discovery, synchronization, chat, accounts, tunnels, command-line interface                |
| `input/`     | Platform keyboard and mouse input                                                                  |
| `desktop/`   | Input sharing and the Windows console agent                                                        |
| `server/`    | `remotesync-server`: coordination server and relay                                                 |
| `cli/`       | `remotesync-cli`: the engine without a graphical interface                                         |
| `src-tauri/` | Desktop application                                                                                |
| `ui/`        | Frontend (React, Vite); `ui/src/mock.ts` substitutes for the backend in a browser                  |

## Building and Testing

Building requires Rust and Node.js 20 or later.
On Linux, `scripts/build-linux.sh --deps` installs WebKitGTK and the other required system packages.

```sh
npm ci
npm run tauri dev                    # development build with hot reload
cargo test --workspace && npm test   # Rust and frontend tests
node scripts/ui-screenshots.mjs      # screenshots of every screen, using the mock backend
```

The test suite includes end-to-end tests that run a server, relay and several devices in one process, covering sign-in, collaboration, file transfer and chat replication (`core/tests/account.rs`, `server/tests/e2e/`).

## Code Conventions

The code conventions are in [CONTRIBUTING.md](../CONTRIBUTING.md#code-conventions).

## Protocols

The device-to-device and device-to-server protocols carry `MAJOR.MINOR` versions independent of release versions.
Minor versions are additive.
Major versions are breaking, and peers negotiate the newest major version both support.
Tests pin the wire format.
See [PROTOCOL.md](PROTOCOL.md).

## Embedding the Engine

Applications may embed `remotesync-core` instead of running `remotesync-cli`, to obtain sign-in, the account's device list, all connection paths and resumable transfers:

```rust
let node = Node::new(home, tokio::runtime::Handle::current())?;
node.start_server().await?;
node.sign_in_with("https://sync.example.org", Some(enroll_key))?;  // once
node.set_transfer_hook(|e| index(e.peer_id, e.received, e.ended_ms));
node.register_service("nasd.ingest/1", Flow::Receive, Who::Own, |c| handle(c.stream));
let s = node.open_service(&nas_id, "nasd.ingest/1", Flow::Send).await?;
```

- **Services** are application protocols carried over RemoteSync's authenticated connections.
  The service name includes a version independent of RemoteSync's.
- `Flow` specifies the direction of data and is checked against both devices' permissions.
- `Who` specifies whether collaborators' devices may use the service.
- The `set_prompt_hook` method answers incoming offers programmatically.

## Release Builds

Each script runs the tests (unless `--skip-tests` is given) and writes its outputs, with `.sha256` checksums, to `dist/`.
Earlier outputs in `dist/` are removed unless `--keep-old` is given.

| Script                                                        | Output                                                                    |
| ------------------------------------------------------------- | ------------------------------------------------------------------------- |
| `scripts/build-linux.sh [--cli-only] [--deps] [--install]`    | The app as `.deb` and `.rpm`, and the `remotesync-cli` binary             |
| `scripts/build-linux.sh --all`                                | The same, and `remotesync-cli` and `remotesync-host` as `.deb`            |
| `scripts/build-cli.sh [--arch aarch64\|x86_64]`               | `remotesync-cli` as a `.deb`                                              |
| `scripts/build-host.sh`                                       | `remotesync-host` as a `.deb`, for this computer's architecture           |
| `scripts\build-host.ps1`                                      | RemoteSync Host as an NSIS installer for Windows, zipped                  |
| `scripts/build-server.sh [--arch aarch64\|x86_64] [--no-deb]` | The server as a `.deb` and a binary                                       |
| `scripts/build-macos.sh [--install]`                          | An Apple-silicon DMG, the update archive, and the `remotesync-cli` binary |
| `scripts\build-windows.ps1 [-Install]`                        | The NSIS installer and `remotesync-cli.exe`                               |

`scripts/build-cli.sh` and `scripts/build-server.sh` build with `cross` (Docker or Podman) in an image with glibc 2.31, for compatibility with Debian 12 and later and Ubuntu 22.04 and later.
They require `cargo-deb`.
`scripts/build-linux.sh --all` packages the `remotesync-cli` binary that it has built, without `cross`.
The packages of a release are built with it on Ubuntu 22.04, and the arm64 package of `remotesync-cli` with `scripts/build-cli.sh`.
`scripts\build-host.ps1` requires NSIS, which `scripts\build-windows.ps1` downloads.
`scripts/build-host.sh` requires `cargo-deb` and builds against this computer's GStreamer, so the package requires the same or a later release of the distribution.

CI (`.github/workflows/ci.yml`) runs only for server release tags or when started manually from the Actions tab.
It runs fmt, clippy and the build scripts on each platform.
It builds with the Rust release in its `RUST_VERSION`, so that lints added by a new Rust release do not fail a release.
Releases of the applications are built with the same Rust release.
To move to a newer release, run `cargo +<release> clippy --workspace --all-targets -- -D warnings` on Linux, macOS and Windows, then raise `RUST_VERSION`.

## macOS Code Signing

Without a certificate, the app is ad-hoc signed.
On first launch, macOS then blocks it (allowed under *System Settings → Privacy & Security → Open Anyway*) and treats each build as a different application, so Accessibility and Input Monitoring permissions must be granted again after every update.

A code-signing certificate preserves permissions across builds.
A self-signed certificate is sufficient.
An Apple *Developer ID* additionally enables notarization, which removes the first-launch prompt.

| CI secret                                     | Value                                                  |
| --------------------------------------------- | ------------------------------------------------------ |
| `APPLE_CERTIFICATE`                           | Certificate and private key as a base64-encoded `.p12` |
| `APPLE_CERTIFICATE_PASSWORD`                  | Password of the `.p12`                                 |
| `APPLE_SIGNING_IDENTITY`                      | Certificate name, e.g. `RemoteSync Code Signing`       |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | Notarization credentials (Developer ID only)           |

Local builds sign with `~/.config/remotesync-signing/signing.p12`, with its password in the adjacent `password` file.
To create a self-signed certificate:

```sh
mkdir -p ~/.config/remotesync-signing && cd ~/.config/remotesync-signing && chmod 700 .
openssl req -x509 -newkey rsa:3072 -keyout key.pem -out cert.pem -days 3650 -nodes \
  -subj "/CN=RemoteSync Code Signing" -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" -addext "basicConstraints=critical,CA:false"
head -c 24 /dev/urandom | base64 > password && chmod 600 password key.pem
openssl pkcs12 -export -inkey key.pem -in cert.pem -name "RemoteSync Code Signing" \
  -out signing.p12 -passout file:password
```

The private key must be kept confidential: any binary signed with it under the app's identifier inherits RemoteSync's permissions.
The build fails unless the app in the DMG is fully sealed, signed by the configured identity and, when an Apple ID is configured, notarized and stapled.

## Releases and Updates

The applications and the server are versioned and released independently:

| Tag             | Releases                                                                                       | Tag pattern                           |
| --------------- | ---------------------------------------------------------------------------------------------- | ------------------------------------- |
| `v0.2.0`        | Applications, `remotesync-cli` and `remotesync-host` packages, and library crates on crates.io | `vX.Y.Z`, `vX.Y.Z-preN`               |
| `server-v0.2.0` | `remotesync-server`                                                                            | `server-vX.Y.Z`, `server-vX.Y.Z-preN` |

Any application is compatible with any server of the same protocol major version.
Both are released together only for breaking changes.

**Versions come from the tags.**
The checked-in files (`Cargo.toml`, `server/Cargo.toml`, `src-tauri/tauri.conf.json`) contain `0.0.0`.
No version is edited by hand.
Every build derives its version from the tags (`build-support/commit.rs`, and `scripts/build-version.sh` for builds in `cross`).
The release is the highest tag behind the build's commit.
At a tag, the version is the tag's version.
A build M commits after `v0.1.1` is `0.1.2-dev.M+g<commit>`, with `.dirty` appended for uncommitted changes.
M counts only the commits that changed RemoteSync's files.
In the development repository, release tags are named `remotesync/<tag>` and point to the commits that `git subtree split` creates for the public repository, which are not in the development repository's history.
Such a tag stands for the newest commit whose `remotesync/` folder holds exactly the tagged files, so a commit has the same version in both repositories.
Before the first tag, it is `0.0.1-dev.M+g<commit>`, M counting every commit.
Such versions sort after the preceding release and before the next.
The packages carry the same version.
Debian packages write `~` in place of the first `-` (`0.1.2~dev.M+g<commit>`), which `dpkg` sorts before the release.
For a release, `scripts/version.py` stamps the tag's version into the checked-in files and `Cargo.lock`, as the library crates on crates.io require it.

**Updates.**
The app checks this repository's releases one minute after startup and every six hours, and installs updates in the format it was installed from (`.deb`, `.rpm`, app bundle or installer), after running transfers complete.
*Update* checks again before downloading, so that it installs the latest release.
`remotesync update` reads the same `latest.json` for the `remotesync-cli` and `remotesync-host` installations (`core/src/update/`), and also verifies the signed file name.
Every update file is signed with the project's updater key and bound to its version.
Unsigned files are rejected.
Pre-releases and server releases are never marked as GitHub's latest release, so they are not offered to applications.

**Releases** are made only from signed tags.
The steps are:

1. Verify the tag's GPG signature (in CI, `scripts/verify-tag.sh`, against a key stored in the `release` environment).
2. Verify that HEAD is exactly at the tag, and stamp its version into the source (`scripts/version.py --release`).
3. Sign the update files and generate `latest.json` (`scripts/release-updates.sh`), or for the server, `server.json` (`scripts/release-server.sh`).
4. For application tags, publish the library crates (the forks `remotesync-noq-proto`, `remotesync-noq`, `remotesync-iroh-relay`, `remotesync-iroh` and `remotesync-user-notify` when their versions are not yet on crates.io, `remotesync-net`, `remotesync-coord`, `remotesync-stream`, `remotesync-core`, `remotesync-input` and `remotesync-desktop`) to crates.io (`scripts/publish-crates.py`; rerunning completes a partial publish).

### Repository Setup

In the repository settings:

- Create the environment `release` (*Environments → New environment*), limited to the tags `v*` and `server-v*`, optionally with required reviewers.
- In that environment, define:
  - The secret `TAURI_SIGNING_PRIVATE_KEY` (the updater key, from `npx tauri signer generate -w <file>`), and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if the key is encrypted.
  - The variables `RELEASE_GPG_KEY` (`gpg --armor --export <key ID>`) and `RELEASE_GPG_FINGERPRINT`.
  - The secret `CARGO_REGISTRY_TOKEN`, a crates.io token with the `publish-new` and `publish-update` scopes, restricted to `remotesync-*`.
- Add a tag ruleset (*Rules → Rulesets*) for `v*` and `server-v*` that restricts creation, update and deletion to the maintainer.

Storing an offline copy of the updater key is recommended.
If the key is lost, installed applications cannot be updated.
If it is compromised, a release signed with a new key must be installed manually.

### Release Procedure

The applications are built on the maintainer's computers, by the build scripts above, from the commit of the signed tag.
The update files are signed there, and the release is published with the GitHub command line (`gh release create`).
Pushing a `v*` tag starts no CI job; starting the workflow manually on the tag makes the same release in CI.

The server is released by CI.
Push a signed tag:

```sh
git tag -s server-v0.2.0 -m "RemoteSync server 0.2.0" -m "Release notes."
git push origin server-v0.2.0
```

The version is the tag's, and no file changes.
The tag message becomes the release notes, displayed in the app beside *Update and Restart* and by `remotesync-server update`.

Releases built in CI depend on the integrity of GitHub's runners and the build dependencies.
Releases built locally depend on the build dependencies and the maintainer's computers.

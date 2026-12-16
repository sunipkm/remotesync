# Development

## Layout

RemoteSync is a [Tauri](https://tauri.app) app: a Rust backend and a React + TypeScript
frontend.

| Path | Contents |
|---|---|
| `net/` | Transport: device identity, QUIC/TCP for the local network, iroh across networks, hole punching |
| `coord/` | Coordination protocol: messages, device IDs, capabilities, the client |
| `core/` | The engine: discovery, sync, chat, accounts, tunnels, the CLI |
| `input/` | Platform keyboard and mouse input |
| `desktop/` | Keyboard and mouse sharing, and the Windows console agent |
| `server/` | `remotesync-server`: coordination server and relay |
| `cli/` | `remotesync-cli`: the engine without a window |
| `src-tauri/` | The desktop app |
| `ui/` | The frontend (React, Vite); `ui/src/mock.ts` replaces the backend in a browser |

## Building and testing

Requires Rust and Node.js 20+; on Linux, `scripts/build-linux.sh --deps` installs WebKitGTK and
the other system packages.

```sh
npm ci
npm run tauri dev                    # run with hot reload
cargo test --workspace && npm test   # Rust and frontend tests
node scripts/ui-screenshots.mjs      # screenshots of every screen, against the mock backend
```

The tests include whole-system runs in one process: a server and relay, and devices that sign
in, collaborate, send files and copy chat (`core/tests/account.rs`, `server/tests/e2e.rs`).

## Code rules

- No `unwrap`, `expect`, `panic!`, `unreachable!`, `todo!` or `unimplemented!` outside tests
  (workspace lints in `Cargo.toml`; `clippy.toml` allows them in tests). Errors are returned or
  handled where they occur.
- Mutexes are locked with `Locked::locked()` (`remotesync-net`), which recovers from poisoning.
- Strings that may not be ASCII are cut with `get()`, not byte slicing.
- No `#[non_exhaustive]`: it forces catch-all arms that hide new variants.

CI enforces these with clippy (`-D warnings`) and a check for `#[non_exhaustive]`.

## Protocols

The device-to-device and device-to-server protocols have their own `MAJOR.MINOR` versions,
separate from release versions. A minor version only adds; a major version breaks, and devices
agree on the newest major both speak. Tests pin the wire format. See [PROTOCOL.md](PROTOCOL.md).

## Embedding the engine

A program can embed `remotesync-core` instead of running `remotesync-cli`, for sign-in, the
account's devices, all connection paths and resumable transfers:

```rust
let node = Node::new(home, tokio::runtime::Handle::current())?;
node.start_server().await?;
node.sign_in_with("https://sync.example.org", Some(enroll_key))?;  // once
node.set_transfer_hook(|e| index(e.peer_id, e.received, e.ended_ms));
node.register_service("nasd.ingest/1", Flow::Receive, Who::Own, |c| handle(c.stream));
let s = node.open_service(&nas_id, "nasd.ingest/1", Flow::Send).await?;
```

- **Services** are the host's own protocol over RemoteSync's authenticated connections; the
  name carries its own version.
- `Flow` is the direction of data, checked against both devices' permissions.
- `Who` says whether collaborators' devices may use the service.
- `set_prompt_hook` answers incoming offers without a person.

## Release builds

Each script runs the tests (unless `--skip-tests`) and writes its outputs, with `.sha256`
checksums, to `dist/`.

| Script | Builds |
|---|---|
| `scripts/build-linux.sh [--cli-only] [--deps] [--install]` | The app as `.deb` and `.rpm`, and the `remotesync-cli` binary |
| `scripts/build-cli.sh [--arch aarch64\|x86_64]` | `remotesync-cli` as a `.deb` |
| `scripts/build-server.sh [--arch aarch64\|x86_64] [--no-deb]` | The server as a `.deb` and a binary |
| `scripts/build-macos.sh [--install]` | An Apple-silicon DMG, the update archive, and the `remotesync-cli` binary |
| `scripts\build-windows.ps1 [-Install]` | The NSIS installer, and `remotesync-cli.exe` |

The CLI and server packages are built with `cross` (Docker or Podman) in an image with glibc
2.31, so they run on Debian 12+ and Ubuntu 22.04+. They need `cargo-deb`.

CI (`.github/workflows/ci.yml`) runs only for release tags, or when started by hand from the
Actions tab. It runs fmt, clippy and the same build scripts on every platform.

## macOS signing

Without a certificate, the app is ad-hoc signed. macOS then refuses it on first open (allow it
under *System Settings → Privacy & Security → Open Anyway*), and treats every build as a new
app, so Accessibility and Input Monitoring must be granted again after each update.

A code-signing certificate keeps permissions across builds. A self-signed one works; an Apple
*Developer ID* also allows notarization, so the app opens without a prompt.

| CI secret | Value |
|---|---|
| `APPLE_CERTIFICATE` | The certificate and key as a `.p12`, base64-encoded |
| `APPLE_CERTIFICATE_PASSWORD` | The `.p12` password |
| `APPLE_SIGNING_IDENTITY` | The certificate's name, e.g. `RemoteSync Code Signing` |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | For notarization (Developer ID only) |

Locally, `scripts/build-macos.sh` signs with `~/.config/remotesync-signing/signing.p12` (its
password in `password` beside it). To make a self-signed certificate:

```sh
mkdir -p ~/.config/remotesync-signing && cd ~/.config/remotesync-signing && chmod 700 .
openssl req -x509 -newkey rsa:3072 -keyout key.pem -out cert.pem -days 3650 -nodes \
  -subj "/CN=RemoteSync Code Signing" -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" -addext "basicConstraints=critical,CA:false"
head -c 24 /dev/urandom | base64 > password && chmod 600 password key.pem
openssl pkcs12 -export -inkey key.pem -in cert.pem -name "RemoteSync Code Signing" \
  -out signing.p12 -passout file:password
```

Keep the key private: anything signed with it under the app's identifier gets RemoteSync's
permissions. The build fails if the DMG's app isn't fully sealed, signed by the configured
identity, or (with an Apple ID) notarized and stapled.

## Releases and updates

The apps and the server are released separately:

| Tag | Releases | Version in |
|---|---|---|
| `v1.2.0` | The apps, `remotesync-cli` packages, and the library crates on crates.io | `Cargo.toml`, `src-tauri/tauri.conf.json` |
| `server-v0.4.0` | `remotesync-server` | `server/Cargo.toml` |

Within a protocol major version, any app works with any server, so the two are released
together only for breaking changes.

**Versions between releases** follow `git describe`: M commits after `v0.1.1` is
`0.1.2-dev.M+g<commit>` (`.dirty` with uncommitted changes). It sorts after the release it
follows and before the next (`build-support/commit.rs`).

**Updates.** The app checks this repository's releases at start and every six hours, and
installs updates the way it was installed (`.deb`, `.rpm`, app bundle or installer). It waits
for running transfers. Every update file is signed with the project's updater key, and bound
to its version; the app installs nothing else. Pre-releases and server releases are never
GitHub's "latest", so they reach no app.

**The release jobs** run only for a signed tag. They:

1. verify the tag's GPG signature (`scripts/verify-tag.sh`) against a key held in the
   `release` environment;
2. check the tag against the version in the source;
3. sign the update files and write `latest.json` (`scripts/release-updates.sh`), or for the
   server, `server.json` (`scripts/release-server.sh`);
4. for app tags, publish `remotesync-net`, `remotesync-coord` and `remotesync-core` to
   crates.io (`scripts/publish-crates.py`; re-running finishes a partial publish).

### One-time setup

In the repository's *Settings*:

- *Environments → New environment* `release`, limited to the tags `v*` and `server-v*`.
  Optionally require your approval.
- In that environment:
  - secret `TAURI_SIGNING_PRIVATE_KEY`: the updater key (`npx tauri signer generate -w <file>`),
    and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` if it has one;
  - variables `RELEASE_GPG_KEY` (`gpg --armor --export <key ID>`) and
    `RELEASE_GPG_FINGERPRINT`;
  - secret `CARGO_REGISTRY_TOKEN`: a crates.io token with `publish-new` and
    `publish-update`, limited to `remotesync-*`.
- *Rules → Rulesets*: a tag ruleset for `v*` and `server-v*` that restricts creation, update
  and deletion to you.

Keep an offline copy of the updater key. If it is lost, installed apps can't update; if it
leaks, release with a new key and have everyone reinstall.

### Releasing

Set the version (for the apps: `[workspace.package]` and the `remotesync-*` entries of
`[workspace.dependencies]` in `Cargo.toml`, and `src-tauri/tauri.conf.json`; for the server:
`server/Cargo.toml`), commit, then tag:

```sh
git tag -s v1.2.0 -m "RemoteSync 1.2.0" -m "Release notes."
git push origin v1.2.0

git tag -s server-v0.4.0 -m "RemoteSync server 0.4.0" -m "Release notes."
git push origin server-v0.4.0
```

The tag message becomes the release notes, shown in the app next to *Update and Restart*, or by
`remotesync-server update`.

Releases trust GitHub's runners and the build's dependencies. Signing locally instead (download
the outputs, run `scripts/release-updates.sh` with the key file, upload) avoids that.

# RemoteSync Server

This document is intended for system administrators deploying the RemoteSync coordination and relay server.
It covers installation, authentication, information stored on the server, and administration.

## Overview

`remotesync-server` is a single program that provides the coordination service (sign-in, device registry, presence and introductions) and the relay.
All services hosted by one server are accessible through one hostname, in this document `sync.example.org`.
Devices connect directly to each other when possible.
The relay carries traffic only when no direct path exists.
The server listens on IPv4 and, if available, IPv6.

| Port       | Protocol | Purpose                                              |
| ---------- | -------- | ---------------------------------------------------- |
| 80         | TCP      | Certificate issuance and renewal (Let's Encrypt)     |
| 443        | TCP      | API (WebSocket) and relay, with one certificate      |
| 7842       | UDP      | QUIC address discovery, for NAT traversal            |
| 3478, 3479 | UDP      | Address responder, for more aggressive NAT traversal |

## Requirements

| Item             | Requirement                                                                                                   |
| ---------------- | ------------------------------------------------------------------------------------------------------------- |
| Operating system | Debian 12 or later, or Ubuntu 22.04 or later (x86-64 or aarch64)                                              |
| Resources        | 1 vCPU and 1 GB of memory are sufficient; the server process uses approximately 20 MB                         |
| Network          | A public IPv4 address, and preferably a public IPv6 address, with the ports above reachable from the internet |
| DNS              | A hostname with an A record, and an AAAA record if the server has an IPv6 address                             |
| GitHub           | A GitHub OAuth application, and optionally GitHub organizations to restrict sign-in                           |

> [!NOTE]
> Oracle Cloud's *Always Free* tier is used as the example platform in this document (shape VM.Standard.A1.Flex, Ubuntu 24.04).
> Always Free instances that remain idle for 7 days can be reclaimed by Oracle.
> Upgrading the account to pay-as-you-go is recommended: Always Free resources remain free of charge, and idle reclamation no longer applies.
> The account's budget may be set to a negligible amount.

## Installation

### 1. Virtual Machine

Create the virtual machine with a public IPv4 address.
Assigning a public IPv6 address as well is recommended: devices on IPv6-only networks then reach the server directly.
On Oracle Cloud, enable IPv6 on the virtual cloud network and the subnet, add a route for `::/0` to the internet gateway, and assign an IPv6 address to the instance's network interface.
Confirm that the operating system has configured the address with `ip -6 addr show scope global`.
Enabling automatic security updates is recommended: `sudo apt install unattended-upgrades`.

### 2. DNS and Firewall

1. Create an A record for `sync.example.org` pointing to the server's public IPv4 address.
   If it has an IPv6 address, point an AAAA record to it as well.
   An AAAA record alone is not sufficient: devices on IPv4-only networks could not reach the server.
   If the domain uses Cloudflare as the DNS provider, set the record to *DNS only*: devices must reach the server directly.
2. In the cloud provider's firewall (on Oracle Cloud, the subnet's security list), allow inbound TCP 80 and 443 and UDP 7842, 3478 and 3479 from any address, over IPv4 and IPv6.
   Restricting inbound TCP 22 (SSH) to administrators' addresses is recommended.
   The server-side firewall rules are configured by `setup`.

### 3. GitHub OAuth Application

1. In GitHub, open *Settings → Developer settings → OAuth Apps → New OAuth App*.
   Create the application under the organization if sign-in is to be restricted to its members.
2. Set the homepage URL to `https://sync.example.org` and the authorization callback URL to `https://sync.example.org/v1/oauth/github`.
3. Select **Enable Device Flow**, which allows sign-in from a terminal with a device code (`rss auth login`).
   Without it, terminals sign in only through a browser link, a token or an enrollment key.
4. Generate a client secret.
5. Opt out of user token expiration on the application's page.
   See [Authentication and Access](#authentication-and-access) for the reason.

If the organization restricts third-party OAuth applications, approve the application in the organization's settings.
It is recommended that the organization administrator, who should also be the server administrator, sign in first.
During that first sign-in, they approve the OAuth application for the organization (a one-time step).
After signing in, they make themselves one of the server's Owners with `rsadmin owner <login>` (see [Owners](#owners)).
New users then only have to be added to the GitHub organization and accept the invitation, after which they sign in directly.

### 4. Package Installation and Setup

Download `remotesync-server_<version>_<arch>.deb` from the [releases page](https://github.com/sunipkm/remotesync/releases), or build it with `scripts/build-server.sh` (see [DEVELOPMENT.md](DEVELOPMENT.md#release-builds)).
Then, on the server:

```sh
sudo apt install ./remotesync-server_<version>_arm64.deb
sudo remotesync-server setup
```

> [!NOTE]
> Deploying a server build that has not been signed and tagged is not recommended in production environments.

The package installs the program, the systemd service and certbot, and creates the `remotesync` user and `/etc/remotesync`.
`setup` requests the hostname, an email address for Let's Encrypt, and the GitHub client ID, client secret and organization (optional).
It then:

1. Verifies that the hostname resolves.
2. Opens the required ports in the server-side firewall (if active), for IPv4 and IPv6 (Oracle's Ubuntu images reject all inbound traffic except SSH).
3. Obtains the certificate with certbot, with a hook that copies each renewal to `/etc/remotesync/tls/` and restarts the server.
4. Writes `/etc/remotesync/server.toml` and the GitHub client secret, and starts the service.
5. Opens the administration TUI.

Run `sudo remotesync-server setup` again to change any setting.
Empty secrets keep the saved values.
`/usr/share/doc/remotesync-server/server.example.toml` documents every setting.
The listeners are set to `[::]`, which accepts IPv6 and IPv4.
On a host without IPv6, the server listens on IPv4 only.

| Task      | Command                                                 |
| --------- | ------------------------------------------------------- |
| Upgrade   | `sudo apt install ./remotesync-server_<new>_<arch>.deb` |
| Uninstall | `sudo apt purge remotesync-server`                      |

Uninstalling removes the configuration.
The database in `/var/lib/remotesync` is retained.

The service runs as the `remotesync` user in a sandbox.
The sandbox provides a read-only file system and no access to home directories, and grants only the capability to bind port 443.

### 5. Verification

```sh
curl https://sync.example.org/healthz                                     # ok
curl -s -o /dev/null -w "%{http_code}\n" https://sync.example.org/ping    # 200 (relay)
journalctl -u remotesync-server -f
```

Sign in from the app with the server address `https://sync.example.org`, or with `remotesync login https://sync.example.org`.
The server log then records `sign-in: @<login>` and `online: <device>`.

`https://sync.example.org/` is the server's public page.
It describes RemoteSync, its capabilities, and links to the latest release and the installation script (`curl -fsSL https://sync.example.org/install | sh`).
Downloads are served from the GitHub repository set in `releases` (default `sunipkm/remotesync`; `""` disables downloads).
The server does not host any files.

## Authentication and Access

Users are identified by their GitHub accounts, through GitHub OAuth.
Headless devices may also sign in with a GitHub device code or a GitHub token.
An enrollment key created on one of the user's devices enrolls a managed device.
The server rejects an enrollment key from the app.
Devices signed in with a device code or a token require approval on an existing device of the account.

Without an organization, any GitHub user may sign in.
Restricting sign-in to one or more [GitHub organizations](https://docs.github.com/en/organizations) is recommended.

The server's organizations are records in its database, managed with `org`:

```sh
remotesync-server org add my-lab           # its members may sign in, at once
remotesync-server org list                 # each organization, with the accounts recorded as its members
remotesync-server org check my-lab         # finds its members among the accounts here again, now
remotesync-server org remove my-lab --yes  # signs out its members who have no other organization here
```

`org add` looks the organization up on GitHub, and records it by its numeric ID, which renaming the organization does not change.
It then checks the accounts already on the server, so that its members see it in their apps at once.
`org check` repeats that check without waiting for the periodic one, keeping the organization's token, roles and settings: after its owners approve the OAuth application for it, or after people join or leave it on GitHub.
GitHub hides membership of an organization that restricts third-party OAuth applications until its owners approve the application; the server's log then shows GitHub's answer.
The organization in `[github] org`, from earlier versions, is added when the server starts; while GitHub cannot be reached, it limits sign-in by its login, and the lookup is repeated every 10 minutes.

With organizations on the server:

- Only active members of at least one of them may sign in.
- Membership of each is verified at every sign-in and again every 6 hours, and recorded with the member's role (owners are GitHub's `admin` role).
- When a member leaves one organization, its record goes; when no membership is left, all sessions of their devices end.
- A verification of one organization that fails (GitHub unreachable) leaves its record as it was.
- Removing an organization signs out the accounts left without any membership; removing the last one lets any GitHub user sign in.
- Adding the first organization to a server that had none limits sign-in from then on; accounts that signed in before have no token to verify, so revoke those that should not stay (`revoke LOGIN`), and they sign in again.

Members of an organization find each other in the app, in a directory of the organization's accounts that have signed in, with their logins and names.
They do not learn which other organizations an account belongs to.
Members of different organizations do not become collaborators, except with the server's Owners.

Each organization has Admins and Inviters:

- Its owners on GitHub, and the server's Owners, are its Admins.
  Admins change its settings and appoint Admins and Inviters, in the app.
- The server's administrator also appoints them: `rsadmin org role <org> <login> admin|inviter|none`.
- `rsadmin org list` shows each organization's Admins and Inviters, and the TUI's *Organizations* tab shows them for the selected organization.

**Inviting members from the app.**
With a token for an organization, the server invites people to it on GitHub when its members ask:

```sh
rsadmin org token my-lab            # reads the token from the standard input
rsadmin org token my-lab --remove
```

The token must be a fine-grained personal access token of one of the organization's owners, with the organization's *Members* permission (write) and nothing else.
The server checks with GitHub that its owner is an active owner of the organization before keeping it, in its database.
The organization may have to allow fine-grained tokens, or approve this one.
The invitation then comes from the token's owner in GitHub's audit log; the server's log records who asked and who approved.

An organization's *Invitations* setting is *Vetted* (the default) or *Open*.
In a vetted organization, a member's invitation waits for one of its Admins or Inviters to approve it, and the server's Owners decide when it has none.
On a paid GitHub plan, each member is a paid seat, which is the reason for vetting.

On a server without organizations, an invitation by login to someone who has not signed in is checked on GitHub, and the server keeps it for that user's first sign-in.
The lookup uses a token kept with `sudo remotesync-server github-token`, which reads the token from the standard input and checks it with GitHub.
A fine-grained personal access token with no permissions is sufficient.
Without one, GitHub allows 60 lookups an hour from the server's address.

The server stores each account's GitHub token (scope `read:org` only) to verify membership.
If the OAuth application issues expiring tokens (8 hours, with a refresh token), the server renews them.
If GitHub rejects a token that cannot be renewed, membership cannot be verified, and the account's sessions end with a request to sign in again.
Disabling token expiration on the OAuth application avoids such interruptions, and is recommended.
If GitHub is unreachable, no session ends.
The verification is retried every 30 minutes.
The log records each verification, renewal and rejection.

## Data Stored and Collected

The server stores only the data required for its operation.
Files, messages and device private keys never reach it: all traffic between devices is end-to-end encrypted, including through the relay.

| Location                                   | Contents                                                                                                                                                                                                                                    |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Database (`/var/lib/remotesync/server.db`) | Accounts (GitHub login and ID); devices (name, platform, public key, certificate, last seen, capabilities); hashes of session tokens and enrollment keys; collaborations, blocks and bans; the capability signing key; aggregate statistics |
| Database, with an organization set         | Each account's GitHub token (scope `read:org`), with its refresh token if it expires                                                                                                                                                        |
| Memory only                                | IP addresses and network endpoints of connected devices, used for introductions and shown in the administration TUI                                                                                                                         |
| Log (systemd journal)                      | Sign-ins (GitHub login), devices coming online (name), sleep and wake, approvals, enrollment key use, and administrative actions                                                                                                            |
| Statistics                                 | Hourly totals for 90 days: relay traffic, connections, sign-ins, introductions, peak devices online, and system load. No account, device or address is recorded.                                                                            |

The server does not record client IP addresses in the database or the log.
Log retention follows the system's journald configuration.

GitHub receives the OAuth sign-ins and the membership verifications.
The apps load users' profile pictures directly from GitHub.

## Administration

Administrative commands run as the service user, or as root:

```sh
alias rsadmin='sudo -u remotesync remotesync-server'
```

| Command                                                                        | Effect                                                                                                 |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ |
| `rsadmin tui`                                                                  | Open the administration TUI: account and device management, connections, log, statistics               |
| `rsadmin accounts`                                                             | List accounts                                                                                          |
| `rsadmin devices <login>`                                                      | List an account's devices, with how each signed in: user or managed, "(assumed)" when not recorded     |
| `rsadmin device managed <id>`, `user <id>`                                     | Record how a device signed in, for a device registered before this was recorded                        |
| `rsadmin revoke <login>`                                                       | End all sessions of an account                                                                         |
| `rsadmin delete-account <login>`                                               | Delete an account with its devices, keys and collaborations                                            |
| `rsadmin ban <login>`                                                          | Delete an account and reject future sign-ins                                                           |
| `rsadmin unban <login\|id>`                                                    | Lift a ban                                                                                             |
| `rsadmin bans`                                                                 | List banned accounts                                                                                   |
| `rsadmin owner <login> [--remove]`                                             | Make an account one of the server's Owners                                                             |
| `rsadmin service <name>`                                                       | Create a service account                                                                               |
| `rsadmin key create <account> --name <name> [--hours N] [--role R] [--manage]` | Create an enrollment key                                                                               |
| `rsadmin key list <account>`                                                   | List enrollment keys                                                                                   |
| `rsadmin key revoke <account> <fingerprint or name>`                           | Revoke an enrollment key                                                                               |
| `rsadmin rotate-caps-key`                                                      | Replace the capability signing key                                                                     |
| `rsadmin backup [--keep N]`                                                    | Copy the database                                                                                      |
| `rsadmin stats [--json]`                                                       | Show aggregate statistics                                                                              |
| `sudo remotesync-server github-token [--remove]`                               | Keep a GitHub token for looking up invited people who have not signed in                               |
| `sudo remotesync-server update [--check] [--yes]`                              | Install the latest server release                                                                      |

While the server runs, commands are executed by the server through its administration socket, and take effect immediately: affected devices are signed out, their connections close, and the relay rejects them.
When the server is stopped, commands open the database directly.

### Administration TUI

`rsadmin tui` connects to the running server through `/run/remotesync/admin.sock`, which only the service user and root can open.
It is not reachable from the network (UNIX-domain socket).
Over SSH: `ssh <server> -t sudo -u remotesync remotesync-server tui`.

| Key     | Action                                                                        |
| ------- | ----------------------------------------------------------------------------- |
| `Tab`   | Switch between accounts, connections, log, statistics, bans and organizations |
| `Enter` | Show an account's devices                                                     |
| `r`     | Sign an account out                                                           |
| `D`     | Delete an account                                                             |
| `b`     | Ban an account                                                                |
| `u`     | Lift a ban                                                                    |
| `o`     | Make an account one of the server's Owners, or no longer                        |
| `x`     | Remove a device, or an organization                                           |
| `n`     | Add an organization, by its GitHub login                                      |
| `c`     | Check an organization's members on GitHub again                               |
| `q`     | Quit; the server continues running                                            |

Destructive actions require confirmation with `y`.

### Removing Access

`revoke` and `delete-account` do not prevent the user from signing in again.
To exclude a user permanently, use `ban`: the account is deleted, associated devices are disconnected, and sign-in is rejected by GitHub ID, which is unaffected by renaming.
On a server restricted to organizations, removing the user from all of them has the same effect at the next membership verification: hourly for accounts not verified within 6 hours, or when one of their devices reconnects.
A single device is removed from one of the account's other devices.

### Owners

Making the people who operate the server its Owners (`owner`, or `o` in the TUI) identifies them to all users.
The apps display an *admin* badge beside their names and list them under *Settings → Account → Server Owners*.
The `remotesync account` command lists them on the command line.
Owners cannot be blocked, and making an account an Owner lifts existing blocks against it.
Any user may invite an Owner as a collaborator, and an Owner may invite anyone signed in.
An Owner is an Admin of every organization ([Authentication and Access](#authentication-and-access)).
Owners may also edit the capabilities of any managed device and transfer it to their account, under *Settings → Managed Devices* in the app.
Service accounts cannot be Owners.
`tag-admin`, the command's earlier name, remains an alias.

### Service Accounts and Keys

Machines that belong to no single person, such as instruments or storage systems, may sign in to a service account.
A service account has no GitHub login.
Its devices sign in only with enrollment keys created by the server administrator.
Its devices cannot create keys themselves, except a manager, which creates keys for its fleet ([CAPABILITIES.md](CAPABILITIES.md#managers-and-fleets)).
Its devices belong to the same account, and reach each other through the server from any site.

```sh
rsadmin service nasd
rsadmin key create nasd --name lab-nas01 --role receiver --manage --hours 0
rsadmin key create nasd --name spectrometer-1 --role sender
```

`key create` prints the key once.
The server stores only its hash.
On the device, run `remotesync login https://sync.example.org --key rsk_…`, then start the service with `sudo systemctl enable --now remotesync@$USER`.

| Option    | Meaning                                                                                                                        |
| --------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `--name`  | Name of the key, unique among the account's keys (at least 6 characters)                                                       |
| `--hours` | Validity of the unused key, in hours (default 24; `0`: until used or revoked)                                                  |
| `--role`  | Capability preset: `sender` (send only), `receiver` (receive only) or `both` (default); see [CAPABILITIES.md](CAPABILITIES.md) |
| `--manage` | The device manages a fleet: adds Manage and Stream In to the preset, as for a NASd system that enrolls its instruments          |

`<account>` is a GitHub login, a service account's name, or an account ID (as listed by `accounts`).
If a GitHub login equals a service account's name, use the ID.
Keys may also be created for a person's account.
They then appear in that person's settings.
A service account holds up to `devices_per_service` devices (default 1000).
A person's account holds up to `devices_per_account` (default 32).
`delete-account <name>` removes a service account and its devices.

### Capability Signing Key (CSK)

The server signs the capabilities of managed devices with an Ed25519 key stored in the database.
Devices pin this key at first sign-in, and the server proves on every connection that it holds it.
The CSK therefore also identifies the server: a device rejects a server that cannot prove it holds the pinned key, even one with a valid certificate for the same domain.
`rsadmin rotate-caps-key` replaces the CSK.
The previous key signs the new CSK, so devices accept it, and the server uses it from its next restart.

> [!NOTE]
> If the database is lost, the new key is signed by no previous key.
> Every device then rejects the server until its user signs out and signs in again.

### Updates

The server is released independently of the apps, under `server-v*` tags.
It checks the configured repository daily for a newer server release.
The administration TUI and the log report one when available.
`sudo remotesync-server update` downloads the package for the server's architecture, verifies its signature with the project's updater key (built into the server) for the announced version, asks for confirmation, and installs it.
The service then restarts and devices reconnect.
`--check` reports availability only.
`--yes` skips the confirmation.

Any app is compatible with any server of the same protocol major version.
When a release changes the major version, update the server first.

### Statistics

The server records aggregate statistics for administrators only (`stats` and the TUI *Stats* tab).
They are not published on its web pages.
They comprise relay traffic in bytes and packets, dropped packets, connections, sign-ins, introductions, enrollment-key sign-ins, peak devices online and on the relay, and system load, memory and disk use.
They are stored as hourly totals for 90 days, and contain no accounts, device keys or addresses.
`stats` reads them also while the server is stopped.

### Backups

The database is one [redb](https://www.redb.org) file, `/var/lib/remotesync/server.db`, with mode 0600.
The configuration and certificates are recreated by `setup` and certbot.
If the database is lost, every device must sign out and sign in again, and collaborators must be added again.
Devices that already know each other continue to connect on the local network.
The database contains the CSK, which identifies the server to devices.
Backups must be protected accordingly.

`rsadmin backup` copies the database, while the server runs, to `/var/lib/remotesync/backups/server-<UTC time>.redb`.
`--keep N` deletes all but the newest N copies.
A systemd timer creates a backup monthly and keeps 12 (`systemctl list-timers remotesync-server-backup`).
Upgrading the package creates a backup first, before the new version is installed.
If that backup fails, the upgrade stops and nothing is changed; `REMOTESYNC_SKIP_BACKUP=1` upgrades without one.
The timer keeps the newest 12 copies in the folder, upgrade backups included.

> [!NOTE]
> Backups contain the same secrets as the database, including GitHub tokens.
> Copying them to separate, access-controlled storage is recommended.

To restore a backup:

```sh
sudo systemctl stop remotesync-server
sudo install -m 600 -o remotesync -g remotesync \
    /var/lib/remotesync/backups/server-<UTC time>.redb /var/lib/remotesync/server.db
sudo systemctl start remotesync-server
```

> [!NOTE]
> Sessions ended after the backup was made are valid again after a restore.
> Run `revoke` again for any account that must remain signed out.

## Hardening Checklist

Use the following checklist to ensure the RemoteSync deployment is secure and robust:

- [ ] Inbound traffic is limited to TCP 80 and 443, UDP 7842, 3478 and 3479, and SSH from administrators' addresses, over both IPv4 and IPv6.
- [ ] The server's organizations (`org list`) are the ones it serves, and the OAuth application is approved in each that restricts third-party applications.
- [ ] Token expiration is disabled on the OAuth application.
- [ ] Secret files are `0640 root:remotesync` and the database is `0600` (set by the package and `setup`).
- [ ] Certificate renewal succeeds: `sudo certbot renew --dry-run`.
- [ ] `client_rate` matches the bandwidth available to the server.
- [ ] Unattended upgrades are enabled, and the server package is updated with each release.
- [ ] Backups are copied off the server.

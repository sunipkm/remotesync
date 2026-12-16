# Running the RemoteSync server

`remotesync-server` is the coordination server and the relay in one program. It runs on a
small Linux VM with a public IPv4 address, such as Oracle Cloud's *Always Free* Ampere A1.
Everything uses one hostname, here `sync.example.org`:

```
devices ── HTTPS :443 ──► VM   API: sign-in, presence, introductions (WebSocket)
                               relay at /relay (only when there's no direct path)
devices ── UDP :7842 ───► VM   QUIC address discovery (hole punching)
devices ── UDP :3478, :3479 ► VM   address responder (RemoteSync's own punched paths)
devices ◄── direct, hole-punched QUIC ──► devices
```

The API and the relay share port 443 and a Let's Encrypt certificate, which certbot renews
over port 80.

## 1. The VM

In Oracle Cloud, create an instance with the shape **VM.Standard.A1.Flex** (for example
2 OCPU, 12 GB RAM) and the image **Ubuntu 24.04** (22.04 works too). Give it a public IPv4
address. Keep it updated: `sudo apt install unattended-upgrades`.

Always Free instances that sit idle (low CPU, network and memory use over 7 days) can be
reclaimed by Oracle. A RemoteSync server is light. If that happens, upgrade the account to
pay-as-you-go: Always Free resources stay free, and idle reclamation no longer applies.

## 2. Before setup

1. **DNS.** An A record for `sync.example.org` pointing at the VM's public IP. If the domain is
   on Cloudflare, set it to *DNS only* (grey cloud): devices must reach the VM itself.
2. **Cloud firewall.** In the subnet's security list (Oracle) allow inbound:
   TCP 22 from your own address (SSH); TCP 80 and 443 and UDP 7842, 3478 and 3479 from anywhere.
   (The VM's own iptables rules are opened by setup.)
3. **GitHub OAuth app.** GitHub → *Settings → Developer settings → OAuth Apps → New OAuth App*
   (create it under the organisation if you'll limit sign-in to it):
   - Homepage URL: `https://sync.example.org`
   - Authorization callback URL: `https://sync.example.org/v1/oauth/github`

   Then generate a client secret. To limit sign-in to an organisation, setup asks for it; if
   the organisation restricts third-party OAuth apps, approve this app in its settings.
   Also tick **Enable Device Flow**, so people can sign in from a terminal with a code
   (`rss auth login`); without it, only the browser link, tokens and enrollment keys work.

## 3. Install and set up

Download `remotesync-server_<version>_arm64.deb` from a release, or build it with
`scripts/build-server.sh` (see [DEVELOPMENT.md](DEVELOPMENT.md#release-builds)), copy it to the VM, then:

```sh
sudo apt install ./remotesync-server_0.1.1-1_arm64.deb
sudo remotesync-server setup
```

The package installs the program, the systemd service and certbot, and creates the
`remotesync` user and `/etc/remotesync`. `setup` asks for the hostname, an email for Let's
Encrypt, and the GitHub client ID, secret and organisation (optional). Then it:

- checks that the hostname resolves;
- opens TCP 80 and 443 and UDP 7842, 3478 and 3479 in the VM's own firewall, if it has one (Oracle's Ubuntu
  images reject everything but SSH);
- gets the certificate with certbot, with a hook that copies each renewal to
  `/etc/remotesync/tls/` and restarts the server;
- writes `/etc/remotesync/server.toml` and the GitHub secret, then starts the service;
- opens the admin screen.

Run `sudo remotesync-server setup` again to change any of it (empty secrets keep the saved
ones). Upgrades: `sudo apt install ./remotesync-server_<new>_arm64.deb` restarts the service.
`sudo apt purge remotesync-server` removes the configuration; the database in
`/var/lib/remotesync` stays.

With an organisation set, only its active members can sign in. Membership is checked at every
sign-in and again every 6 hours; when someone leaves, all their devices' sessions end.

If the OAuth app issues expiring tokens (8 hours, with a refresh token), the server renews them
as they expire. We recommend turning expiry off anyway: on the app's page under *Developer
settings → OAuth Apps*, opt out of user token expiration. If GitHub rejects a stored token
(revoked, or expired and not renewable), membership can't be confirmed, so the sessions end
too, with "sign in again" (not "no longer allowed"); signing in again restores access. If
GitHub can't be reached, nothing ends; the check is tried again every 30 minutes. The log shows
each confirmation, renewal and rejection.

The service runs as the `remotesync` user, sandboxed: a read-only system, no home directories,
and only the capability to bind port 443. The database `/var/lib/remotesync/server.db`
(mode 0600) holds accounts, device keys and certificates, contacts, and hashes of session tokens
and enrollment keys. With an organisation configured, it also holds each account's GitHub token
(scope `read:org` only, with its refresh token if it expires), for the membership re-check.

## 4. Check it

```sh
curl https://sync.example.org/healthz                      # ok
curl -s -o /dev/null -w "%{http_code}\n" https://sync.example.org/ping   # 200 (relay)
journalctl -u remotesync-server -f
```

`https://sync.example.org/` is the server's page for people: what RemoteSync is, who can sign
in, downloads of the latest release, and the one-line installer (`curl -fsSL
https://sync.example.org/install | sh`, or with `wget -qO-`). Downloads come from the GitHub
repository in `releases` (default `sunipkm/remotesync`; a fork sets its own, `""` for none),
linked through `/download/<macos|windows|deb|rpm>`; the server stores no files.

Then sign in from the app (server `https://sync.example.org`), or with
`remotesync login https://sync.example.org`. The server log shows `sign-in: @you` and
`online: <device>`. A device's log shows its path to each peer (`connection to …: direct …`).

**Behind a proxy instead.** To put the API behind a reverse proxy or tunnel, edit
`server.toml`: `listen = "127.0.0.1:8080"` without `cert`/`key`, and `behind_cloudflare = true`
for a Cloudflare Tunnel (client addresses from `CF-Connecting-IP`, trusted only from loopback).
The relay must stay directly reachable. `/usr/share/doc/remotesync-server/server.example.toml`
explains every setting.

## Administration

Run the admin commands as the service's user (or root):

```sh
alias rsadmin='sudo -u remotesync remotesync-server'
rsadmin tui                     # live screen: accounts, devices, connections, log, stats
rsadmin accounts
rsadmin devices <login>
rsadmin revoke <login>          # end all sessions: its devices must sign in again
rsadmin delete-account <login>  # the account, its devices, keys and contacts
rsadmin ban <login>             # delete-account, and refuse it from now on
rsadmin unban <login|id>        # let it sign in again
rsadmin bans                    # banned accounts
rsadmin tag-admin <login> [--remove]  # show @login as an admin in the apps
rsadmin backup [--keep N]       # copy the database now (see Backups)
rsadmin stats [--json]          # traffic, connections and load: totals
rsadmin service <name>          # a service account (machines; no GitHub)
rsadmin key create <account> --name <name> [--hours N] [--role sender|receiver|both]
rsadmin key list <account>
rsadmin key revoke <account> <fingerprint or name>
sudo remotesync-server update   # install the latest release (--check: only look)
```

While the server runs, these commands go through it (its admin socket), so `revoke` and
`delete-account` act at once: the account's devices are told they were signed out, their
connections close and the relay drops them, then refuses them because their session is gone.
When the server is stopped, they open the database directly instead (only one process can have
it open at a time).

**The screen** (`tui`) attaches to the running server through `/run/remotesync/admin.sock`,
which only the service's user and root can open; it isn't reachable from the network. Over SSH:
`ssh vm -t sudo -u remotesync remotesync-server tui`. `Tab` switches between accounts, live
connections and the log; `Enter` shows an account's devices. `r` signs an account out, `D`
deletes it, `b` bans it, `a` tags it as an admin (or takes the tag off), `x` removes a
device, each after a `y`. The *Bans* tab lists banned
accounts; `u` lifts a ban. They act at once. `q` quits; the server keeps running.

**Admin tags.** Tag the people who run the server (`a` in the screen, or `tag-admin`). The
apps then show an *admin* badge next to their names, list them under *Settings → Account →
Server Admins* with a button to add them as a collaborator, and the CLI shows them in
`remotesync account`. So everyone on the server knows whom to reach out to. Admins can't be
blocked, and tagging someone lifts any blocks against them. Service accounts can't be tagged:
admins are people.

`revoke` and `delete-account` don't stop the user from signing in again. To keep someone
out, **ban** them: the account is deleted with its devices, keys and contacts, its devices are
cut off at once, and signing in again is refused, by GitHub ID, so renaming doesn't get
around it. On a server limited to an organisation, removing them from the organisation also
works: sign-in is refused at once, and their sessions end when the server next re-checks
membership. That happens hourly for accounts not checked in 6 hours, and within the hour when
one of their devices reconnects. To cut off a single device, remove it from one of the
account's own devices.

### Service accounts and keys

Instruments, a NAS or other machines that belong to no one can sign in to a **service
account** instead of a person's. It has no GitHub login and no browser sign-in; its devices
sign in only with enrollment keys you make here, and they can't make keys themselves. They're
each other's own devices, so they find and reach each other through this server and its relay,
from any site.

```sh
rsadmin service nasd
rsadmin key create nasd --name lab-nas01 --role receiver --hours 0
rsadmin key create nasd --name spectrometer-1 --role sender
```

`key create` prints the key once (only its hash is kept), with the command to run on the
device: `remotesync-cli login <server> --key rsk_…`, then `remotesync-cli daemon` (for example
as a systemd service). `--hours` is how long the key can be used (default 24; 0: until used or
revoked). `--role` limits what the device may do with files: a `sender` gives files out and takes
none in, a `receiver` takes files in and gives none out (see [cli-devices.md](cli-devices.md)). Its devices
keep to the role, and the other devices refuse what it rules out.

`<account>` is a login, a service account's name or an account ID (shown by `accounts`). If a
GitHub user has the same login as a service account, give the ID. You can also make keys for a
person's account; they're listed in that person's Settings like their own. A service account
holds up to `devices_per_service` devices (default 1000; people's accounts: `devices_per_account`,
32). To remove a service account with its devices: `delete-account <name>`.

**Updates.** The server is released on its own (`server-v*` tags, its own version; the apps
have theirs). It checks the `releases` repository's list of releases daily for the newest
`server-v*` one; the screen's top line and the log say when there's a newer one. `sudo remotesync-server update`
downloads that release's package for this machine (x86-64 or aarch64), checks it's signed with
the project's updater key for the version announced (the key is built into the server, the same
as the apps'), asks, and installs it; the service restarts with it and devices reconnect.
`--check` only says whether there's one; `--yes` doesn't ask. Within a protocol major version any
app works with any server, so server updates don't wait for app updates; when a release changes
the major version, update the server first.

**Statistics.** The server counts, for its admin only (the screen's *Stats* tab and `stats`;
nothing on its web pages): bytes and packets the relay carried, packets it dropped, connections,
sign-ins, introductions, enrollment-key sign-ins, peak devices online and on the relay, and the
machine's load, memory and disk. Totals only, never who: no accounts, device keys or addresses.
They're kept as hourly totals for 90 days in the database; `stats` reads them even while the
server is stopped.

**Backups.** The database is one file, `/var/lib/remotesync/server.db` ([redb](https://www.redb.org),
pure Rust; mode 0600). It holds the accounts (with each one's GitHub token when an organisation is
configured), which devices belong to whom, sign-in sessions (as hashes) and who collaborates with
whom. Files, chats and keys never reach the server, and the config and certificates are
recreated by `setup` and certbot. If the database is lost, every device signs in again and
collaborators add each other again; meanwhile devices that already know each other keep working
on the LAN.

`sudo -u remotesync remotesync-server backup` copies it, as it is at that moment, to
`/var/lib/remotesync/backups/server-<UTC time>.redb` while the server keeps running (add
`--keep N` to delete all but the newest N). A timer does this monthly, keeping 12:
`systemctl list-timers remotesync-server-backup`. Backups hold the same secrets as the database,
so copy them off the machine somewhere private. To restore one:

```sh
sudo systemctl stop remotesync-server
sudo install -m 600 -o remotesync -g remotesync \
    /var/lib/remotesync/backups/server-….redb /var/lib/remotesync/server.db
sudo systemctl start remotesync-server
```

Sessions ended after that backup come back with it; run `revoke` again for anyone you'd cut off.

## Hardening checklist

- [ ] Ingress open only for TCP 80 and 443 and UDP 7842, 3478 and 3479 (and SSH from your address).
- [ ] `[github] org` set, if the server is for one organisation; OAuth app approved there.
- [ ] Secret files `0640 root:remotesync`; database `0600` (setup and the package do this).
- [ ] Certificate renewing: `sudo certbot renew --dry-run`.
- [ ] `client_rate` set to what the VM's bandwidth allows.
- [ ] Unattended upgrades on; server package updated with releases.

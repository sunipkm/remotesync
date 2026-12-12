# Running the RemoteSync server

This guide sets up `remotesync-server` on an Oracle Cloud *Always Free* Ampere A1 VM
(Linux, aarch64). The sign-in API sits behind a Cloudflare Tunnel; the relay and QUIC
address discovery listen on the VM's own public address.

```
devices ── HTTPS (WebSocket) ──► Cloudflare ── tunnel ──► 127.0.0.1:8080  API (sign-in, presence, introductions)
devices ── HTTPS :443 ─────────────────────────────────►  VM public IP    relay (only when no direct path)
devices ── UDP :7842 ──────────────────────────────────►  VM public IP    QUIC address discovery (hole punching)
devices ◄────────────── direct, hole-punched QUIC ─────────────────────► devices
```

**Why the relay isn't behind the tunnel.** A Cloudflare Tunnel carries HTTP and WebSocket
only, never UDP, so it can't carry address discovery. Devices find address discovery at the
relay's hostname, so that hostname must resolve to the VM. Keeping relayed file data out of
Cloudflare also avoids its limits on proxying large non-HTML content, and saves a hop.

You need:

- a domain on Cloudflare, with two names:
  - `sync.example.org` for the API: proxied, through the tunnel;
  - `relay.example.org` for the relay: *DNS only* (grey cloud), an A record pointing at the VM.
- a GitHub account (and, to limit sign-in, an organisation you administer).

## 1. The VM

1. In Oracle Cloud, create an instance with the shape **VM.Standard.A1.Flex** (for example
   2 OCPU, 12 GB RAM) and the image **Ubuntu 24.04**. Give it a public IPv4 address.
2. **Ingress rules.** In its subnet's security list (or a network security group), allow:
   - TCP 22 from your own address only (SSH);
   - TCP 443 from anywhere (relay);
   - UDP 7842 from anywhere (address discovery).

   Nothing else is needed: the API is reached through the tunnel, which connects outward.
3. **Host firewall.** Oracle's Ubuntu images also have iptables rules that reject everything
   but SSH. Open the same two ports there:

   ```sh
   sudo iptables -I INPUT 6 -p tcp --dport 443 -m state --state NEW -j ACCEPT
   sudo iptables -I INPUT 6 -p udp --dport 7842 -j ACCEPT
   sudo netfilter-persistent save
   ```
4. Keep it updated: `sudo apt install unattended-upgrades`.

Always Free instances that sit idle (low CPU, network and memory use over 7 days) can be
reclaimed by Oracle. A RemoteSync server is light. If that happens, upgrade the account to
pay-as-you-go: Always Free resources stay free, and idle reclamation no longer applies.

## 2. The binary and a user

Build it with `scripts/build-server.sh` (on any Linux machine: it cross-compiles for aarch64
with `cross`, which needs Docker or Podman), or download it from a release. Copy
`dist/remotesync-server-linux-aarch64` and its `.sha256` to the VM, check it with
`sha256sum -c remotesync-server-linux-aarch64.sha256`, then:

```sh
sudo install -m 0755 remotesync-server-linux-aarch64 /usr/local/bin/remotesync-server
sudo useradd --system --home /var/lib/remotesync --shell /usr/sbin/nologin remotesync
sudo install -d -m 0750 -o root -g remotesync /etc/remotesync
```

## 3. GitHub sign-in

1. GitHub → *Settings → Developer settings → OAuth Apps → New OAuth App* (create it under the
   organisation if you'll limit sign-in to it):
   - Homepage URL: `https://sync.example.org`
   - Authorization callback URL: `https://sync.example.org/v1/oauth/github`
2. Generate a client secret, and store it readable by the service only:

   ```sh
   sudo sh -c 'umask 027; cat > /etc/remotesync/github-client-secret' # paste, Enter, Ctrl-D
   sudo chgrp remotesync /etc/remotesync/github-client-secret
   ```
3. **Organisation only.** Set `[github] org = "<org>"` in the config. The app then asks for the
   `read:org` scope and admits only active members. If the organisation restricts third-party
   OAuth apps, approve this app in the organisation's settings, or no one can sign in.
   Membership is checked at every sign-in and re-checked every 6 hours; when someone leaves,
   all their devices' sessions end.

## 4. The relay certificate

The relay needs a certificate for `relay.example.org`. With the record set to *DNS only*, use
certbot's Cloudflare DNS plugin, so no port 80 is needed:

```sh
sudo apt install certbot python3-certbot-dns-cloudflare
# A Cloudflare API token limited to Zone:DNS:Edit for this zone:
sudo sh -c 'umask 077; echo "dns_cloudflare_api_token = <TOKEN>" > /etc/letsencrypt/cloudflare.ini'
sudo install -m 0755 packaging/server/certbot-deploy-hook.sh /etc/letsencrypt/renewal-hooks/deploy/remotesync.sh
sudo certbot certonly --dns-cloudflare --dns-cloudflare-credentials /etc/letsencrypt/cloudflare.ini \
  -d relay.example.org
sudo RENEWED_LINEAGE=/etc/letsencrypt/live/relay.example.org \
  /etc/letsencrypt/renewal-hooks/deploy/remotesync.sh   # first copy (restarts the server later)
```

The hook copies renewed certificates to `/etc/remotesync/tls/` and restarts the server, which
reads them at start-up.

## 5. Configuration

```sh
sudo install -m 0640 -g remotesync packaging/server/server.example.toml /etc/remotesync/server.toml
sudoedit /etc/remotesync/server.toml
```

Set `public_url`, `[github]` and `[relay] url`. The example file explains every setting.
Keep `listen = "127.0.0.1:8080"` and `behind_cloudflare = true`: the API is then reachable only
through the tunnel, and rate limits apply per real client address (`CF-Connecting-IP`, trusted
only on connections from loopback).

## 6. The service

```sh
sudo install -m 0644 packaging/server/remotesync-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now remotesync-server
journalctl -u remotesync-server -f
```

The unit runs as the `remotesync` user, sandboxed: a read-only system, no home directories,
and only the capability to bind port 443. The database is `/var/lib/remotesync/server.db`
(mode 0600). It holds accounts, device keys and certificates, contacts, and hashes of session
tokens and enrollment keys. With an organisation configured, it also holds each account's
GitHub token (scope `read:org` only), for the membership re-check.

## 7. The tunnel

```sh
# Install cloudflared (https://pkg.cloudflare.com), then:
cloudflared tunnel login
cloudflared tunnel create remotesync
cloudflared tunnel route dns remotesync sync.example.org
sudo install -d /etc/cloudflared
sudo cp ~/.cloudflared/<TUNNEL-UUID>.json /etc/cloudflared/
sudo cp packaging/server/cloudflared-config.example.yml /etc/cloudflared/config.yml   # fill in the UUID and hostname
sudo cloudflared service install
```

Don't put Cloudflare Access in front of `sync.example.org`: devices and the GitHub callback
must reach it without an interactive login. Bots and abuse are handled by the server's own
limits (`[limits]`) and by GitHub sign-in.

## 8. Check it

```sh
curl https://sync.example.org/healthz                       # ok
curl -sI https://relay.example.org/ping | head -1           # HTTP/1.1 200 OK
```

Then sign in from the app (*Settings → Account*, server `https://sync.example.org`), or with
`remotesync login https://sync.example.org`. The server log shows `sign-in: @you` and
`online: <device>`. A device's log shows its path to each peer (`connection to …: direct …`).

## Administration

Run the admin commands as the service's user, so the database files keep their owner:

```sh
alias rsadmin='sudo -u remotesync remotesync-server -c /etc/remotesync/server.toml'
rsadmin tui                     # live screen: accounts, devices, connections, log
rsadmin accounts
rsadmin devices <login>
rsadmin revoke <login>          # end all sessions: its devices must sign in again
rsadmin delete-account <login>  # the account, its devices, keys and contacts
```

`revoke` and `delete-account` edit the database, which works whether or not the server is
running. A running server notices the change within a second: it tells the account's devices
they were signed out, closes their connections and disconnects them from the relay, which then
refuses them because their session is gone. The server log shows `session ended by admin` for
each device.

**The screen** (`tui`) attaches to the running server through `/run/remotesync/admin.sock`,
which only the service's user and root can open; it isn't reachable from the network. Over SSH:
`ssh vm -t sudo -u remotesync remotesync-server tui`. `Tab` switches between accounts, live
connections and the log; `Enter` shows an account's devices. `r` signs an account out, `D`
deletes it, `x` removes a device, each after a `y`. They act at once. `q` quits; the server
keeps running.

`revoke` doesn't stop the user from signing in again; to keep someone out, remove them from
the GitHub organisation (or delete the account after that). To cut off a single device,
remove it from one of the account's own devices.

**Backups.** Back up `/var/lib/remotesync/server.db`, for example with
`sqlite3 server.db ".backup /path/backup.db"`. If it's lost, users sign in again and approve
their devices again. Their devices keep trusting each other in the meantime: trust lives on
the devices.

## Hardening checklist

- [ ] Ingress open only for TCP 443 and UDP 7842 (and SSH from your address).
- [ ] API on loopback, published only through the tunnel; `behind_cloudflare = true`.
- [ ] `[github] org` set, if the server is for one organisation; OAuth app approved there.
- [ ] Secret files `0640 root:remotesync`; database `0600`.
- [ ] Relay certificate renewing (`sudo certbot renew --dry-run`).
- [ ] `client_rate` set to what the VM's bandwidth allows.
- [ ] Unattended upgrades on; server binary updated with releases.

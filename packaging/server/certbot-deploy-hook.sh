#!/bin/sh
# Run by certbot after each renewal (setup registers it as the deploy hook).
# Copies the renewed relay certificate where the service can read it, and
# restarts the server if it's running (it reads certificates at start-up).
set -e
d=/etc/remotesync/tls
install -d -m 0750 -o root -g remotesync "$d"
install -m 0640 -o root -g remotesync "$RENEWED_LINEAGE/fullchain.pem" "$d/fullchain.pem"
install -m 0640 -o root -g remotesync "$RENEWED_LINEAGE/privkey.pem" "$d/privkey.pem"
systemctl try-restart remotesync-server

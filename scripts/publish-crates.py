"""Publish the library crates to crates.io, safely re-runnable.

Crates go in dependency order: first the forks (noq-proto/, noq/, iroh-relay/,
iroh/ and user-notify/, as remotesync-<name>), outside the workspace and with
their own versions (raise a fork's version with each change after it was
published: a version already on crates.io is skipped), then the
workspace's crates, from ``cargo metadata``: remotesync-net, remotesync-coord, remotesync-stream, remotesync-core, remotesync-input and
remotesync-desktop. The binaries (server, CLI, app) have
``publish = false`` and are skipped. A crate whose version is already on
crates.io is skipped, so a release whose publishing stopped part-way is finished
by running this again. ``cargo publish`` waits until each crate is available
before the next goes. When crates.io refuses with 429 Too Many Requests (it
limits how many *new* crates an account publishes in a burst), this waits until
the time crates.io names and tries again.

    python3 scripts/publish-crates.py            # needs CARGO_REGISTRY_TOKEN
    python3 scripts/publish-crates.py --dry-run  # list what would be published

Only from a release tag: HEAD must be exactly at a ``vX.Y.Z`` or ``vX.Y.Z-preN``
tag, with no uncommitted changes beyond the version scripts/version.py stamps, and
every workspace crate's version must be the tag's.
Anything else (a dev build, a stray tag, a branch) publishes nothing, even if
CI runs this by mistake. ``--dry-run`` skips the check. After annoray's
tools/publish_crates.py.
"""

from __future__ import annotations

import argparse
import email.utils
import json
import re
import os
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
USER_AGENT = "remotesync-release (https://github.com/sunipkm/remotesync)"
# Longest single wait for a rate limit before giving up (crates.io's new-crate
# window is minutes, not hours).
MAX_WAIT_S = 3600
TRIES = 5
# Crates outside the workspace, published before it: (name, folder). Their
# versions are their own, not the tag's.
# Each comes after the ones it depends on.
FORKS = [
    ("remotesync-noq-proto", "noq-proto"),
    ("remotesync-noq", "noq"),
    ("remotesync-iroh-relay", "iroh-relay"),
    ("remotesync-iroh", "iroh"),
    ("remotesync-user-notify", "user-notify"),
]


def workspace_order() -> list[tuple[str, str]]:
    """Publishable workspace crates as (name, version), dependencies first."""
    meta = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps"],
            cwd=ROOT,
            check=True,
            capture_output=True,
            encoding="utf-8",
        ).stdout
    )
    members = {
        p["name"]: p
        for p in meta["packages"]
        if p["id"] in meta["workspace_members"] and p.get("publish") != []
    }
    order: list[str] = []

    def visit(name: str, seen: frozenset[str] = frozenset()) -> None:
        if name in order:
            return
        if name in seen:
            raise SystemExit(f"dependency cycle through {name}")
        for dep in members[name]["dependencies"]:
            if dep["name"] in members and dep.get("kind") != "dev":
                visit(dep["name"], seen | {name})
        order.append(name)

    for name in sorted(members):
        visit(name)
    return [(n, members[n]["version"]) for n in order]


def published(name: str, version: str) -> bool:
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status == 200
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return False
        raise


def retry_after(output: str) -> float | None:
    """Seconds until crates.io accepts new crates again, from a 429 message."""
    if "429" not in output:
        return None
    m = re.search(r"try again after (.+? GMT)", output)
    if not m:
        return 600.0
    when = email.utils.parsedate_to_datetime(m.group(1))
    return max(0.0, (when - datetime.now(timezone.utc)).total_seconds()) + 15.0


def fork_versions() -> list[tuple[str, str]]:
    """The crates of FORKS as (name, version), from their manifests."""
    out = []
    for name, folder in FORKS:
        manifest = tomllib.loads((ROOT / folder / "Cargo.toml").read_text())
        package = manifest.get("package", {})
        if package.get("name") != name or not isinstance(package.get("version"), str):
            sys.exit(f"{folder}/Cargo.toml: expected package {name} with a version")
        out.append((name, package["version"]))
    return out


def publish(name: str) -> None:
    forks = dict(FORKS)
    if name in forks:
        # Outside the workspace: no lock file of its own (--locked would refuse),
        # and the workspace's target folder rather than one inside iroh/.
        args = ["--manifest-path", str(ROOT / forks[name] / "Cargo.toml")]
    else:
        args = ["-p", name, "--locked"]
    env = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "target"))
    for attempt in range(1, TRIES + 1):
        # --allow-dirty: the stamped version leaves Cargo.toml changed, and
        # release_version() has checked that nothing else is.
        r = subprocess.run(
            ["cargo", "publish", *args, "--allow-dirty"],
            cwd=ROOT,
            capture_output=True,
            encoding="utf-8",
            check=False,
            env=env,
        )
        sys.stdout.write(r.stdout)
        sys.stderr.write(r.stderr)
        if r.returncode == 0:
            return
        wait = retry_after(r.stderr + r.stdout)
        if wait is None or wait > MAX_WAIT_S or attempt == TRIES:
            raise SystemExit(f"publishing {name} failed")
        print(
            f"crates.io rate limit: waiting {wait:.0f} s before retrying {name}",
            flush=True,
        )
        time.sleep(wait)


RELEASE_TAG = re.compile(r"v(\d+\.\d+\.\d+(?:-pre\d+)?)")


def git(*args: str) -> str | None:
    r = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None


def release_version() -> str:
    """The version of the release tag HEAD is exactly at; exits otherwise."""
    tags = (git("tag", "--points-at", "HEAD") or "").split()
    releases = [m.group(1) for t in tags if (m := RELEASE_TAG.fullmatch(t))]
    if len(releases) != 1:
        sys.exit(
            "not publishing: HEAD isn't at exactly one vX.Y.Z or vX.Y.Z-preN tag "
            f"(tags here: {', '.join(tags) or 'none'})"
        )
    # The files scripts/version.py stamps the version into change; nothing else.
    stamped = {"Cargo.toml", "Cargo.lock", "src-tauri/tauri.conf.json"}
    # Names only: a porcelain status line starts with a space, which the
    # output's strip() removed from the first line.
    diff = git("--no-optional-locks", "diff", "--name-only", "HEAD") or ""
    changed = set(diff.splitlines()) - stamped
    if changed:
        sys.exit(f"not publishing: uncommitted changes ({', '.join(sorted(changed))})")
    return releases[0]


def main() -> None:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n", 1)[0])
    ap.add_argument(
        "--dry-run", action="store_true", help="only list what would be published"
    )
    a = ap.parse_args()
    crates = workspace_order()
    if not a.dry_run:
        tag = release_version()
        wrong = [f"{n} {v}" for n, v in crates if v != tag]
        if wrong:
            sys.exit(f"not publishing: versions don't match the tag v{tag}: {', '.join(wrong)}")
    for name, version in fork_versions() + crates:
        if published(name, version):
            print(f"{name} {version}: already on crates.io, skipped", flush=True)
            continue
        if a.dry_run:
            print(f"{name} {version}: would publish", flush=True)
            continue
        print(f"{name} {version}: publishing", flush=True)
        publish(name)


if __name__ == "__main__":
    main()

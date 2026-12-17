"""RemoteSync's versions, from git tags: the checked-in files say 0.0.0.

Tags are ``v<version>`` for the apps, remotesync-cli and the library crates, and
``server-v<version>`` for the server; ``<version>`` is ``X.Y.Z`` or ``X.Y.Z-preN``.
The version is derived as ``scripts/build-version.sh`` and
``build-support/commit.rs`` derive it (at a tag, the tag's; after one,
``X.Y.(Z+1)-dev.M+g<commit>``). Builds stamp it into their binaries on their own;
Cargo has no dynamic versions, so a release stamps it into the files that carry one
before publishing (the library crates on crates.io need it). After annoray's
tools/version.py.

    python3 scripts/version.py v                  print the apps' version
    python3 scripts/version.py v --write          stamp it: Cargo.toml (the workspace
                                                  version and the remotesync-*
                                                  dependencies) and tauri.conf.json
    python3 scripts/version.py v --release        stamp it, failing unless HEAD is
                                                  exactly at a v tag
    python3 scripts/version.py server-v [...]     the same for server/Cargo.toml
    python3 scripts/version.py v --deb            the version as a Debian package's
                                                  (- becomes ~, which sorts first)

Stamping also brings Cargo.lock's entries for the workspace's own crates up to date
(builds use --locked), and changes no dependency.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(*args: str) -> str:
    return subprocess.run(
        args, cwd=ROOT, check=True, capture_output=True, encoding="utf-8"
    ).stdout.strip()


def derive(prefix: str) -> str:
    """The version build-version.sh derives for `prefix`'s tags."""
    out = run(
        "bash",
        "-c",
        'eval "$(scripts/build-version.sh "$1")"; printf %s "$REMOTESYNC_VERSION"',
        "-",
        prefix,
    )
    if not out:
        sys.exit("no version derived")
    return out


def exact_tag(prefix: str) -> str | None:
    """The release tag HEAD is exactly at, if any."""
    pattern = re.compile(rf"{re.escape(prefix)}\d+\.\d+\.\d+(-pre\d+)?")
    tags = run("git", "tag", "--points-at", "HEAD").split()
    found = [t for t in tags if pattern.fullmatch(t)]
    return found[0] if len(found) == 1 else None


def sub_one(path: Path, pattern: str, repl: str, text: str) -> str:
    out, n = re.subn(pattern, repl, text, count=1, flags=re.MULTILINE)
    if n != 1:
        sys.exit(f"{path.relative_to(ROOT)}: nothing matches {pattern}")
    return out


def stamp(prefix: str, version: str) -> None:
    # Dependencies name the version without build metadata (+g<commit>).
    plain = version.split("+", 1)[0]
    if prefix == "v":
        cargo = ROOT / "Cargo.toml"
        text = cargo.read_text()
        text = sub_one(
            cargo,
            r'(^\[workspace\.package\]\n(?:[^\[\n].*\n)*?version = )"[^"]*"',
            rf'\g<1>"{version}"',
            text,
        )
        text, n = re.subn(
            r'(^remotesync-[a-z]+ = \{ path = "[^"]*", version = )"[^"]*"',
            rf'\g<1>"{plain}"',
            text,
            flags=re.MULTILINE,
        )
        if n == 0:
            sys.exit("Cargo.toml: no remotesync-* dependency with a version")
        cargo.write_text(text)
        conf = ROOT / "src-tauri" / "tauri.conf.json"
        # The top-level "version" only, leaving the rest of the file as it is.
        text = sub_one(conf, r'^(  "version": )"[^"]*"', rf'\g<1>"{version}"', conf.read_text())
        if json.loads(text).get("version") != version:
            sys.exit("src-tauri/tauri.conf.json: the version didn't take")
        conf.write_text(text)
        touched = ["Cargo.toml", "src-tauri/tauri.conf.json"]
    else:
        cargo = ROOT / "server" / "Cargo.toml"
        text = cargo.read_text()
        text = sub_one(
            cargo,
            r'(^\[package\]\n(?:[^\[\n].*\n)*?version = )"[^"]*"',
            rf'\g<1>"{version}"',
            text,
        )
        cargo.write_text(text)
        touched = ["server/Cargo.toml"]
    subprocess.run(["cargo", "update", "--workspace", "--quiet"], cwd=ROOT, check=True)
    print(f"stamped {version} into {', '.join(touched)} (and Cargo.lock)", file=sys.stderr)


def main() -> None:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n", 1)[0])
    ap.add_argument("prefix", choices=["v", "server-v"], help="which tags: the apps' or the server's")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--write", action="store_true", help="stamp the version into the files")
    mode.add_argument(
        "--release", action="store_true", help="stamp it, failing unless HEAD is at a release tag"
    )
    mode.add_argument("--deb", action="store_true", help="print it as a Debian package version")
    a = ap.parse_args()
    version = derive(a.prefix)
    if a.release:
        tag = exact_tag(a.prefix)
        if tag is None or version != tag[len(a.prefix) :]:
            sys.exit(
                f"not a release: HEAD isn't exactly at one clean {a.prefix}X.Y.Z or "
                f"{a.prefix}X.Y.Z-preN tag (version here: {version})"
            )
    if a.write or a.release:
        stamp(a.prefix, version)
    print(version.replace("-", "~", 1) if a.deb else version)


if __name__ == "__main__":
    main()

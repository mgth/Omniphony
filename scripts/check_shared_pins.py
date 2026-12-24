#!/usr/bin/env python3
"""The dependencies the workspaces share must be locked at one version.

The engine, the Studio and the head-tracker helper are workspaces of their own,
each with its lockfile. They exchange OSC over `rosc`, the engine and the Studio
speak TLS to each other, and both read SOFA files with the same `sofar` fork. A
pin moved in one lockfile and forgotten in another ships two behaviours under
one release, and nothing else says so. For each package in SHARED, every
lockfile that has it must have the same versions from the same source (for a
git dependency, the same commit).

    check_shared_pins.py [ROOT]    exit 1 and name what disagrees

EXCEPTIONS records the differences accepted, version by version: a pin that
differs in another way than recorded fails, and so does a record of a difference
that is gone. A new difference is to be fixed, not recorded, unless the change
that records it says why.

Standard library only (tomllib: Python 3.11).
"""

from __future__ import annotations

import sys
import tomllib
from pathlib import Path

SHARED = (
    # SOFA files: the fork both sides pin by commit.
    "sofar",
    # OSC, and the engine's and the Studio's UDP sockets.
    "rosc",
    "socket2",
    # The TLS stack (docs/crypto-inventory.md): the protocol, its provider, and
    # what handles keys and certificates for them. Not the general-purpose
    # crates they also use (libc, time, getrandom...).
    "rustls",
    "rustls-webpki",
    "rustls-pki-types",
    "aws-lc-rs",
    "aws-lc-sys",
    "ring",
    "rcgen",
    "x509-parser",
    "pem",
    "yasna",
    "subtle",
    "untrusted",
    "zeroize",
)

# Differences found when this check was written: package -> workspace -> locked version.
EXCEPTIONS: dict[str, dict[str, str]] = {
    # The Studio's lockfile is one minor behind.
    "rustls-pki-types": {
        "omniphony-renderer": "1.16.0",
        "omniphony-studio-egui": "1.15.1",
    },
    # The helper's lockfile is one patch behind. Only its Bluetooth source has
    # it, through tokio: its OSC sockets are std's.
    "socket2": {
        "omniphony-renderer": "0.6.5",
        "omniphony-studio-egui": "0.6.5",
        "omniphony-tracker": "0.6.4",
    },
    # The Studio's lockfile is two patches behind.
    "zeroize": {
        "omniphony-renderer": "1.9.2",
        "omniphony-studio-egui": "1.9.0",
    },
}

CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"


def locked(root: Path) -> dict[str, dict[str, str]]:
    """package -> workspace -> what is locked, for the SHARED packages.

    A crates.io package is its version alone, any other its source too, and
    several copies in one lockfile are all named. The lockfiles are those of the
    top-level directories; the ones under spikes/ are experiments that do not ship.
    """
    pins: dict[str, dict[str, list[str]]] = {name: {} for name in SHARED}
    for lockfile in sorted(root.glob("*/Cargo.lock")):
        workspace = lockfile.parent.name
        with open(lockfile, "rb") as f:
            packages = tomllib.load(f)["package"]
        for package in packages:
            if package["name"] not in pins:
                continue
            source = package.get("source", "a path in this repository")
            pin = package["version"]
            if source != CRATES_IO:
                # The commit, however the manifest spells the rest (?rev=,
                # ?branch=, a trailing .git).
                url, _, commit = source.partition("#")
                url = url.partition("?")[0].rstrip("/").removesuffix(".git")
                pin += f" ({url}{'@' if commit else ''}{commit})"
            pins[package["name"]].setdefault(workspace, []).append(pin)
    return {
        name: {workspace: ", ".join(sorted(found)) for workspace, found in by.items()}
        for name, by in pins.items()
    }


def problems(
    pins: dict[str, dict[str, str]], exceptions: dict[str, dict[str, str]]
) -> list[str]:
    out = []
    for name in sorted(exceptions.keys() - pins.keys()):
        out.append(f"{name}: has an exception but is not in SHARED")
    for name, by in pins.items():
        found = "; ".join(f"{workspace} {pin}" for workspace, pin in by.items())
        if len(by) < 2:
            out.append(
                f"{name}: no longer shared ({found or 'in no lockfile'}): "
                "remove it from SHARED"
            )
        elif len(set(by.values())) == 1:
            if name in exceptions:
                out.append(f"{name}: agrees now ({found}): remove its exception")
        elif name not in exceptions:
            out.append(f"{name}: locked differently: {found}")
        elif by != exceptions[name]:
            recorded = "; ".join(f"{w} {pin}" for w, pin in exceptions[name].items())
            out.append(
                f"{name}: locked differently, and not as recorded: {found} "
                f"(recorded: {recorded})"
            )
    return out


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
    pins = locked(root)
    found = problems(pins, EXCEPTIONS)
    if found:
        print("The shared dependencies are not locked as expected:", file=sys.stderr)
        for problem in found:
            print(f"  - {problem}", file=sys.stderr)
        # The other problems are fixed in this script, as their lines say.
        if any(len(set(by.values())) > 1 and by != EXCEPTIONS.get(n) for n, by in pins.items()):
            print(
                "Where they differ, lock the same version in each: `cargo update -p NAME "
                "--precise VERSION` in the workspace that is behind (NAME@OLDVERSION if it has "
                "several), or the same `rev` in the manifests for a git dependency.",
                file=sys.stderr,
            )
        return 1
    for name, by in pins.items():
        note = "  [recorded exception]" if name in EXCEPTIONS else ""
        print(f"{name}: " + "; ".join(f"{w} {pin}" for w, pin in by.items()) + note)
    return 0


if __name__ == "__main__":
    sys.exit(main())

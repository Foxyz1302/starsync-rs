#!/usr/bin/env python3
"""Prepare a signed Rust desktop update locally. Does not upload anything."""
import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
from urllib.parse import urlsplit


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--key", required=True, type=Path, help="Offline Ed25519 PEM file for OpenSSL")
    parser.add_argument("--output", required=True, type=Path, help="New staging directory")
    parser.add_argument("--version", required=True, help="Version embedded by the packaging build")
    parser.add_argument("--base-url", required=True, help="HTTPS asset directory")
    parser.add_argument("--protocol", type=int, default=17)
    parser.add_argument("--linux", type=Path, help="Release starsync-rs executable")
    parser.add_argument("--windows", type=Path, help="Release starsync-rs.exe executable")
    parser.add_argument(
        "--linux-bundle",
        type=Path,
        help="Release whole-folder tarball (starsync-<version>-linux-x64.tar.gz)",
    )
    parser.add_argument(
        "--windows-bundle",
        type=Path,
        help="Release whole-folder zip (starsync-<version>-windows-x64.zip)",
    )
    parser.add_argument("--notes", default="")
    args = parser.parse_args()
    url = urlsplit(args.base_url)
    if (url.scheme != "https" or not url.hostname or url.username is not None
            or url.query or url.fragment or any(c.isspace() for c in args.base_url)):
        parser.error("use a plain HTTPS base URL")
    if not args.linux and not args.windows:
        parser.error("supply at least one executable")
    if args.linux_bundle and not args.linux:
        parser.error("--linux-bundle requires --linux")
    if args.windows_bundle and not args.windows:
        parser.error("--windows-bundle requires --windows")
    number = r"(?:0|[1-9][0-9]*)"
    ident = rf"(?:{number}|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)"
    if not re.fullmatch(rf"{number}\.{number}\.{number}(?:-{ident}(?:\.{ident})*)?", args.version):
        parser.error("use major.minor.patch with an optional prerelease suffix")
    if args.protocol < 1 or len(args.notes) > 1200:
        parser.error("use a positive protocol and at most 1200 characters of notes")
    dev = "-" in args.version
    release = dict(schema=1, product="starsync-rs", artifact="executable",
                   version=args.version, channel="dev" if dev else "stable",
                   protocol=args.protocol, notes=args.notes,
                   assets={}, assetBytes={}, assetSha256={})
    args.output.mkdir(parents=True, exist_ok=False)
    for platform, source, magic, ext in [
        ("linux-x64", args.linux, b"\x7fELF", ""),
        ("windows-x64", args.windows, b"MZ", ".exe"),
    ]:
        if source is None:
            continue
        name = f"starsync-rs-{args.version}-{platform}{ext}"
        dest = args.output / name
        if not source.is_file() or not 0 < source.stat().st_size <= 512 * 1024**2:
            parser.error(f"invalid executable size for {platform}")
        shutil.copyfile(source, dest)
        digest = hashlib.sha256()
        with dest.open("rb") as file:
            if file.read(len(magic)) != magic:
                parser.error(f"expected the raw {platform} executable")
            file.seek(0)
            for block in iter(lambda: file.read(1024**2), b""):
                digest.update(block)
        release["assets"][platform] = args.base_url.rstrip("/") + "/" + name
        release["assetBytes"][platform] = dest.stat().st_size
        release["assetSha256"][platform] = digest.hexdigest()
    bundles = {}
    for platform, source, magic, ext in [
        ("linux-x64", args.linux_bundle, b"\x1f\x8b", ".tar.gz"),
        ("windows-x64", args.windows_bundle, b"PK\x03\x04", ".zip"),
    ]:
        if source is None:
            continue
        name = f"starsync-{args.version}-{platform}{ext}"
        dest = args.output / name
        if not source.is_file() or not 0 < source.stat().st_size <= 512 * 1024**2:
            parser.error(f"invalid bundle archive size for {platform}")
        with source.open("rb") as file:
            if file.read(len(magic)) != magic:
                parser.error(f"expected a {platform} release archive")
        shutil.copyfile(source, dest)
        digest = hashlib.sha256()
        with dest.open("rb") as file:
            for block in iter(lambda: file.read(1024**2), b""):
                digest.update(block)
        bundles[platform] = dict(url=args.base_url.rstrip("/") + "/" + name,
                                 bytes=dest.stat().st_size,
                                 sha256=digest.hexdigest())
    if bundles:
        release["bundles"] = bundles
    manifest = args.output / ("manifest-dev.json" if dev else "manifest.json")
    manifest.write_bytes((json.dumps(release, indent=2) + "\n").encode())
    pub = subprocess.check_output(["openssl", "pkey", "-in", args.key, "-pubout", "-outform", "DER"])
    if len(pub) != 44 or pub[:12] != bytes.fromhex("302a300506032b6570032100"):
        parser.error("expected an Ed25519 key")
    sig = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin",
                                   "-inkey", args.key, "-in", manifest])
    if len(sig) != 64:
        parser.error("unexpected signature length")
    manifest.with_suffix(".json.sig").write_bytes(base64.b64encode(sig) + b"\n")
    print(base64.b64encode(pub[-32:]).decode())


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Validate, bump and sign the published RemoteConfig document.

Reads updates/starsync-config.json in the repository (or --config), bumps its
serial one above the committed copy's unless it is already higher, validates
the schema (schema 1: serial, configUrls, updates.stable, updates.dev, optional
nextKey) and writes <config>.sig with one base64 Ed25519 signature per --key
(pass two keys during a key handover). Stages both files with git when inside
a worktree unless --no-stage is given.
"""
import argparse
import base64
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

BUILTIN_PUBLIC_KEY = "+uteUAH5TdDH7P3dFdf/hxw6IuSsB0aXIsBp9EcvmVk="
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def die(message):
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def https_url(value):
    if not isinstance(value, str) or any(c.isspace() for c in value):
        return False
    try:
        url = urlsplit(value)
    except ValueError:
        return False
    return (
        url.scheme == "https"
        and bool(url.hostname)
        and url.username is None
        and url.password is None
        and not url.query
        and not url.fragment
    )


def decode_key(text):
    if not isinstance(text, str):
        return None
    text = text.strip()
    try:
        raw = base64.b64decode(text, validate=True)
    except Exception:
        return None
    if len(raw) != 32 or base64.b64encode(raw).decode() != text:
        return None
    return raw


def validate_config(value):
    if not isinstance(value, dict):
        raise ValueError("config is not a JSON object")
    if type(value.get("schema")) is not int or value.get("schema") != 1:
        raise ValueError(f"config schema {value.get('schema')}, this build reads 1")
    serial = value.get("serial")
    if type(serial) is not int or serial < 1:
        raise ValueError("config serial is not a positive integer")

    def url_list(container, key, what, required):
        if not isinstance(container, dict):
            raise ValueError(f"config {what} is not a JSON object")
        value = container.get(key)
        if value is None:
            value = []
        if not isinstance(value, list):
            raise ValueError(f"config {what} is not a list")
        out = []
        for item in value:
            if not isinstance(item, str) or not https_url(item.strip()):
                raise ValueError(
                    f"config {what} has an invalid address: {item!r} "
                    "(use plain HTTPS addresses without credentials, query strings or fragments)"
                )
            out.append(item.strip())
        if required and not out:
            raise ValueError(f"config has no {what} addresses")
        return out

    updates = value.get("updates")
    if not isinstance(updates, dict):
        raise ValueError("config has no updates")
    url_list(value, "configUrls", "config", False)
    url_list(updates, "stable", "stable", True)
    url_list(updates, "dev", "dev", True)
    next_key = value.get("nextKey")
    if next_key is not None and decode_key(next_key) is None:
        raise ValueError("config nextKey is not a public key")


def committed_serial(repo, rel):
    if rel is None:
        return None
    result = subprocess.run(
        ["git", "-C", str(repo), "show", f"HEAD:{rel.as_posix()}"],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        return None
    try:
        serial = json.loads(result.stdout).get("serial")
    except Exception:
        return None
    return serial if type(serial) is int else None


def public_key_of(key):
    try:
        pub = subprocess.check_output(
            ["openssl", "pkey", "-in", str(key), "-pubout", "-outform", "DER"]
        )
    except subprocess.CalledProcessError as error:
        die(f"cannot read Ed25519 key {key}: {error}")
    if len(pub) != 44 or pub[:12] != ED25519_SPKI_PREFIX:
        die(f"expected an Ed25519 key: {key}")
    return pub[-32:]


def sign_and_verify(config, key):
    body = config.read_bytes()
    try:
        signature = subprocess.check_output(
            ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(key), "-in", str(config)]
        )
        public_pem = subprocess.check_output(
            ["openssl", "pkey", "-in", str(key), "-pubout"]
        )
    except subprocess.CalledProcessError as error:
        die(f"openssl signing failed for {key}: {error}")
    if len(signature) != 64:
        die(f"unexpected Ed25519 signature length for {key}")
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        sig_file = tmp / "sig.bin"
        pub_file = tmp / "pub.pem"
        sig_file.write_bytes(signature)
        pub_file.write_bytes(public_pem)
        verify = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(pub_file),
                "-rawin",
                "-in",
                str(config),
                "-sigfile",
                str(sig_file),
            ],
            capture_output=True,
        )
        if verify.returncode != 0:
            die(f"signature of {config} does not verify for {key}")
    return signature


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--key",
        required=True,
        action="append",
        type=Path,
        help="Offline Ed25519 PEM file for OpenSSL; repeat for a key handover",
    )
    parser.add_argument(
        "--repo",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root (default: parent of scripts/)",
    )
    parser.add_argument(
        "--config",
        type=Path,
        help="Config file (default: updates/starsync-config.json under the repo)",
    )
    parser.add_argument(
        "--no-stage",
        action="store_true",
        help="Do not git add the config and its signature",
    )
    args = parser.parse_args()
    repo = args.repo.resolve()
    config = args.config if args.config is not None else Path("updates/starsync-config.json")
    if not config.is_absolute():
        config = repo / config
    config = config.resolve()
    try:
        rel = config.relative_to(repo)
    except ValueError:
        rel = None
    if not config.exists():
        die(f"missing: {config}")
    try:
        document = json.loads(config.read_text(encoding="utf-8"))
    except Exception as error:
        die(f"{config} is not valid JSON: {error}")
    if not isinstance(document, dict):
        die(f"{config} is not a JSON object")
    base = committed_serial(repo, rel)
    if base is None:
        base = 0
    serial = document.get("serial")
    next_serial = serial if type(serial) is int and serial > base else base + 1
    document["serial"] = next_serial
    try:
        validate_config(document)
    except ValueError as error:
        die(f"{config}: {error}")

    public_keys = [(key, public_key_of(key)) for key in args.key]
    config.write_text(
        json.dumps(document, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    lines = []
    for key, public in public_keys:
        signature = sign_and_verify(config, key)
        lines.append(base64.b64encode(signature).decode())
        encoded = base64.b64encode(public).decode()
        print(f"key {key}: public key {encoded}")
        if encoded != BUILTIN_PUBLIC_KEY:
            print(
                "warning: the signing key is not the built-in trusted key; "
                "only clients that trust it (or took it over via nextKey) accept these signatures",
                file=sys.stderr,
            )
    sig_path = Path(str(config) + ".sig")
    sig_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    committed = "none" if committed_serial(repo, rel) is None else committed_serial(repo, rel)
    print(f"{config}: serial {next_serial} (committed: {committed})")
    print(f"signed {config} -> {sig_path}")
    if not args.no_stage and rel is not None:
        inside = subprocess.run(
            ["git", "-C", str(repo), "rev-parse", "--is-inside-work-tree"],
            capture_output=True,
            text=True,
        )
        if inside.returncode == 0 and inside.stdout.strip() == "true":
            add = subprocess.run(
                ["git", "-C", str(repo), "add", "--", rel.as_posix(), rel.as_posix() + ".sig"],
                capture_output=True,
                text=True,
            )
            if add.returncode != 0:
                die(f"git add: {add.stderr.strip()}")
            print(f"staged {rel} and {rel}.sig; commit and push them to publish.")


if __name__ == "__main__":
    main()

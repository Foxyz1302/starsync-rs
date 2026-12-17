#!/usr/bin/env python3
"""Whole-folder updater for a Starsync RS release bundle.

Reads the signed release config and manifest (Ed25519, pinned publisher key),
downloads the release archive (or the standalone executable when the manifest
has no bundle archive), verifies its length and SHA-256, and swaps the bundle
over the install folder with rollback. Restarting the app/server is left to
the caller.

Only Python 3 (standard library) is required.
"""
import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path

PUBLIC_KEY = os.environ.get(
    "STARSYNC_UPDATE_PUBLIC_KEY", "+uteUAH5TdDH7P3dFdf/hxw6IuSsB0aXIsBp9EcvmVk="
)
CONFIG_URL = (
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/starsync-config.json"
)
STABLE_MANIFEST_URL = (
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest.json"
)
DEV_MANIFEST_URL = (
    "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/manifest-dev.json"
)
MAX_BYTES = 512 * 1024 * 1024
CONFIG_MAX = 64 * 1024
MANIFEST_MAX = 256 * 1024
SIG_MAX = 64 * 1024
REFUSED = "Update refused. The publisher signature is missing or invalid."
INVALID = "Update refused. Invalid Starsync RS release metadata."
NO_ASSET = "No update for this platform."
MISSING = "No signed release feed is available for this channel."
BAD = "Update refused. The download does not match the signed release."
WINDOWS = os.name == "nt"
PLATFORM = "windows-x64" if WINDOWS else "linux-x64"


class UpdateError(Exception):
    pass


class FetchError(Exception):
    pass


# --- Ed25519 verification (RFC 8032) ---------------------------------------

_P = 2**255 - 19
_L = 2**252 + 27742317777372353535851937790883648493
_D = (-121665 * pow(121666, _P - 2, _P)) % _P
_I = pow(2, (_P - 1) // 4, _P)


def _xrecover(y):
    xx = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P) % _P
    x = pow(xx, (_P + 3) // 8, _P)
    if (x * x - xx) % _P != 0:
        x = (x * _I) % _P
    if (x * x - xx) % _P != 0:
        raise ValueError("invalid point")
    return x


def _decode_point(raw):
    if len(raw) != 32:
        return None
    y = int.from_bytes(raw, "little") & ((1 << 255) - 1)
    if y >= _P:
        return None
    sign = raw[31] >> 7
    try:
        x = _xrecover(y)
    except ValueError:
        return None
    if x == 0 and sign:
        return None
    if (x & 1) != sign:
        x = _P - x
    return (x, y, 1, (x * y) % _P)


def _encode_point(point):
    X, Y, Z, _ = point
    zi = pow(Z, _P - 2, _P)
    x = (X * zi) % _P
    y = (Y * zi) % _P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def _edwards_add(p, q):
    X1, Y1, Z1, T1 = p
    X2, Y2, Z2, T2 = q
    a = ((Y1 - X1) * (Y2 - X2)) % _P
    b = ((Y1 + X1) * (Y2 + X2)) % _P
    c = (2 * _D * T1 * T2) % _P
    d = (2 * Z1 * Z2) % _P
    e = (b - a) % _P
    f = (d - c) % _P
    g = (d + c) % _P
    h = (b + a) % _P
    return ((e * f) % _P, (g * h) % _P, (f * g) % _P, (e * h) % _P)


def _scalarmult(point, scalar):
    result = (0, 1, 1, 0)
    addend = point
    while scalar:
        if scalar & 1:
            result = _edwards_add(result, addend)
        addend = _edwards_add(addend, addend)
        scalar >>= 1
    return result


_B = _decode_point(bytes([0x58] + [0x66] * 31))


def _verify_signature(pub_raw, message, sig):
    if len(pub_raw) != 32 or len(sig) != 64:
        return False
    a = _decode_point(pub_raw)
    r = _decode_point(sig[:32])
    if a is None or r is None:
        return False
    s = int.from_bytes(sig[32:], "little")
    if s >= _L:
        return False
    h = int.from_bytes(hashlib.sha512(sig[:32] + pub_raw + message).digest(), "little") % _L
    return _encode_point(_scalarmult(_B, s)) == _encode_point(
        _edwards_add(r, _scalarmult(a, h))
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


def verify_detached(data, signature, keys):
    if isinstance(signature, bytes):
        try:
            signature = signature.decode("utf-8")
        except Exception:
            return False
    sigs = []
    for line in signature.replace("\r", "\n").split("\n"):
        line = line.strip()
        if not line:
            continue
        try:
            raw = base64.b64decode(line, validate=True)
        except Exception:
            continue
        if len(raw) == 64 and base64.b64encode(raw).decode() == line:
            sigs.append(raw)
    for key in keys:
        pub = decode_key(key)
        if pub is None:
            continue
        for sig in sigs:
            if _verify_signature(pub, data, sig):
                return True
    return False


# --- URLs and data validation ----------------------------------------------

def https_url(value):
    if not isinstance(value, str) or any(c.isspace() for c in value):
        return False
    try:
        u = urllib.parse.urlsplit(value)
    except ValueError:
        return False
    return (
        u.scheme == "https"
        and bool(u.hostname)
        and u.username is None
        and u.password is None
        and not u.query
        and not u.fragment
    )


_SEGMENT = r"(?:0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)"
_SEMVER = re.compile(
    rf"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    rf"(?:-({_SEGMENT}(?:\.{_SEGMENT})*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)


def parse_version(version):
    if not isinstance(version, str):
        raise ValueError("not a version string")
    m = _SEMVER.fullmatch(version)
    if not m:
        raise ValueError(f"invalid version: {version}")
    pre = tuple(m.group(4).split(".")) if m.group(4) else None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)), pre)


def compare_versions(a, b):
    va, vb = parse_version(a), parse_version(b)
    if va[:3] != vb[:3]:
        return -1 if va[:3] < vb[:3] else 1
    pa, pb = va[3], vb[3]
    if pa is None or pb is None:
        if pa == pb:
            return 0
        return 1 if pa is None else -1
    for x, y in zip(pa, pb):
        if x == y:
            continue
        xn, yn = x.isdigit(), y.isdigit()
        if xn and yn:
            return -1 if int(x) < int(y) else 1
        if xn != yn:
            return -1 if xn else 1
        return -1 if x < y else 1
    if len(pa) == len(pb):
        return 0
    return -1 if len(pa) < len(pb) else 1


def _list_of_https(value):
    if not isinstance(value, list):
        return []
    out = []
    for item in value:
        if isinstance(item, str):
            item = item.strip()
            if https_url(item):
                out.append(item)
    return out


def parse_config(value):
    if not isinstance(value, dict):
        raise ValueError("config is not a JSON object")
    if type(value.get("schema")) is not int or value.get("schema") != 1:
        raise ValueError("config schema does not match this build's schema 1")
    serial = value.get("serial")
    if type(serial) is not int or serial < 1:
        raise ValueError("config serial is not a positive integer")
    updates = value.get("updates")
    if not isinstance(updates, dict):
        raise ValueError("config has no updates")
    stable = _list_of_https(updates.get("stable"))
    dev = _list_of_https(updates.get("dev"))
    if not stable:
        raise ValueError("config has no stable addresses")
    if not dev:
        raise ValueError("config has no dev addresses")
    next_key = value.get("nextKey")
    if next_key is not None and decode_key(next_key) is None:
        raise ValueError("config nextKey is not a public key")
    return {
        "serial": serial,
        "configUrls": _list_of_https(value.get("configUrls")),
        "stable": stable,
        "dev": dev,
        "nextKey": next_key.strip() if isinstance(next_key, str) else None,
    }


def parse_manifest(value, channel, platform):
    if not isinstance(value, dict):
        raise UpdateError(INVALID)
    if value.get("product") != "starsync-rs" or type(value.get("schema")) is not int:
        raise UpdateError(INVALID)
    if value.get("schema") != 1:
        raise UpdateError(INVALID)
    if value.get("artifact") != "executable" or value.get("channel") != channel:
        raise UpdateError(INVALID)
    try:
        version = parse_version(value.get("version"))
    except ValueError:
        raise UpdateError(INVALID)
    if (channel == "stable") and version[3] is not None:
        raise UpdateError(INVALID)
    if (channel == "dev") and version[3] is None:
        raise UpdateError(INVALID)
    protocol = value.get("protocol")
    if type(protocol) is not int or protocol <= 0:
        raise UpdateError(INVALID)
    assets = value.get("assets")
    url = assets.get(platform) if isinstance(assets, dict) else None
    if url is None:
        raise UpdateError(NO_ASSET)
    shas = value.get("assetSha256")
    digest = shas.get(platform) if isinstance(shas, dict) else None
    sizes = value.get("assetBytes")
    size = sizes.get(platform) if isinstance(sizes, dict) else None
    if not https_url(url):
        raise UpdateError(INVALID)
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9A-Fa-f]{64}", digest):
        raise UpdateError(INVALID)
    if type(size) is not int or not (1 <= size <= MAX_BYTES):
        raise UpdateError(INVALID)
    bundle = None
    bundles = value.get("bundles")
    if bundles is not None:
        if not isinstance(bundles, dict):
            raise UpdateError(INVALID)
        entry = bundles.get(platform)
        if entry is not None:
            if not isinstance(entry, dict):
                raise UpdateError(INVALID)
            burl = entry.get("url")
            bsha = entry.get("sha256")
            bbytes = entry.get("bytes")
            if not https_url(burl):
                raise UpdateError(INVALID)
            if not isinstance(bsha, str) or not re.fullmatch(r"[0-9A-Fa-f]{64}", bsha):
                raise UpdateError(INVALID)
            if type(bbytes) is not int or not (1 <= bbytes <= MAX_BYTES):
                raise UpdateError(INVALID)
            bundle = {
                "url": burl,
                "bytes": bbytes,
                "sha256": bsha.lower(),
            }
    notes = value.get("notes")
    return {
        "version": value["version"],
        "protocol": protocol,
        "notes": notes[:1200] if isinstance(notes, str) else "",
        "url": url,
        "bytes": size,
        "sha256": digest.lower(),
        "bundle": bundle,
    }


# --- HTTP ------------------------------------------------------------------

def read_url(url, limit):
    if not https_url(url):
        raise FetchError("not a plain HTTPS address")
    req = urllib.request.Request(url, headers={"User-Agent": "Starsync-RS updater"})
    try:
        with urllib.request.urlopen(req, timeout=12) as res:
            if getattr(res, "status", 200) != 200:
                raise FetchError(f"HTTP {res.status}")
            data = res.read(limit + 1)
            if len(data) > limit:
                raise FetchError("document too large")
            return data
    except FetchError:
        raise
    except Exception as error:
        raise FetchError(str(error))


def fetch_remote_config(keys, extra_url=None):
    candidates = []
    if isinstance(extra_url, str) and https_url(extra_url.strip()):
        candidates.append(extra_url.strip())
    candidates.append(CONFIG_URL)
    seen = set()
    for url in candidates:
        if url in seen:
            continue
        seen.add(url)
        try:
            body = read_url(url, CONFIG_MAX)
            sig = read_url(url + ".sig", CONFIG_MAX)
        except FetchError:
            continue
        if not verify_detached(body, sig, keys):
            print(f"starsync: config {url}: signature not good", file=sys.stderr)
            continue
        try:
            return parse_config(json.loads(body.decode("utf-8")))
        except Exception as error:
            print(f"starsync: config {url}: {error}", file=sys.stderr)
            continue
    return None


def fetch_manifest(channel, configured_urls, keys, platform, current, require_newer=True):
    urls = list(configured_urls[:3])
    fallback = STABLE_MANIFEST_URL if channel == "stable" else DEV_MANIFEST_URL
    if fallback not in urls:
        urls.append(fallback)
    found = False
    unavailable = MISSING
    best = None
    for url in urls:
        try:
            body = read_url(url, MANIFEST_MAX)
        except FetchError:
            continue
        try:
            sig = read_url(url + ".sig", 4096)
        except FetchError:
            raise UpdateError(REFUSED)
        if not verify_detached(body, sig, keys):
            raise UpdateError(REFUSED)
        try:
            doc = json.loads(body.decode("utf-8"))
        except Exception:
            raise UpdateError(INVALID)
        try:
            release = parse_manifest(doc, channel, platform)
        except UpdateError as error:
            if str(error) == NO_ASSET:
                unavailable = NO_ASSET
                continue
            raise
        found = True
        if compare_versions(release["version"], current) > 0:
            if best is None or compare_versions(release["version"], best["version"]) > 0:
                best = release
        break
    if not found:
        raise UpdateError(unavailable)
    return best


def download(url, dest, expected_bytes, expected_sha):
    if not https_url(url):
        raise UpdateError(INVALID)
    req = urllib.request.Request(url, headers={"User-Agent": "Starsync-RS updater"})
    try:
        with urllib.request.urlopen(req, timeout=60) as res:
            if getattr(res, "status", 200) != 200:
                raise UpdateError(f"The update download failed (HTTP {res.status}).")
            digest = hashlib.sha256()
            received = 0
            last = -1
            with open(dest, "wb") as out:
                while True:
                    chunk = res.read(1024 * 1024)
                    if not chunk:
                        break
                    received += len(chunk)
                    if received > expected_bytes or received > MAX_BYTES:
                        raise UpdateError(BAD)
                    out.write(chunk)
                    digest.update(chunk)
                    percent = received * 100 // max(expected_bytes, 1)
                    if percent // 10 > last:
                        last = percent // 10
                        print(f"downloading… {min(percent, 100)}%", flush=True)
                out.flush()
                os.fsync(out.fileno())
    except UpdateError:
        raise
    except Exception as error:
        raise UpdateError(f"The update download failed: {error}")
    if received != expected_bytes or digest.hexdigest() != expected_sha.lower():
        raise UpdateError(BAD)


# --- Archive extraction and bundle swap ------------------------------------

def _safe_segments(name):
    norm = name.replace("\\", "/")
    if norm.startswith("/") or re.match(r"^[A-Za-z]:", norm):
        raise UpdateError(f"Update refused. Unsafe archive entry: {name}")
    segs = [s for s in norm.split("/") if s not in ("", ".")]
    if ".." in segs:
        raise UpdateError(f"Update refused. Unsafe archive entry: {name}")
    return segs


def _wrapper_depth(segments):
    tops = {s[0] for s in segments if s}
    if len(tops) != 1 or tops == {"data"} or tops == {"lib"}:
        return 0
    return 1 if any(len(s) > 1 for s in segments) else 0


def _link_stays_inside(link_dir, target):
    if target.startswith("/") or "\\" in target:
        return False
    stack = list(link_dir)
    for part in target.split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            if not stack:
                return False
            stack.pop()
        else:
            stack.append(part)
    return True


def _cleanup(path):
    try:
        if os.path.isdir(path) and not os.path.islink(path):
            shutil.rmtree(path)
        elif os.path.lexists(path):
            os.unlink(path)
    except OSError:
        pass


def _extract_tar(archive, stage):
    entries = []
    with tarfile.open(archive, "r:*") as tf:
        for member in tf.getmembers():
            segs = _safe_segments(member.name)
            if segs:
                entries.append((member, segs))
        depth = _wrapper_depth([s for _, s in entries])
        for member, segs in entries:
            rel = segs[depth:]
            if not rel:
                continue
            target = stage.joinpath(*rel)
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif member.issym():
                if not _link_stays_inside(rel[:-1], member.linkname):
                    raise UpdateError(f"Update refused. Unsafe symlink: {member.name}")
                target.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(member.linkname, target)
            elif member.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(member)
                if src is None:
                    raise UpdateError(f"Update refused. Unreadable archive entry: {member.name}")
                with src, open(target, "wb") as out:
                    shutil.copyfileobj(src, out)
                os.chmod(target, member.mode & 0o777)
            else:
                raise UpdateError(f"Update refused. Unsupported archive entry: {member.name}")


def _extract_zip(archive, stage):
    entries = []
    with zipfile.ZipFile(archive) as zf:
        infos = zf.infolist()
        for info in infos:
            segs = _safe_segments(info.filename)
            if segs:
                entries.append((info, segs))
        depth = _wrapper_depth([s for _, s in entries])
        for info, segs in entries:
            rel = segs[depth:]
            if not rel:
                continue
            target = stage.joinpath(*rel)
            mode = (info.external_attr >> 16) & 0xFFFF
            kind = stat.S_IFMT(mode)
            if info.is_dir() or info.filename.endswith("/"):
                target.mkdir(parents=True, exist_ok=True)
            elif kind == stat.S_IFLNK:
                link = zf.read(info).decode("utf-8")
                if not _link_stays_inside(rel[:-1], link):
                    raise UpdateError(f"Update refused. Unsafe symlink: {info.filename}")
                target.parent.mkdir(parents=True, exist_ok=True)
                os.symlink(link, target)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(info) as src, open(target, "wb") as out:
                    shutil.copyfileobj(src, out)
                if mode & 0o777:
                    os.chmod(target, mode & 0o777)


def extract_archive(archive, stage):
    with open(archive, "rb") as f:
        magic = f.read(4)
    if magic[:2] == b"\x1f\x8b":
        _extract_tar(archive, stage)
    elif magic[:4] == b"PK\x03\x04" or magic[:2] == b"PK":
        _extract_zip(archive, stage)
    else:
        raise UpdateError("Update refused. The archive is neither .tar.gz nor .zip.")


def _swap_posix(stage, root):
    backup = root / ".update-backup"
    _cleanup(backup)
    backup.mkdir(mode=0o700)
    names = sorted(p.name for p in stage.iterdir())
    done = []
    try:
        for name in names:
            current = root / name
            had_old = os.path.lexists(current)
            if had_old:
                os.rename(current, backup / name)
            done.append((name, had_old, False))
            os.rename(stage / name, current)
            done[-1] = (name, had_old, True)
    except Exception as error:
        print(f"starsync: swap failed, rolling back: {error}", file=sys.stderr)
        for name, had_old, moved_in in reversed(done):
            current = root / name
            try:
                if moved_in and os.path.lexists(current):
                    os.rename(current, stage / name)
                if had_old:
                    os.rename(backup / name, current)
            except OSError as rollback_error:
                print(
                    f"starsync: rollback of {name} failed: {rollback_error} "
                    f"(old files kept in {backup})",
                    file=sys.stderr,
                )
                raise
        _cleanup(backup)
        raise
    _cleanup(backup)


def _swap_windows(stage, root):
    files = sorted(
        str(p.relative_to(stage))
        for p in stage.rglob("*")
        if p.is_symlink() or p.is_file()
    )
    done = []
    try:
        for rel in files:
            current = root / rel
            old = None
            if os.path.lexists(current):
                old = Path(str(current) + ".old")
                if os.path.lexists(old):
                    try:
                        os.unlink(old)
                    except OSError:
                        old = Path(f"{current}.old.{int(time.time() * 1000)}")
                os.rename(current, old)
            done.append((rel, old, False))
            current.parent.mkdir(parents=True, exist_ok=True)
            os.rename(stage / rel, current)
            done[-1] = (rel, old, True)
    except Exception as error:
        print(f"starsync: swap failed, rolling back: {error}", file=sys.stderr)
        for rel, old, moved_in in reversed(done):
            current = root / rel
            try:
                if moved_in and os.path.lexists(current):
                    os.unlink(current)
                if old is not None and os.path.lexists(old):
                    os.rename(old, current)
            except OSError as rollback_error:
                print(f"starsync: rollback of {rel} failed: {rollback_error}", file=sys.stderr)
                raise
        raise
    for _, old, _ in done:
        if old is None:
            continue
        try:
            os.unlink(old)
        except OSError:
            pass


def cleanup_leftovers(root):
    for name in (".update-staging", ".update-backup", ".update-download"):
        _cleanup(root / name)
    if WINDOWS:
        for path in root.rglob("*.old*"):
            if path.is_file() and re.search(r"\.old(\.\d+)?$", path.name):
                try:
                    path.unlink()
                except OSError:
                    pass


def apply_bundle_archive(archive, root, app_name, server_name):
    stage = root / ".update-staging"
    _cleanup(stage)
    stage.mkdir(mode=0o700)
    try:
        extract_archive(archive, stage)
        if not (stage / app_name).is_file() or not (stage / server_name).is_file():
            raise UpdateError(
                "Update refused. The archive is not a Starsync RS release bundle "
                f"(missing {app_name} or {server_name})."
            )
        if WINDOWS:
            _swap_windows(stage, root)
        else:
            _swap_posix(stage, root)
    finally:
        _cleanup(stage)


# --- Standalone executable fallback ----------------------------------------

def apply_executable(release, root, app_name):
    target = root / app_name
    if not target.is_file() or target.is_symlink():
        raise UpdateError("Cannot update: the installed executable is missing.")
    original = os.stat(target)
    holder = Path(tempfile.mkdtemp(prefix=".starsync-backup-", dir=root))
    try:
        os.chmod(holder, 0o700)
        pending = holder / "pending"
        backup = holder / app_name
        download(release["url"], pending, release["bytes"], release["sha256"])
        with open(pending, "rb") as f:
            magic = f.read(4)
        expected = b"MZ" if WINDOWS else b"\x7fELF"
        if not magic.startswith(expected):
            raise UpdateError(BAD)
        if not WINDOWS:
            os.chmod(pending, original.st_mode & 0o777)
        if WINDOWS:
            os.rename(target, backup)
            try:
                os.rename(pending, target)
            except OSError:
                try:
                    os.rename(backup, target)
                except OSError:
                    pass
                raise UpdateError(
                    f"Could not replace {app_name}. Restore it from {holder}."
                )
        else:
            os.link(target, backup)
            os.rename(pending, target)
        return backup
    except Exception:
        if not any(holder.iterdir()):
            _cleanup(holder)
        else:
            # Only keep the backup holder when the old executable is inside.
            if not (holder / app_name).exists():
                _cleanup(holder)
        raise


# --- Entry -----------------------------------------------------------------

def current_install(root):
    if not root.is_dir():
        raise UpdateError(f"Not a packaged install: {root} is missing.")
    return root


def read_version(root, version_arg, protocol_arg):
    if version_arg:
        try:
            parse_version(version_arg)
        except ValueError as error:
            raise UpdateError(str(error))
        protocol = 0
        if protocol_arg:
            try:
                protocol = int(protocol_arg)
            except ValueError:
                raise UpdateError("--current-protocol must be an integer")
        else:
            protocol = 17
        return version_arg, protocol
    server = root / ("starsync-server.exe" if WINDOWS else "starsync-server")
    try:
        res = subprocess.run(
            [str(server), "--help"], capture_output=True, text=True, timeout=15
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise UpdateError(
            f"Cannot read the installed version ({error}); run update.sh from the "
            "install folder or pass --current-version."
        )
    first = (res.stdout or "").splitlines()[0] if res.stdout else ""
    m = re.match(r"starsync-server (\S+) \(proto (\d+)\)", first)
    if not m:
        raise UpdateError(
            "Cannot read the installed version from starsync-server --help; "
            "pass --current-version."
        )
    return m.group(1), int(m.group(2))


def select_release(root, args):
    version, protocol = read_version(root, args.current_version, args.current_protocol)
    channel = args.channel
    if args.dev:
        channel = "dev"
    if channel is None:
        channel = "dev" if "-dev." in version else "stable"
    keys = [PUBLIC_KEY.strip()]
    print(f"starsync-rs updater: installed {version} (proto {protocol}), channel {channel}")
    manifest_urls = None
    if args.manifest_url:
        if not https_url(args.manifest_url):
            raise UpdateError("--manifest-url must be a plain HTTPS address")
        manifest_urls = [args.manifest_url]
    config = None if manifest_urls else fetch_remote_config(keys, args.config_url)
    if manifest_urls:
        stable_urls = manifest_urls
        dev_urls = manifest_urls
    elif config:
        stable_urls = config["stable"]
        dev_urls = config["dev"]
    else:
        stable_urls = []
        dev_urls = []
    if channel == "stable":
        release = fetch_manifest("stable", stable_urls, keys, PLATFORM, version)
    else:
        stable = dev = None
        stable_error = dev_error = None
        try:
            stable = fetch_manifest("stable", stable_urls, keys, PLATFORM, version)
        except UpdateError as error:
            if str(error) in (REFUSED, INVALID):
                raise
            stable_error = error
        try:
            dev = fetch_manifest("dev", dev_urls, keys, PLATFORM, version)
        except UpdateError as error:
            if str(error) in (REFUSED, INVALID):
                raise
            dev_error = error
        if stable is not None and dev is not None:
            release = (
                stable
                if compare_versions(stable["version"], dev["version"]) > 0
                else dev
            )
        elif stable is not None:
            release = stable
        elif dev is not None:
            release = dev
        else:
            raise stable_error or dev_error
    return version, protocol, channel, release


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check-update",
        "--check",
        action="store_true",
        help="report whether a newer release exists without installing it",
    )
    parser.add_argument("--dev", action="store_true", help="use the dev channel")
    parser.add_argument("--channel", choices=("stable", "dev"))
    parser.add_argument("--manifest-url", help="override the manifest address")
    parser.add_argument("--config-url", help="prefer this config address")
    parser.add_argument("--current-version", help="override the installed version")
    parser.add_argument("--current-protocol", help="override the installed protocol")
    parser.add_argument(
        "--install-root",
        help="install folder to update (default: the folder containing this script)",
    )
    args = parser.parse_args(argv)
    root = Path(
        args.install_root
        or os.environ.get("STARSYNC_INSTALL_ROOT")
        or Path(__file__).resolve().parent
    ).resolve()
    app_name = "starsync-rs.exe" if WINDOWS else "starsync-rs"
    server_name = "starsync-server.exe" if WINDOWS else "starsync-server"
    try:
        root = current_install(root)
        version, protocol, channel, release = select_release(root, args)
        if release is None:
            print(f"already up to date ({version}).")
            return 0
        print(f"update available: {release['version']} (proto {release['protocol']})")
        if release["notes"]:
            print(release["notes"])
        if release["protocol"] > protocol:
            print(
                f"Required update: servers on {release['version']} speak protocol "
                f"{release['protocol']}, this build speaks {protocol} and cannot join them."
            )
        if args.check_update:
            return 0
        cleanup_leftovers(root)
        download_file = root / ".update-download"
        try:
            if release["bundle"] is not None:
                bundle = release["bundle"]
                print(f"downloading {bundle['url']} ...")
                download(bundle["url"], download_file, bundle["bytes"], bundle["sha256"])
                print(f"verified, applying over {root} ...")
                apply_bundle_archive(download_file, root, app_name, server_name)
                print(f"updated to {release['version']} — restart Starsync to use it.")
                print(
                    "If the bundled server is running (for example under systemd), "
                    "restart it too: sudo systemctl restart starsync"
                )
            else:
                print(f"downloading {release['url']} ...")
                backup = apply_executable(release, root, app_name)
                print(
                    f"Installed. Restart Starsync to use the update. "
                    f"Previous executable saved at {backup}"
                )
                print(
                    "The signed manifest has no bundle archive; only starsync-rs "
                    "was updated. Download the full release for starsync-server, "
                    "update.sh and supporting files."
                )
        finally:
            _cleanup(download_file)
        return 0
    except UpdateError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    except FetchError as error:
        print(f"error: update check failed: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f"error: update failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

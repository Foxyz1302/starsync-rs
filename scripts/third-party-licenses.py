#!/usr/bin/env python3
"""Write THIRD_PARTY_LICENSES.txt for a release bundle.

Lists Starsync's bundled third-party notices (Lucide icons, Anime4K shaders,
uosc credit, mpv/FFmpeg and the vendored server attribution) plus every
third-party crate in the locked normal/build dependency graph of both the
desktop app and the dedicated server.
"""
import argparse
from pathlib import Path
import re
import subprocess
import sys

OWN_CRATES = {
    "starsync",
    "starsync-core",
    "starsync-server",
    "starsync-server-core",
    "mpv-session",
    "leaf-ui",
    "leaf-pasteboard",
}
RULE = "-" * 80


def die(message):
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def read(path):
    try:
        return path.read_text(encoding="utf-8").strip()
    except OSError as error:
        die(f"cannot read {path}: {error}")


def crates(root, target):
    command = [
        "cargo",
        "tree",
        "--locked",
        "--offline",
        "-p",
        "starsync",
        "-p",
        "starsync-server",
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}|{l}",
    ]
    if target:
        command[2:2] = ["--target", target]
    result = subprocess.run(command, cwd=root, capture_output=True, text=True)
    if result.returncode != 0:
        die(f"cargo tree failed: {result.stderr.strip()}")
    found = {}
    for line in result.stdout.splitlines():
        line = line.strip()
        if line.endswith(" (*)"):
            line = line[:-4]
        if not line or "|" not in line:
            continue
        package, license_name = line.rsplit("|", 1)
        match = re.match(r"^(\S+) v(\S+)", package)
        if not match:
            continue
        name, version = match.groups()
        if name in OWN_CRATES:
            continue
        license_name = license_name.strip() or "license not declared in Cargo.toml"
        found[(name, version)] = license_name
    if not found:
        die("cargo tree returned no third-party crates")
    return sorted(found.items(), key=lambda item: (item[0][0].lower(), item[0][1]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=("linux", "windows"))
    parser.add_argument("output", type=Path)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root (default: parent of scripts/)",
    )
    parser.add_argument("--target", help="Rust target triple for cargo tree")
    parser.add_argument("--libmpv-licenses", type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    windows = args.platform == "windows"
    entries = crates(root, args.target)

    lines = [
        "Starsync RS — third-party licenses",
        "=" * 80,
        "",
        "Starsync RS is MIT-licensed. The dedicated server and vendored",
        "server core are adapted from the MIT-licensed rustysync Starsync",
        "port by poland4000 (see server/NOTICE.md and server-core/NOTICE.md).",
        "",
        RULE,
        "Bundled notices and credits",
        RULE,
        "",
        "Lucide icons (src/assets/lucide.ttf, subset of lucide-static) — ISC License",
        "",
        read(root / "src/assets/LUCIDE-LICENSE.txt"),
        "",
        RULE,
        "Anime4K v4.0.1 upscaling shaders (src/assets/shaders/anime4k) — MIT License",
        "",
        read(root / "src/assets/shaders/anime4k/LICENSE"),
        "",
        RULE,
        "uosc — credit",
        "",
        "Player timeline and controls inspired by uosc by tomasklaen, LGPL-2.1",
        "(github.com/tomasklaen/uosc). No uosc code is included in Starsync.",
        "",
    ]
    if windows:
        lines += [
            RULE,
            "mpv and FFmpeg (libmpv-2.dll) — GNU LGPL version 3 or later as built",
            "",
            "Starsync ships an LGPL build of libmpv-2.dll (built with -Dgpl=false).",
            "You may replace the DLL with your own build of libmpv. The DLL's license",
            "text ships beside it as libmpv-licenses.txt when provided by the packager,",
            "otherwise see the mpv and FFmpeg projects for the corresponding licenses",
            "and source.",
            "",
        ]
        if args.libmpv_licenses is not None:
            lines += [read(args.libmpv_licenses), ""]
    else:
        lines += [
            RULE,
            "mpv and FFmpeg — not bundled",
            "",
            "Starsync on Linux plays video with the libmpv (mpv and FFmpeg) installed",
            "on your system; neither is included in Starsync. Their licenses come with",
            "your system's packages.",
            "",
        ]
    lines += [
        RULE,
        "Vendored Starsync server attribution (rustysync, MIT License)",
        RULE,
        "",
        read(root / "server/NOTICE.md"),
        "",
        RULE,
        f"Linked Rust crates ({len(entries)} packages)",
        RULE,
        "",
        "Locked normal and build dependencies of starsync and starsync-server.",
        "Full license texts are available in each crate's distribution.",
        "",
    ]
    for (name, version), license_name in entries:
        lines.append(f"{name} {version} — {license_name}")
    lines.append("")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text("\n".join(lines), encoding="utf-8")
    print(f"wrote {args.output} ({len(entries)} crates)")


if __name__ == "__main__":
    main()

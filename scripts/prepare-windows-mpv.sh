#!/usr/bin/env bash
# Run from the checkout root in a clean GitHub Actions workspace.
# Pin the same LGPL x64 build as the Flutter 2.0.0 client.
set -euo pipefail
mkdir mpv
cd mpv
base=https://github.com/freeKC/libmpv-builds/releases/download/20261021-1
curl --fail --location --retry 3 "$base/mpv-dev-x86_64-20261021-git-0b7ed67.7z" -o mpv.7z
echo 'b3d1a4b3a8e202c28369a46f5fb776baa0742e38de8c9d0757b0255bcb8223d1  mpv.7z' | sha256sum -c -
7z x mpv.7z
# This archive's LLVM import library is already COFF. MSVC looks for mpv.lib.
cp libmpv.dll.a mpv.lib
{
  echo "Corresponding source: $base/libmpv-windows-20261021-1-sources.tar.xz"
  cat BUILDINFO.txt
  find licenses -type f -print0 | sort -z | while IFS= read -r -d '' file; do
    printf '\n\n--- %s ---\n\n' "$file"
    cat "$file"
  done
} > licenses.txt

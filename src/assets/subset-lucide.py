#!/usr/bin/env python3
"""Regenerate src/assets/lucide.ttf (the bundled icon subset).

Source (pinned): lucide-static 0.469.0 from npm —
  https://registry.npmjs.org/lucide-static/-/lucide-static-0.469.0.tgz
  sha256 c4d7d11a4c5ebd5e6dcb21c50f7fb65aeda9a48e97827d1eb4d7638fd1ec694b
  (inside it, font/lucide.ttf sha256
   b2fe660e3490519f9095abcbd3e3f1b0de4cf7e1139072b25eeaf4648ee8f073)

Fetch + extract, then run:
  curl -sL https://registry.npmjs.org/lucide-static/-/lucide-static-0.469.0.tgz | tar xz -C /tmp/lucide469 package/font/lucide.ttf
  python3 src/assets/subset-lucide.py /tmp/lucide469/package/font/lucide.ttf

Glyph codepoints are the font's own private-use codepoints, unchanged,
so src/view/icons.rs constants stay valid. Requires fonttools
(pyftsubset; verified with 4.69.1).
"""

import sys

from fontTools import subset
from fontTools.ttLib import TTFont

# Glyphs present in the pre-2026-12-17 subset (src/view/icons.rs
# constants plus glyphs the shipped font already carried).
OLD = """
lock history log-in x link message-circle search check play pause
user-plus settings folder refresh-ccw chevron-down chevron-left
chevron-right clock-4 eye-off coffee crown volume-2 volume-x maximize
minimize captions skip-forward skip-back film clapperboard eye moon
hard-drive globe server copy external-link plus house arrow-right
list-video monitor-play loader-circle circle-alert info image
file-video trash-2 pencil audio-lines languages library book-open
video users user list arrow-left arrow-up-right bell bell-off bookmark
circle-play delete fast-forward repeat rewind rotate-ccw tv wrench
gauge circle-check clock-3 check-check monitor-smartphone popcorn
bookmark-check lock-keyhole
""".split()

# Added for Jellyfin completeness (library chips, browse toolbar,
# activity feed styles, remove-from-Continue, chat send):
# log-out (feed leave), hand (feed back; Material waving_hand),
# arrow-right-left (feed swap), cloud-off (gone/fetch-fail),
# redo-2 (queue-skip), circle-x (advance-cancel), circle-stop
# (server finished), arrow-down/arrow-up (browse direction toggle),
# shuffle (browse random), arrow-up-down (browse sort button),
# list-plus/list-minus (queue-add/remove), circle-minus (remove from
# Continue), send (chat send button).
NEW = """
log-out hand arrow-right-left cloud-off redo-2 circle-x circle-stop
arrow-down arrow-up shuffle arrow-up-down list-plus list-minus
circle-minus send
""".split()

# Parity-2 (2026-12-17): link-mode cards (radio-tower = Dart
# cell_tower), the Link field's paste button, the members card's
# delivery line icons, and the what's-new highlight star.
PARITY2 = """
radio-tower clipboard-paste cloud-download unlink hourglass wifi-off
folder-git star sparkles ellipsis-vertical
""".split()

# Toast cards (2026-12-20): Dart `Icons.wifi_rounded` ("is back") and
# `Icons.crop_rounded` (a screenshot toast's edit affordance). `bell`
# was already in OLD above (the toast kind icon for nudges).
TOASTS = """
wifi crop
""".split()

# 2026-12-23: host badge replaces the crown glyph with a cleaner medal
# (Dart `Icons.workspace_premium`).
HOST = """
award
""".split()


def main() -> None:
    src = sys.argv[1] if len(sys.argv) > 1 else "/tmp/lucide469/package/font/lucide.ttf"
    out = sys.argv[2] if len(sys.argv) > 2 else "src/assets/lucide.ttf"
    names = OLD + NEW + PARITY2 + TOASTS + HOST
    font = TTFont(src)
    order = set(font.getGlyphOrder())
    missing = [n for n in names if n not in order]
    if missing:
        raise SystemExit(f"glyphs missing from source font: {missing}")
    ss = subset.Subsetter(options=subset.Options())
    ss.populate(glyphs=names)
    ss.subset(font)
    # Compile once and reload: pyftsubset leaves glyph bounds lazy and
    # stale (xMin/xMax can read 0 until the glyf table is compiled), so
    # the hmtx fix below must run on the compiled font or it writes
    # zero lsb / wrong advances.
    font.save(out)
    font = TTFont(out)
    # pyftsubset zeroes every lsb; shaping then places each glyph's
    # ink at the text box's left edge instead of at its bearing, so
    # icons render left-of-centre in their boxes (measured on snaps,
    # 2026-12-17: play ink 4.5pt left of button centre at 26px).
    # Restore lsb = xMin so advances position ink as designed.
    hmtx = font["hmtx"]
    glyf = font["glyf"]
    for name in font.getGlyphOrder():
        glyph = glyf[name]
        if getattr(glyph, "numberOfContours", 0) != 0 and hasattr(glyph, "xMin"):
            # Advance = ink bbox width so the ink's centre is the
            # advance box's centre; icon glyphs are laid out as boxes
            # centred in buttons (play's triangle sits at x 6..20 of
            # the 24 viewBox: centred ink is what Flutter/Material
            # yields, and it measured +1pt off without this).
            advance = glyph.xMin + glyph.xMax
            if advance > 0:
                hmtx[name] = (advance, glyph.xMin)
    # Guard: the shipped font must carry the fix (the 2026-12-20 regen
    # dropped it and every icon shifted left inside its box).
    for name in font.getGlyphOrder():
        glyph = glyf[name]
        if getattr(glyph, "numberOfContours", 0) != 0 and hasattr(glyph, "xMin"):
            advance, lsb = hmtx[name]
            if advance > 0:
                assert lsb == glyph.xMin and advance == glyph.xMin + glyph.xMax, f"{name}: lsb/advance not centred"
    font.save(out)
    print(f"wrote {out}: {len(font.getGlyphOrder())} glyphs")


if __name__ == "__main__":
    main()

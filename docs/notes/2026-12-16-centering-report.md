# Rune layout-centering failure pattern — evidence report

**For:** upstream issue draft against anomalyco/rune (owner to review before posting)
**Pin under audit:** Rune `f1e6c9abc` (`~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/f1e6c9a/`, HEAD verified)
**Apps audited:** starsync (`ae88a11`, 2026-12-17), runebooru (212 commits, `9a5ddb8`)
**Method:** git history + code reading + existing headless `--tree` snap rects in
`/tmp/opencode/shell-library.json`, `/tmp/opencode/q6-minimal.json` (scale 1).
No builds were run; no owner screenshots were available to me.

## Headline findings

1. **The owner's recollection is verified in substance, with one correction.**
   runebooru *does* have commits fixing exactly this class of bug — a background
   pill centred 6 pt off the glyphs it backs (`c19d405`), and icon buttons whose
   glyphs sat off-centre because radius/width were not half/full height
   (`23be756`). But runebooru never had a slider *knob* to fix: its slider has
   no thumb element at all (see §1). The starsync volume symptom is therefore
   the same *mechanism* (wrong box assumed to be the centred reference), not
   the same widget.
2. **Starsync tab underline: horizontally exact, vertically top-pinned.**
   In the snap tree the underline centre and the label centre coincide to
   0.00 pt horizontally (x = 112.74 both). Vertically the label+underline stack
   occupies y 0…24.5 of the 60 pt strip — centre 12.25 vs strip centre 30,
   **17.75 pt too high**. If the owner meant horizontal, that claim is *not*
   reproduced by code or tree at scale 1 (see caveats in §2).
3. **Starsync Minimal volume slider: track 11 pt above capsule centre, and no
   thumb at all.** Track centre y = 642 vs capsule/icon centre y = 653 in
   `q6-minimal.json`. The Flutter original has a thumb circle at `height/2`;
   the port copied runebooru's knobless grow-slider and then lost vertical
   centring in an intermediate wrapper.
4. **Both defects are one mechanism:** Rune's defaults are
   `align-items: normal` (≈ stretch cross-axis) and
   `justify-content: normal` (≈ flex-start main-axis)
   (`crates/rune-layout/src/style/mod.rs:91-93` at pin). An explicit-height or
   full-height container, or any intermediate wrapper without its own
   alignment, silently re-anchors content to the start edge. Alignment does
   not propagate through container levels, and nothing in the API surface
   warns about this. Two correct control instances in the same codebase
   (settings sliders, player-panel volume) show the pattern is
   wrapper-specific, not ubiquitous.

---

## 1. runebooru history — centering fixes

Search scope: `git log --all -i --grep=center/centre/align/slider/underline/knob`
(10 hits), plus `-S` pickaxe over `*.rs` for `align_y`, `items_center`,
`slider_control`, `seek-bar`, and full-diff reads of the candidate commits.
Docs grepped for `center/align` under `docs/`.

| Commit | Date | Files (key) | What was wrong | Fix |
|---|---|---|---|---|
| `030db00` | 2026-12-11 | `rune/app/src/view/controls.rs` (new `caption_backdrop`) | **Introduced** the off-centre bug: pill sized to the full captions inset (`w(inset)`) and shifted 6 pt inward — assumed inset box = glyph cluster box | — (see next row) |
| `c19d405` | 2026-12-11 | `controls.rs`, `view/detail/chrome.rs` | Caption pill centre 6 pt off the glyphs' centre; Windows 3-button: 24 pt glyph padding inside, 12 pt outside. Cause: pill width derived from the *reserve inset*, not the glyph cluster; asymmetric shift | Pill = glyph cluster ± equal padding `(pill_h − glyph)/2` = 12 pt, cluster centre derived per layout (Windows 46 pt cells vs Linux round row) from reported inset, tolerance 2 pt for Rune's per-part whole-pixel snapping at fractional scale |
| `23be756` | 2026-12-11 | `view/top_bar.rs`, `view/controls.rs` | Icon-only capsule chips: `radius(7)` + `px(10)` on an `h(36)` chip → box wider than tall, glyph not centred in a circle; clear chip sat *outside* the text field; field text ran under it | Rounded-parent rule: `radius = height/2`, icon-only chips `w(height)` (full circles); field restructured as one grouped pill, clear chip inside its right edge, tests assert chip vertically centred in field at 1280/390/320 pt |
| `6dc8621` | 2026-12-11 | `view/detail/media.rs`, `sheet.rs` | Centred affordances (gated/failed media cards) were covered by the sheet scrim or floated under it; centring had to be on "media bounds ∩ uncovered area", not the window | Hand-computed absolute centring on the intersected rect, mounted after the sheet; rect+press tests |
| `816ccb3` (initial import, 2026-12-10 era) | — | `view/controls.rs` | — | Baseline, already correct: `slider_control` = `items_center` + grow fill/rest, **no knob element**; toggle knob `absolute(inset, inset)` with `inset = (track_h − knob)/2`, `knob_x = track_w − knob − inset` when on. Never changed since except width parameterization (`4cc9217`, compact 80 pt video volume) |
| `ff2cd5d` | 2026-12-10 | `view/detail/sheet.rs` | Sheet drag handle needed centring inside a full-width row | `row().w_full().justify_center()` wrapper (correct idiom, added as feature work, not a fix) |

### Quoted hunks (short)

`c19d405` — the exact cause/fix statement, verbatim from the commit:

> Caption pill is now the glyph cluster expanded by equal padding (12pt in the
> 44 band) derived from the reported inset against Rune's caption constants,
> instead of inset-wide shifted 6pt (24/12pt asymmetric on Windows).

```diff
+    // The pill is the glyph cluster expanded by the same padding on
+    // every side: ... The old `width = inset, shifted 6 pt inward` put
+    // that centre 6 pt off the glyphs' (Windows 3-button: 24 pt of glyph
+    // padding inside, 12 pt outside).
+    let pad = ((pill_h - CAPTION_GLYPH) / 2.0).max(0.0);
+    let (pill_w, edge_pin) = match caption_layout(inset) { … }
-        .w(inset)
+        .w(pill_w)
-        pill.pin(None, Some(safe_top + top_off), Some(safe_right + 6.0), None)
+        pill.pin(None, Some(safe_top + top_off), Some(safe_right + edge_pin), None)
```

`23be756` — circular-button fix:

```diff
         .center()
-        .radius(7.0)
+        .radius(height / 2.0)
 …
+    if tail.is_none() {
+        chip = chip.w(height);      // icon-only: full circle, centred glyph
+    } else {
+        chip = chip.px(CAPSULE_CHIP_PX);
+    }
```

`6dc8621` hand-centring idiom (also `copy_menu.rs:42`, `tag_menu.rs:45`):

```rust
let x = safe_left + ((content_width - card_w) / 2.0).max(0.0);
```

### runebooru docs (app-side folklore, not upstream)

`docs/notes/rune-working-guide.md` (the team's own field notes) records the traps:

- **L23–27:** "`El::align_y(Align)` aligns **text lines inside a text element**,
  not flex children. It is the single easiest way to make a UI look broken:
  rows using it put every child at `y = 0`. Flex cross-axis is
  `.items_center()`… Main axis is `.justify_center()`…" and "`.center()`
  centers both axes".
- **L33–34:** "`padding` is all four sides… A 32 pt text field with `py(7)`
  centers a 15 pt line; without vertical padding the line sits at the top."
- **L368–369:** "--tree is the layout oracle… Use it to prove centering/overflow
  instead of eyeballing."
- **L419–423:** "The reusable slider is `slider_control`… Rune core still has
  no slider widget."
- `controls.rs:548-553` (current): caption-layout tolerance exists because
  "Rune snaps each part to whole pixels at the window scale, which moves a
  row's total by ~1 pt on fractional scales."

**Negative results (checked, nothing found):** no runebooru commit mentions
tab underlines (the app has no tab strip), avatar stacks, or a slider-knob
position fix — `5be0f01` ("glide the seek bar/knob") is about *temporal*
gliding between position samples, and its "knob" is the fill edge, not an
element. `git log -S 'align_y'` over all history: no commit ever touched
`align_y` in app code (it appears only in the working guide as a warning).

---

## 2. Starsync current instances (code-measured)

Snap trees: `/tmp/opencode/shell-library.json` (2026-12-17 00:48) and
`/tmp/opencode/q6-minimal.json`. The relevant functions are byte-identical at
HEAD (`ae88a11`) to the snap-era code (verified by `git show` md5 comparison
for `strip_tab`; `volume_bar`/`capsule` unchanged in substance). Trees are
scale 1; offsets are in points and scale-invariant in pt.

### 2a. Tab underline — `src/view/party.rs:312-346` (`strip_tab`)

```rust
el().key(key)                       // row (el() is a row), .px(12), .h_full()
    …
    .child(
        col()
            .gap(4.0)
            .items_center()         // ← cross-axis only: horizontal in a col
            .child(text(tab.label()) …)
            .child(el().key("…-underline").w(if selected {22.0} {0.0}).h(3.0) …),
    )
```

Measured rects (Library tab, selected):

| Element | rect [x, y, w, h] | centre |
|---|---|---|
| `tab-library` | [76, 0, 73.48, 60] | x 112.74 |
| inner col | [88, 0, 49.48, 60] | x 112.74, **h 60 (stretched)** |
| text "Library" | [88, 0, 49.48, 17.5] | x 112.74 |
| `tab-library-underline` | [101.74, 21.5, 22, 3] | **x 112.74, y-centre 23** |

- **Horizontal: centred exactly.** Underline centre = text centre = tab centre
  = 112.74. `items_center()` on the col does its one job.
- **Vertical: broken.** The col is stretched to the full 60 pt strip height by
  its row parent (default `align-items: normal` → stretch), and its main-axis
  (vertical) packing is the default flex-start, so the stack sits at y 0…24.5.
  Stack centre 12.25 vs strip centre 30 → **17.75 pt too high**; the underline
  centre (23) is 7 pt above strip centre. Visible in `shell-library.png`:
  both tab labels hug the top edge of the strip while the 48 pt avatar beside
  them is centred.
- **Flutter spec being ported** (`party_strip.dart:416-448`): `Stack(alignment:
  Alignment.center)` around `Column(mainAxisAlignment: MainAxisAlignment.center)`
  with a 3 pt top spacer, inside a 60 pt `SizedBox`. The port dropped both
  the main-axis centring and the spacer. App-side fix is one call
  (`.justify_center()` on the col, or `.center()`), but nothing in the code
  signals that `items_center()` alone was insufficient — the author clearly
  believed centring was handled.
- **Caveats / unverifiable:** (i) If the owner's windowed observation was
  *horizontal*, code+tree contradict it at scale 1. Remaining candidate causes
  I cannot test read-only: glyph-ink vs advance-box asymmetry (`--tree` rects
  are layout boxes; there is no ink-bounds data — "Library" advance width
  49.48 includes side bearings), transient offset during the 320 ms underline
  width animation (code comment at party.rs:309-311 already flags this as
  unverified), or fractional-scale snapping. (ii) The w700/w500 weight switch
  changes text width on selection change; centred-by-construction in steady
  state either way.

### 2b. Minimal volume slider — `src/view/session.rs:191-233` (`volume_bar`), `:181-187` (`capsule`), `:752-754` (call site), `:89-94` (`glass`)

```rust
fn capsule(children: Vec<El>) -> El {
    let mut capsule = glass(14.0).padding(4.0).gap(2.0);   // glass(): NO items_center
    …
}
left_children.push(
    el().px(2.0).child(volume_bar(s, …, 72.0, "volume-bar")),   // ← wrapper, NO alignment
);
// volume_bar: el().w(72).h(16).items_center().child(track h5 w_full)  ← centres track in its own 16 box
```

Measured rects (`q6-minimal.json`):

| Element | rect | centre y |
|---|---|---|
| capsule (`#0`) | [12, 630, 248, 46] | 653 |
| volume icon glyph | [148, 639.25, 22, 27.5] | 653 |
| wrapper (`#4`, unkeyed) | [180, 634, 76, **38**] | 653 (stretched to content height) |
| `volume-bar` | [182, **634**, 72, 16] | 642 |
| track (`#0`) | [182, 639.5, 72, 5] | **642** |

- **Track centre is 11 pt above the capsule/icon centre** (642 vs 653).
  Mechanism, step by step: `capsule()`/`glass()` never set `items_center`, so
  the capsule row packs cross-axis with the default `normal`/stretch. The
  unkeyed `el().px(2.0)` wrapper has auto height → stretched to the full
  content height (38). Inside the wrapper (also default alignment), the
  `h(16)`-explicit `volume-bar` cannot stretch, so it anchors to cross-start
  (top, y = 634). `volume_bar`'s own `.items_center()` then correctly centres
  the 5 pt track within its 16 pt box (639.5 = 634 + (16−5)/2 ✓) — one level
  too late. Visually (`q6-minimal.png`): the purple track aligns with the top
  of the speaker icon.
- **There is no knob.** `volume_bar` is runebooru's `slider_control` copied
  verbatim in structure (grow(fill)/grow(rest) track, drag `x / drag.w` over
  the full outer box). The Flutter original (`controls/volume.dart:183-238`)
  is a 24 pt-high box, track at `height/2`, **thumb circle r5 at
  `(x(volume), height/2)`**, inside a centred row. So the port has two
  divergences: missing thumb, and track top-pinned via the wrapper.
- **Control instances (correct, same codebase):** player-panel volume
  (`session.rs:2043`) is a direct child of `row().h(36).items_center()` —
  centred. Settings sliders (`settings.rs:153ff`) likewise (`control` row
  `items_center`, slider direct child). The bug is specifically the
  alignment-less intermediate wrapper — grep confirms exactly one such
  wrapper (`el().px(2.0).child(volume_bar…))` at session.rs:753, and it is
  the broken one.
- Drag mapping is consistent with the track (both span the full 72 pt outer
  box, no padding inside `volume_bar`), so no horizontal offset exists to
  report; the `px(2)` is on the wrapper outside the drag element.

### 2c. Pattern count in starsync

- Broken: `strip_tab` (party.rs:312, ×2 tabs via one fn), Minimal volume
  wrapper (session.rs:753). **2 sites, 1 mechanism.**
- Correct controls: panel volume, settings `slider_row` family.
- Not counted: Minimal timeline canvas (`session.rs:909ff`) — position line
  and chapter dots are canvas-drawn (dots at `cy = 0` top edge by design,
  mirroring Dart's painter; I did not verify dot placement against the Dart
  painter, and it is not a flex-centring issue).

---

## 3. Upstream Rune at pin `f1e6c9abc` — how centring is supposed to be expressed

All citations are pin-relative `file:line`.

### 3.1 The alignment API surface

| API | Semantics at pin | Citation |
|---|---|---|
| `.items_center()` / `.center_y()` | `align-items: center` — **cross-axis only**. In a `row()` that's vertical; in a `col()` that's horizontal. `center_y` is a pure alias with the same semantics | `crates/rune/src/el/layout/spacing.rs:32,46` |
| `.justify_center()` | `justify-content: center` — **main-axis only** | `spacing.rs:85` |
| `.center()` | Both axes (`align_items CENTER` + `justify_content CENTER`) | `spacing.rs:33-36` |
| `.self_center()` | Per-item cross-axis override (`align-self`) | `spacing.rs:58` |
| defaults (no calls) | `align_items: NORMAL`, `justify_content: NORMAL` → stretch cross / flex-start main in flex containers | `crates/rune-layout/src/style/mod.rs:91-93`, `crates/rune-layout/src/types/style.rs:105-110` |
| `.align(Align)` | Text only: horizontal alignment of lines inside a text element | `crates/rune/src/el/text.rs:158` |
| `.align_y(Align)` | Text only: vertical alignment of a text element's/`text_input`'s lines in its content box; **setter silently no-ops on non-text elements** (`if let Some(t) = &mut e.text`) | `text.rs:183ff` |
| `.absolute(x, y)` / `.pin(…)` | Out-of-flow, inside parent's **padding box** (parent is relative by default, `el.rs:429-431`) | `crates/rune/src/el/layout/place.rs:388ff` |
| `el()` / `row()` / `col()` | `el()` = row; every element is flex, shrink 0, border-box | `crates/rune/src/el.rs:446-460` |

`docs/api-index.md` entries are one-liners: `El::center` (L98, no description),
`center_y` "Centre children on the cross axis" (L99), `items_center` (L355),
`justify_center` "Centre children on the main axis" (L363). There is **no
row/col → axis mapping table**, no statement that alignment must be set at
every container level, and no warning that `align_y` on a container is a
silent no-op. The word "cross/main" is CSS vocabulary an agent must already
know how to bind to `row`/`col` — and `center_y`'s name actively suggests
"vertical", which is true in a row and false in a col.

### 3.2 Sliders: no widget, three incompatible hand-rolled styles

There is **no slider/skrubber widget** in `rune`, `rune-kit`, or `tok` at this
pin (grepped `pub fn slider` across `crates/`). `role("slider")` +
`range_value`/`on_step`/`on_set_value`/`on_drag` is accessibility + keyboard +
raw drag plumbing the app must wire itself. The three in-tree styles:

1. **Upstream example** `examples/video-player/src/main.rs:189-274`: fixed
   `WIDTH` const; track `absolute(0, (SCRUB_H-TRACK_H)/2)`, knob
   `absolute(progress*(WIDTH-KNOB), (SCRUB_H-KNOB)/2)`, fill
   `size(KNOB/2 + progress*(WIDTH-KNOB), TRACK_H)`, drag inverse
   `(x − KNOB/2) / (WIDTH − KNOB)`. Correct, but: fixed width only (does not
   survive `grow`/responsive width — the knob math needs the laid-out width,
   which `view` doesn't have), and the knob-half travel inset must be
   re-derived by every adopter in both directions (place + drag).
2. **Upstream crate** `crates/rune-knobs/src/rows.rs:197-248`: fill row
   `absolute(0,0).w_frac(frac).h(ROW)` with a 3 pt handle as last flex child,
   vertically centred by `mt(6.0)` on a `ROW-12` handle — manual margin
   centring. (Its segmented options, `rows.rs:293ff`, do use `.center()`
   with explicit `h(22)` — correct, but buried in knob-panel code.)
3. **App style** (runebooru `controls.rs:61-160`, copied into starsync
   `volume_bar` and starsync `settings.rs:153ff`): `items_center` 16 pt box +
   grow(fill)/grow(rest) track, **no thumb**, drag `x/drag.w`. This is the
   style an agent porting from runebooru naturally reaches for — and it has
   no knob to centre, which is how the Flutter thumb got lost.

Would an agent reading docs/examples produce correct centring on first try?
For a *fixed-width* scrubber copied from video-player, yes. For a responsive
volume slider in a capsule row (the actual task), the agent must compose:
pick a style (none matches), know the wrapper needs its own alignment, and
derive drag-inverse math. Starsync's agent (me, earlier) composed style 3
correctly *inside* the slider and failed at the wrapper — the failure is at
the composition seam, which no example covers.

### 3.3 Tabs/underlines and text measurement

- **No tab-underline or tab-strip example exists** in `examples/` (grep
  `underline` hits only a rich-text span demo). There is a headless tab strip
  in `crates/rune-headless/src/tab_strip.rs` (a11y-tree widget, not paint
  guidance for a hand-drawn underline).
- **No public text-measurement API** in `docs/api-index.md` (only
  `El::advance_in`, text.rs:396, for shaping a run). So "underline centred
  under label" can only be expressed via flex (`col().items_center()` —
  which starsync did, correctly, horizontally), never via measured label
  width. And flex centres layout boxes, not glyph ink; `--tree` exposes only
  layout rects, so ink-vs-box discrepancy is **unverifiable from tooling** —
  an agent cannot even measure the thing a human eyeballs.
- **Scale snapping:** runebooru's caption code tolerates ±2 pt because Rune
  snaps layout parts to whole device pixels at fractional scale
  (`controls.rs:548-553`). Hand-computed absolute centring (styles 1–2 above)
  inherits ~0.5–1 pt drift at fractional scales; flex centring does not.
  (Claim sourced from runebooru's pinned-literal tests, unverified by me at
  the pin — flagged.)

### 3.4 Trap catalogue (pin-cited)

1. **Cross/main axis depends on container direction**; `items_center` in a
   `col()` centres horizontally (spacing.rs:46). Names `center_y`/`align_y`
   encode the wrong intuition in half the cases.
2. **`align_y` on a container silently does nothing** (text.rs setter guard).
   Plausible agent choice for "centre children vertically"; compiles, no
   warning, no effect. (runebooru's working guide L23-24: "rows using it put
   every child at y = 0" — from experience.)
3. **Defaults are stretch/flex-start** (rune-layout style/mod.rs:91-93), and
   `h_full()`/explicit heights defeat a parent's `items_center` for that
   element's *contents*: centring must be redeclared at each level. Neither
   starsync bug carries any local signal — both files read as "centring
   handled" (`.items_center()` is present in both widgets!).
4. **Absolute = padding box** (place.rs:388): hand-centring math that assumes
   border box is off by the padding. runebooru's toast helper documents this
   explicitly because it bit once (`controls.rs:494-498`).
5. **No responsive knob-slider recipe**: upstream example is fixed-width;
   grow-based style has no thumb; `w_frac` style needs manual `mt` centring.
6. **No ink bounds in `--tree`**: centring verification is limited to layout
   boxes (runebooru guide L368-369 recommends `--tree` anyway — it would have
   *caught* both starsync bugs, since both are box-level).

---

## 4. Draft upstream issue (for owner review — not posted)

> **Title:** Layout centring traps: cross/main-axis defaults silently top-pin
> content at every unaligned container level (no slider/tab recipes)
>
> **Summary**
>
> Two shipped widgets in a downstream app were visibly off-centre in the
> ordinary way — content pinned to the top of its strip/capsule — while the
> code contained `.items_center()` in both places and read as correct. The
> mechanism is Rune's defaults plus one composition rule that is nowhere
> documented: alignment does not propagate through intermediate containers,
> and an explicit/full height re-anchors to cross-start. A second, older app
> (runebooru) already fixed the same defect class twice more (a backdrop pill
> 6 pt off its glyphs; icon buttons not centred in their circles) and keeps
> the explanations in its own working notes because upstream docs don't cover
> them. We are filing for discoverability fixes, not behaviour changes.
>
> **Reproduction pattern (Rune terms, pin `f1e6c9abc`)**
>
> Tab (label + underline in a 60 pt strip) — horizontally centred, vertically
> top-pinned by 17.75 pt:
>
> ```rust
> el().h_full().px(12.0).child(          // row, height 60 from h_full/stretch
>     col().gap(4.0).items_center()      // cross-axis (horizontal) only
>         .child(text("Library"))
>         .child(el().w(22.0).h(3.0)),   // underline
> )
> // Measured (--tree): text+underline centres x coincide exactly (112.74);
> // stack occupies y 0..24.5 of 60 → centre 12.25 vs 30 expected.
> // col is stretched to h60 by its row parent; main-axis packing defaults
> // to flex-start (rune-layout style/mod.rs:91-93). Needs .justify_center().
> ```
>
> Volume slider in a capsule row — track 11 pt above capsule centre:
>
> ```rust
> // capsule row: glass().padding(4) — no items_center anywhere above
> el().px(2.0)                                   // wrapper: stretches to content h38
>     .child(volume_bar)                         // .w(72).h(16).items_center() — centres
>                                                //   the track inside its own 16pt box ✓
> // Measured: track centre y=642, capsule/icon centre y=653 (−11pt).
> // The wrapper's default alignment top-pins the fixed-height slider.
> ```
>
> **Expected vs actual:** both centring operations the author wrote
> (`.items_center()` on the col; `.items_center()` on the slider) work —
> inside their own boxes. The *placement of those boxes* is start-anchored
> because no alignment is set on the containing row/wrapper, and the defaults
> are stretch/flex-start. Nothing warns; the code looks finished.
>
> **Evidence**
>
> - starsync (Rune port, pin `f1e6c9abc`): `strip_tab` (party.rs:312) and the
>   Minimal volume wrapper (session.rs:753) — 2 sites, same mechanism;
>   measured offsets −17.75 pt (vertical, tab stack) and −11 pt (volume
>   track) from headless `--tree` rects. Direct-child sliders in
>   `items_center` rows in the same app are correct (control cases).
> - runebooru fix commits: `c19d405` — caption pill centred on glyph cluster
>   instead of inset box shifted 6 pt (24/12 pt asymmetric padding);
>   `23be756` — icon chips made true circles (`radius = h/2`, `w = h`) so the
>   glyph centres; both with rect-asserting tests. Its working guide
>   (`docs/notes/rune-working-guide.md:23-27,33-34`) documents `align_y`
>   text-only semantics as "the single easiest way to make a UI look broken".
> - Upstream at this pin: `items_center`/`center_y` = cross-axis only
>   (`spacing.rs:32,46`); `center()` = both axes (`spacing.rs:33`); defaults
>   `NORMAL` (`rune-layout/src/style/mod.rs:91-93`); `align_y` no-ops on
>   containers (`el/text.rs:183ff`); `absolute` is padding-box
>   (`el/layout/place.rs:388`); `docs/api-index.md` L98/L355/L363 give
>   one-liners with no row/col axis mapping. No slider widget exists;
>   `examples/video-player` hand-rolls fixed-width knob travel math, and no
>   tab-underline example exists.

**Proposed improvements (in rough order of leverage)**

1. **Docs: a "Centring" section** (api-index / layout docs) with the axis
   table — `row`: justify = horizontal, items = vertical; `col`: swapped —
   plus the two rules: (a) alignment is per-container and does not propagate
   through wrappers; (b) defaults are stretch/flex-start, so a full-height
   container's contents start-anchor unless the *inner* container centres on
   its main axis. Show the tab and slider-in-capsule patterns above as
   worked examples, including the wrong versions.
2. **Warn or no-op-loudly on `align_y`/`align` applied to non-text elements**
   (debug assert or documented panic in debug builds). Today it compiles and
   does nothing — the highest-expected agent mistake.
3. **A responsive slider recipe or helper**: either a `tok`/kit slider widget
   (track + thumb centred by construction, drag-inverse handled, works at
   `grow` widths) or an example with a *fluid* width that derives knob x from
   laid-out width (e.g. via `on_layout`) instead of a fixed `WIDTH` const.
   Specify whether the grow-fill (no-thumb) style is sanctioned upstream.
4. **A centred-overlay primitive** for the recurring "card centred on rect R"
   pattern (currently hand-computed `x = left + (w − card_w)/2` in at least
   runebooru's copy/tag menus and `6dc8621`'s affordances; padding-box
   semantics of `absolute` make hand math error-prone).
5. **Layout-box debug overlay in `--snap`** (or ink bounds in `--tree`):
   both starsync bugs were invisible in code review but trivial in `--tree`
   rects; a drawn-boxes mode would move that check into the snapshot gate
   agents already run. Ink bounds would additionally cover the
   advance-box-vs-glyph case, which `--tree` cannot express today.

*Marked as guesses/needs maintainer input:* whether `NORMAL` defaults should
stay (CSS parity argues yes — this proposal is deliberately docs/examples/
tooling only); whether a slider widget belongs in `tok` or stays app-side;
whether `align_y` should debug-panic or merely be documented harder.

---

## Hypotheses checked and rejected

| Hypothesis | Outcome |
|---|---|
| Tab underline horizontally mis-centred (owner symptom (a) as literally phrased) | **Rejected at scale 1**: underline/text/tab centres all 112.74 in `--tree`. Vertical top-pinning (−17.75 pt) is the measured defect. Glyph-ink asymmetry remains possible but is unverifiable from layout rects (§2a caveats) |
| Slider fill/track horizontal misalignment (fill edge ≠ drag position) | **Rejected**: fill, track and drag all span the same 72 pt box in both code and tree; the offset is vertical (−11 pt) plus the missing thumb vs Flutter |
| Scale-factor rounding as primary cause of either starsync offset | **Rejected as primary**: offsets are 11–18 pt at scale 1, two orders above device-pixel snapping (~0.5 pt at scale 1). Fractional-scale drift (~±1 pt, runebooru caption tolerance) is real but separate |
| runebooru fixed a slider-knob centring bug (owner's recollection, literal) | **Rejected literally, confirmed in mechanism**: runebooru's slider never had a knob element; its two centring fixes are the caption pill (`c19d405`) and circular capsule buttons (`23be756`) |
| `align_y` misuse caused either starsync bug | **Rejected**: neither site calls `align_y`; both call the correct-per-box `items_center`, one container level short |

## Unverifiable / out of scope

- Owner's windowed observations (screenshots in the spawning session) were not
  accessible; §2 is code + scale-1 snap trees. Fractional-scale behaviour was
  not measured (no builds run, per brief).
- Glyph-ink vs advance-box centring at the pin: no ink-bounds API found in
  `docs/api-index.md`; cannot confirm or refute a residual ~1–3 pt horizontal
  ink offset for the tab underline.
- Whether upstream video-player's fixed-width scrubber math is intended as
  *the* recipe (no prose says so — inferred from absence of alternatives).
- Starsync fixes are **not** applied (read-only brief); app-side fixes would
  be: `.justify_center()` (or `.center()`) on the tab col, and
  `.items_center()` on the volume wrapper (or dropping the wrapper), plus
  deciding the thumb question against the Flutter spec.

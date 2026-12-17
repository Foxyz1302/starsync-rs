# Identifying local media

Files → Match with AniList sends up to 25 unmatched series/season and
movie titles from the current view. Opening a folder alone does not
search. Lookups run serially, spaced at least 2.2 seconds apart, and
stop on failure. Each batch skips titles already reviewed in this run.
A unique exact title or synonym must agree with format, season hints
and any known year to be applied automatically.

To search another title or choose between remakes, open a show and
select the season, or open a movie's details. Choose Identify with
AniList or Change match. Use local artwork removes the match. The
episode offset changes displayed numbers and streaming episode titles.
It never changes file ordering, queue references or history keys.

The device stores selections in file-anilist.json beside settings.
Public artwork is cached under anilist in the cache directory. The
view falls back to existing frame thumbnails while loading or offline.
Cached matches may request missing images from the AniList CDN.

Compared the headless anilist-demo and Files tests with Flutter's
library_view.dart and show_matcher.dart and poland4000's matcher.
Search is explicit. Folder-specific overrides, automatic sequel
traversal and AnimeFlow numbering are separate work. Provider tests
use loopback HTTP and cached synthetic artwork.

For an optional production check, run
`bash scripts/cargo.sh test --locked -p starsync -- live_anilist_lookup_and_artwork --ignored`.
It queries a fixed public series and decodes the cover and banner in
a temporary directory. No user library or account is involved.

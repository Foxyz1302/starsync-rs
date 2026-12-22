# Starsync (Rune port)

Rune port of the owner's released Flutter app Starsync — watch videos
together in sync, each on your own screen. Desktop first; Android later.

Skeleton stage: one state, one view, one input (see `src/main.rs`).
Start with `AGENTS.md`.

## Download a desktop build

Open **Actions → Desktop builds**, choose a successful run for the commit
you want, and download the Linux x64 `.tar.gz` or Windows x64 `.zip` under
**Artifacts**. Sign in to GitHub to download. Both archives contain the
desktop client and the dedicated server. Extract the whole folder before
running the client. Linux needs the [system libmpv library](packaging/linux/README.md#prerequisites).
Windows includes `libmpv-2.dll` beside the executable. The MSVC build
requires the Microsoft Visual C++ x64 runtime (`VCRUNTIME140.dll`).

These unsigned development builds are kept for 14 days. GitHub builds
pushes to `main` and `build/**` branches. Contributors with write access
can also select **Run workflow** and choose a branch.

### Update from GitHub Actions

In **Settings → Updates → More**, choose **Actions** to follow successful
**Desktop builds** pushes to this repository's `main` branch. StarSync checks
when selected, at launch and every four hours. **Check now** refreshes the
offer. **Update and restart** replaces the packaged desktop, server and
supporting files. Close a separately running server before updating.

Actions is opt-in. These development builds are unsigned. The app trusts
GitHub and this repository's workflow, matches the run number, commit and
platform, and checks the exact file size and SHA-256 from GitHub before
extracting. Stable and Dev still require publisher signatures. Config
mirrors do not apply to Actions.

Checking uses public metadata. To install, put [GitHub CLI](https://cli.github.com/)
on PATH and sign in with `gh auth login` for github.com. Use a writable
extracted Linux or Windows x64 package. StarSync streams the archive through
`gh` without storing a GitHub token.

For a one-off CLI check or install, use the desktop executable with
`--check-update --actions` or `--upgrade --actions`. Without `--actions`,
the CLI uses its usual signed feed. The separate Python update scripts
still use signed feeds.

## Import a Flutter desktop profile

Close both apps. Before launching Starsync RS for the first time, run
the following command with the directory containing your Flutter
`settings.hive` and other boxes. For a named Flutter profile, use
`profiles/<name>/hive` inside the app support directory.

```sh
starsync-rs --import-flutter-profile "/path/to/hive"
```

Use only a trusted profile. The import includes player and appearance
settings, custom shader paths, profile name, colour and avatar, recent
servers, links and previews (including any private URLs), folders,
recent files, local watch history and Jellyfin audio/subtitle preferences.
It leaves the sync client identity and yt-dlp cookie settings separate.

To also copy saved server passwords and Jellyfin accounts, including
tokens and the Jellyfin device ID, append `--include-sign-ins` on the
**first import**. These values are stored in plaintext in the native
settings and accounts files. Created files use mode 0600 on Unix.

The command reads Flutter boxes without changing them and exits before
opening a window. It creates missing files in the Rust data directory
(`$XDG_DATA_HOME/starsync`, normally `~/.local/share/starsync`, or
`%APPDATA%\Starsync` on Windows). It skips each existing file in full,
including files created by a previous launch or import. To replace a
store, back it up and move it aside while both apps are closed.

Corrupt frames, unsupported Hive types and boxes over 32 MiB stop
conversion before installation. Unsupported settings and malformed
individual JSON entries are skipped. Each file is installed separately.
If writing fails partway through, fix the error and rerun the command.

## Bilibili playback and subtitles

Open a Bilibili link in Direct mode or as the Through me sender. For
seekable HTTP media, Starsync requests bounded byte ranges with separate
headers for audio and video. In **Player settings → Subtitles & audio →
Subtitles**, look for English and Chinese tracks, including Bilibili AI.
The tracks available to yt-dlp depend on the video and your sign-in.
Relay guests can also receive a shared translation as described below.

If Chinese captions are available without English, the **Through me**
sender starts translating automatically. In Direct mode or to retry,
select **English · Translate Chinese locally**. Starsync sends caption text to Ollama at
`127.0.0.1:11434`. Install `qwen3.8-27b:latest` locally or set
`STARSYNC_TRANSLATION_MODEL` to another installed local model that
supports structured JSON output.

The first four cues appear as soon as they are translated. Starsync
selects English and adds later batches to the same track during playback.
Reopen Subtitles to check progress. If you seek ahead of the translation,
captions will appear when it catches up. Select Off, pick another track
or change media to cancel. Ollama may finish the current batch.

Starsync saves completed English subtitles as local SRT files under
`bili-translations` in its cache directory. Reopening the same Chinese
captions with the same model name automatically selects the cached track
without calling Ollama. English captions supplied by Bilibili take
priority. Delete the cache folder to clear translations. Original and
partial tracks are temporary.

### Sharing English subtitles

On a supporting server, select **Share translation with room** in
Subtitles while translating or after loading a cached translation. This
sends the translated text and timing to everyone using a compatible
client, including people who join later. Sharing starts off for each
video. The source captions, browser cookies and model stay local.

Guests see the translation automatically when the first cues arrive,
including when they join late. If a viewer already chose Off or a
different track for this video, that choice sticks. They can select
the room translation in Subtitles at any time. Guests need neither
Ollama nor a Bilibili sign-in to receive the translation.

The server keeps the latest track in memory for the current video,
even if its publisher disconnects. Choose **Stop sharing translation**
to withdraw it. Changing videos or restarting the server also clears
the track. One viewer publishes at a time. The limit is 8,192 cues and
512 KiB of dialogue. Older clients and servers continue using protocol
17 without this optional feature.

## HDR video on Linux

On Wayland, Starsync automatically switches its existing window to HDR10
while showing PQ video. Controls and subtitles stay in the same window.
Returning to SDR video or leaving playback restores SDR. This requires
a 10-bit DMA-BUF export/import path and a Vulkan surface offering BT.2020
PQ. The compositor handles display mapping. HLG stays on the SDR path.

To expand SDR highlights, turn on **Player settings → Picture → Inverse
tone mapping**. This preference defaults to off, applies immediately and
works with Anime4K. The video shader leaves shadows and midtones alone
and gradually boosts highlights up to 600 nits. Subtitles composited by
mpv are part of the video. Native PQ and HLG bypass the effect.

Set `STARSYNC_HDR=0` before launch to keep mpv's SDR tone mapping.

# Starsync (Rune port)

Rune port of the owner's released Flutter app Starsync — watch videos
together in sync, each on your own screen. Desktop first; Android later.

Skeleton stage: one state, one view, one input (see `src/main.rs`).
Start with `AGENTS.md`.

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

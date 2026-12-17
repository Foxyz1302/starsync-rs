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

## Bilibili playback and subtitles

Open a Bilibili link in Direct mode or as the Through me sender. For
seekable HTTP media, Starsync requests bounded byte ranges with separate
headers for audio and video. In **Player settings → Subtitles & audio →
Subtitles**, look for English and Chinese tracks, including Bilibili AI.
The tracks available to yt-dlp depend on the video and your sign-in.
Relay guests receive audio and video only.

If Chinese captions are available without English, select **English ·
Translate Chinese locally**. Starsync sends caption text to Ollama at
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
partial tracks are temporary. No subtitles are sent to the room.

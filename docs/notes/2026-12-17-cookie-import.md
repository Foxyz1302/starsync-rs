# Web link cookies and Zen

In **Settings → Library & accounts → Web links**, choose **From a browser…**.
Click the browser selector to cycle from Firefox to **zen**. Leave the
profile blank for the installed default, or enter a Zen profile name or
an absolute profile directory. Choose **Use**. Each new preview or playback
request uses the chosen source. A request already in progress keeps its
current inputs.

Zen uses yt-dlp's Firefox reader. Starsync resolves the profile from
`profiles.ini` and passes the directory to yt-dlp. An install-specific
default takes precedence over the older profile flag. When installation
defaults disagree, choose a profile explicitly. Linux lookup covers
the XDG config directory, legacy `~/.zen` and Zen Flatpak directories.
Windows lookup uses `%APPDATA%\zen`. Browser selection requires yt-dlp
to have access to the selected profile.

**From a file…** accepts a Netscape export, a JSON array or a JSON object
with a `cookies` array up to 8 MiB. As in Flutter's settings_tab.dart,
the picker imports all sites in the export. Only choose a file you trust.
The private Netscape copy is stored as `yt-dlp/imported-cookies.txt`
beside the app's other data. Each yt-dlp run gets a temporary copy for
its updates. Files use mode 0600 on Unix. Choosing a browser or using
**Remove cookies** deletes the managed copy. Original exports remain
where you saved them. Keep those files private.

## Verification

The headless scenes `settings-library` and `settings-zen` show the
collapsed and expanded settings. Compared with Flutter's
`YtDlpCookieSettings` and `_CookieBrowserDialog`, this keeps the Rune
inline editor and cycling selector. Use the file picker for imports.
Drag and drop remains outside this change.

Run the optional `synthetic_zen_and_json_import_reach_local_media`
test with yt-dlp and Python 3 installed. It checks a language preference
against a loopback media fixture using only disposable data. The separate
`zen_installation_resolves_to_an_existing_directory` test requires a
local Zen installation and checks only profile metadata.

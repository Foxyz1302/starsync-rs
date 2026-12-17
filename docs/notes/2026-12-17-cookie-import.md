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

File imports, private storage, site counts, migration and removal use
upstream's importer. An invalid Zen profile leaves a previous file
selection in place. Switching sources refreshes existing resolvers.

The opt-in installation test reads only the Zen profile registry.
The loopback test uses installed yt-dlp with a disposable test profile
and the upstream JSON importer. Both send a synthetic language preference
to the test server. Run them via
`bash scripts/cargo.sh test -p starsync -- zen --ignored --test-threads=1`.

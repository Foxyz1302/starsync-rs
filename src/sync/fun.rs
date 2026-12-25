//! Easter egg: a tiny terminal-screen toy for the chat.
//!
//! When someone types `!run` (optionally followed by a message) in room
//! chat, the app pops open a fresh terminal window whose only purpose is
//! to "install" that message on screen: it prints the text, then one dot
//! every half second for [`DOT_COUNT`] dots, and exits. It is purely
//! visual fun — it does not touch sync, playback, room state or the wire
//! protocol. The coordinator spots the command, queues the display text
//! via [`run_message`], and the UI layer calls [`launch_run_terminal`]
//! once the coordinator tick hands the request back.

use std::process::{Command, Stdio};

/// Chat command that opens the easter-egg terminal screen.
pub(crate) const RUN_COMMAND: &str = "!run";
/// Number of dots printed after the message (one every 500 ms).
const DOT_COUNT: u64 = 5;

/// Recognize the [`RUN_COMMAND`] chat text and return the line to display.
///
/// Returns `None` for ordinary chat. `!run` by itself (or with only
/// whitespace after it) yields the default "Installing kernel module"
/// message; `!run <text>` displays `<text>` trimmed. The command must be
/// the whole prefix, so `!runner` is just chat, while `!run` followed by
/// whitespace (including a newline) is accepted.
pub(crate) fn run_message(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix(RUN_COMMAND)?;
    if rest.is_empty() {
        return Some("Installing kernel module");
    }
    let first = rest.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let custom = rest.trim();
    if custom.is_empty() {
        Some("Installing kernel module")
    } else {
        Some(custom)
    }
}

/// Replace control characters (newlines, escapes, NULs, …) with spaces so
/// the terminal display can only ever print plain text: no ANSI escapes,
/// cursor tricks or shell line breaks sneak in from the chat message.
fn clean_message(message: &str) -> String {
    message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Open a new Windows console window and show the message there.
///
/// The PowerShell script gets the sanitized message through the
/// `STARSYNC_FUN_MSG` environment variable (never interpolated into the
/// command line), prints it, then writes [`DOT_COUNT`] dots. Spawning is
/// done on a background thread so a missing/slow shell never blocks the
/// UI; failures only log to stderr.
#[cfg(windows)]
pub(crate) fn launch_run_terminal(message: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let message = clean_message(message);
    let script = format!(
        "[Console]::Write($env:STARSYNC_FUN_MSG); 1..{DOT_COUNT} | ForEach-Object {{ Start-Sleep -Milliseconds 500; [Console]::Write('.') }}"
    );
    let spawned = std::thread::Builder::new()
        .name("fun-hello".to_owned())
        .spawn(move || {
            if let Ok(mut child) = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .env("STARSYNC_FUN_MSG", &message)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn()
            {
                let _ = child.wait();
            }
        });
    if spawned.is_err() {
        eprintln!("starsync: could not open the terminal for {RUN_COMMAND}");
    }
}

/// POSIX single-quote shell escaping (`'` becomes `'\''`).
#[cfg(not(windows))]
fn sh_single_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Build the self-deleting `/bin/sh` script behind the terminal screen.
///
/// The script removes itself first (`rm -f -- "$0"`), prints the quoted
/// message without executing any of its characters, then sleeps and
/// prints a dot [`DOT_COUNT`] times before exiting.
#[cfg(not(windows))]
fn run_script_body(message: &str) -> String {
    let mut body = format!(
        "#!/bin/sh\nrm -f -- \"$0\"\nprintf '%s' {}\n",
        sh_single_quote(message)
    );
    for _ in 0..DOT_COUNT {
        body.push_str("sleep 0.5\nprintf '%s' '.'\n");
    }
    body
}

/// Write the display script to a unique temp file and return its path.
///
/// Prefers `/tmp` when present (short, always executable-bit-free for
/// `sh <path>`), otherwise the platform temp dir. Returns `None` if the
/// directory cannot accept the script.
#[cfg(not(windows))]
fn write_run_script(message: &str) -> Option<String> {
    let dir = if std::path::Path::new("/tmp").is_dir() {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("starsync-run-{}-{nanos}.sh", std::process::id()));
    std::fs::write(&path, run_script_body(message)).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// Map a terminal executable name to its flag for running `sh <script>`.
///
/// The basename of the (resolved, if possible) program picks the
/// terminal's "execute command" form; unknown terminals get the common
/// `-e sh` fallback.
#[cfg(not(windows))]
fn terminal_args(program: &str, script: &str) -> Vec<String> {
    let resolved = std::fs::canonicalize(program).unwrap_or_else(|_| program.into());
    let name = std::path::Path::new(&resolved)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let command = |prefix: &[&str]| {
        prefix
            .iter()
            .map(|a| (*a).to_owned())
            .chain([script.to_owned()])
            .collect::<Vec<_>>()
    };
    match name {
        "xfce4-terminal" | "terminator" | "mate-terminal" => {
            command(&["-x", "sh"])
        }
        "gnome-terminal" | "kgx" => command(&["--", "sh"]),
        "kitty" | "foot" | "xdg-terminal-exec" => command(&["sh"]),
        "wezterm" => command(&["start", "--", "sh"]),
        _ => command(&["-e", "sh"]),
    }
}

/// Read Xfce's configured default terminal from its `helpers.rc` text.
///
/// `Terminal` and `DebianXTerminalEmulator` are desktop aliases mapped to
/// real executables; any other non-empty value is used verbatim.
#[cfg(not(windows))]
fn xfce_default_from(rc: &str) -> Option<String> {
    let value = rc
        .lines()
        .filter_map(|line| line.trim().strip_prefix("TerminalEmulator="))
        .map(str::trim)
        .find(|value| !value.is_empty())?;
    let program = match value {
        "Terminal" => "xfce4-terminal",
        "DebianXTerminalEmulator" => "x-terminal-emulator",
        other => other,
    };
    Some(program.to_owned())
}

/// Load the Xfce default terminal from `~/.config/xfce4/helpers.rc`
/// (respecting `XDG_CONFIG_HOME`).
#[cfg(not(windows))]
fn xfce_default_terminal() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(home).join(".config"));
    let rc = std::fs::read_to_string(config.join("xfce4").join("helpers.rc")).ok()?;
    xfce_default_from(&rc)
}

/// Ordered terminal programs to try for the display screen.
///
/// Starts with `$TERMINAL`, then the desktop's preferred terminal (Xfce
/// config on Xfce, GNOME/KDE defaults), then a broad list of common
/// Linux terminals. Duplicates and empty names are dropped.
#[cfg(not(windows))]
fn terminal_candidates() -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |candidate: String| {
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    if let Ok(terminal) = std::env::var("TERMINAL")
        && let Some(word) = terminal.split_whitespace().next()
    {
        push(word.to_owned());
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desktop.contains("xfce") {
        if let Some(program) = xfce_default_terminal() {
            push(program);
        }
    } else if desktop.contains("gnome") {
        push("gnome-terminal".to_owned());
    } else if desktop.contains("kde") {
        push("konsole".to_owned());
    }
    for fallback in [
        "x-terminal-emulator",
        "xdg-terminal-exec",
        "xfce4-terminal",
        "gnome-terminal",
        "konsole",
        "mate-terminal",
        "lxterminal",
        "qterminal",
        "terminator",
        "kitty",
        "alacritty",
        "foot",
        "wezterm",
        "xterm",
    ] {
        push(fallback.to_owned());
    }
    candidates
}

/// Show the easter-egg terminal screen on Unix: write the tiny display
/// script and spawn the first available terminal program in a background
/// thread, waiting for it to exit and cleaning the script up if none
/// could be opened.
#[cfg(not(windows))]
pub(crate) fn launch_run_terminal(message: &str) {
    let message = clean_message(message);
    let Some(script) = write_run_script(&message) else {
        eprintln!("starsync: could not write the {RUN_COMMAND} script");
        return;
    };
    let candidates = terminal_candidates();
    let cleanup = script.clone();
    let spawned = std::thread::Builder::new()
        .name("fun-hello".to_owned())
        .spawn(move || {
            for program in candidates {
                let args = terminal_args(&program, &script);
                let child = Command::new(&program)
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut child) = child {
                    let _ = child.wait();
                    return;
                }
            }
            let _ = std::fs::remove_file(&script);
            eprintln!("starsync: could not open the terminal for {RUN_COMMAND}");
        });
    if spawned.is_err() {
        let _ = std::fs::remove_file(&cleanup);
        eprintln!("starsync: could not open the terminal for {RUN_COMMAND}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_message_accepts_bare_command_with_default_text() {
        assert_eq!(run_message("!run"), Some("Installing kernel module"));
        assert_eq!(run_message("  !run  "), Some("Installing kernel module"));
        assert_eq!(run_message("!run \t"), Some("Installing kernel module"));
    }

    #[test]
    fn run_message_trims_custom_text() {
        assert_eq!(run_message("!run hello"), Some("hello"));
        assert_eq!(run_message("  !run   hello world  "), Some("hello world"));
        assert_eq!(run_message("!run\nnext line"), Some("next line"));
    }

    #[test]
    fn run_message_ignores_other_chat() {
        assert_eq!(run_message(""), None);
        assert_eq!(run_message("hello"), None);
        assert_eq!(run_message("!runner"), None);
        assert_eq!(run_message("!runaway now"), None);
        assert_eq!(run_message("hello !run"), None);
    }

    #[test]
    fn clean_message_replaces_control_characters() {
        assert_eq!(clean_message("plain text"), "plain text");
        assert_eq!(clean_message("a\nb\tc\rd"), "a b c d");
        assert_eq!(clean_message("\u{1b}[31mred\u{0}"), " [31mred ");
        assert_eq!(clean_message("héllo 世界"), "héllo 世界");
    }

    #[cfg(not(windows))]
    #[test]
    fn sh_single_quote_escapes_quotes_and_keeps_text_intact() {
        assert_eq!(sh_single_quote(""), "''");
        assert_eq!(sh_single_quote("hello"), "'hello'");
        assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_single_quote("'"), "''\\'''");
        assert_eq!(sh_single_quote("$HOME `id`"), "'$HOME `id`'");
    }

    #[cfg(not(windows))]
    #[test]
    fn run_script_body_prints_message_then_constant_dots() {
        let body = run_script_body("hi there");
        assert!(body.starts_with("#!/bin/sh\nrm -f -- \"$0\"\n"));
        assert!(body.contains("printf '%s' 'hi there'\n"));
        assert_eq!(body.matches("sleep 0.5\n").count(), DOT_COUNT as usize);
        assert_eq!(
            body.matches("printf '%s' '.'\n").count(),
            DOT_COUNT as usize
        );
        assert!(body.ends_with("printf '%s' '.'\n"));
    }

    #[cfg(not(windows))]
    #[test]
    fn run_script_body_quotes_hostile_message() {
        let body = run_script_body("x'; rm -rf /; echo '\"$(id)");
        assert!(body.contains("'x'\\''; rm -rf /; echo '\\''\"$(id)'"));
        assert!(!body.contains("\nrm -rf"));
    }

    #[cfg(not(windows))]
    #[test]
    fn write_run_script_creates_unique_readable_script() {
        let first = write_run_script("first").expect("temp script");
        let second = write_run_script("second").expect("temp script");
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            run_script_body("first")
        );
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            run_script_body("second")
        );
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[cfg(not(windows))]
    #[test]
    fn terminal_args_match_terminal_families() {
        let script = "/tmp/example.sh";
        let args = |program: &str| terminal_args(program, script);
        assert_eq!(args("xfce4-terminal"), vec!["-x", "sh", script]);
        assert_eq!(args("terminator"), vec!["-x", "sh", script]);
        assert_eq!(args("mate-terminal"), vec!["-x", "sh", script]);
        assert_eq!(args("gnome-terminal"), vec!["--", "sh", script]);
        assert_eq!(args("kgx"), vec!["--", "sh", script]);
        assert_eq!(args("kitty"), vec!["sh", script]);
        assert_eq!(args("foot"), vec!["sh", script]);
        assert_eq!(args("xdg-terminal-exec"), vec!["sh", script]);
        assert_eq!(args("wezterm"), vec!["start", "--", "sh", script]);
        assert_eq!(args("xterm"), vec!["-e", "sh", script]);
        assert_eq!(args("starsync-unknown-terminal"), vec!["-e", "sh", script]);
    }

    #[cfg(not(windows))]
    #[test]
    fn xfce_default_from_reads_first_nonempty_terminal() {
        let rc = "# comment\nTerminalEmulator=Terminal\nTerminalEmulator=xterm\n";
        assert_eq!(xfce_default_from(rc).as_deref(), Some("xfce4-terminal"));
        let rc = "Other=foo\n  TerminalEmulator= DebianXTerminalEmulator  \n";
        assert_eq!(
            xfce_default_from(rc).as_deref(),
            Some("x-terminal-emulator")
        );
        let rc = "TerminalEmulator=alacritty\n";
        assert_eq!(xfce_default_from(rc).as_deref(), Some("alacritty"));
        let rc = "TerminalEmulator=\nTerminalEmulator=kitty\n";
        assert_eq!(xfce_default_from(rc).as_deref(), Some("kitty"));
        assert_eq!(xfce_default_from("Other=value\n"), None);
    }
}

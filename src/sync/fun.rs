use std::process::{Command, Stdio};

pub(crate) const RUN_COMMAND: &str = "!run";
const DOT_COUNT: u64 = 5;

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

fn clean_message(message: &str) -> String {
    message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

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

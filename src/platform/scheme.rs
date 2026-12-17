//! `starsync://` URL-scheme registration on Windows: per-user
//! (`HKCU\Software\Classes\starsync`), written with `reg.exe`
//! subprocesses — no new dependency (the `windows` crate is in the
//! lock only transitively through Rune; a direct dependency for
//! four registry strings is not worth the weight).
//!
//! Semantics mirror Dart `platform/url_scheme.dart`
//! (`registerWindowsScheme`): runs at startup in the primary
//! process, only when the registered command is not already this
//! exe (first run / moved install / rename), failures only log.
//! Dart writes via direct `RegSetKeyValueW` FFI and gates on
//! release builds + an install root + no `STARSYNC_PROFILE`; this
//! port keeps the release gate and the already-registered check,
//! uses `reg.exe` instead of FFI, and has no install-root/profile
//! concepts yet (flagged deviation — there is no updater or
//! multi-profile install in the Rune port). `STARSYNC_NO_URL_SCHEME=1`
//! opts out entirely.
//!
//! The pure pieces (value table, argv construction, `reg query`
//! output parsing) are host-tested; only the subprocess runner is
//! `cfg(windows)`.

/// HKCU subkey (under `Software\Classes\<scheme>`) — Dart's
/// `windowsSchemeKey` (inviteScheme is `starsync`).
pub const SCHEME_SUBKEY: &str = r"Software\Classes\starsync";

/// The shell open command for [exe] (Dart `windowsSchemeValues`).
pub fn scheme_command(exe: &str) -> String {
    format!("\"{exe}\" \"%1\"")
}

/// The registry values of the Windows link handler for [exe]:
/// (key under HKEY_CURRENT_USER, value name (`""` = the key's
/// default), data) — Dart `windowsSchemeValues`, same order.
pub fn windows_scheme_values(exe: &str) -> Vec<(String, String, String)> {
    vec![
        (SCHEME_SUBKEY.to_owned(), String::new(), "URL:Starsync invite".to_owned()),
        (SCHEME_SUBKEY.to_owned(), "URL Protocol".to_owned(), String::new()),
        (format!("{SCHEME_SUBKEY}\\DefaultIcon"), String::new(), format!("\"{exe}\",0")),
        (
            format!("{SCHEME_SUBKEY}\\shell\\open\\command"),
            String::new(),
            scheme_command(exe),
        ),
    ]
}

/// `reg query HKCU\<subkey> /ve` argv (reads the key's default
/// value back — the already-registered check). Args only, for
/// `Command::new("reg").args(...)` — same shape as
/// [`reg_add_args`].
pub fn reg_query_args(subkey: &str) -> Vec<String> {
    vec![
        "query".to_owned(),
        format!("HKCU\\{subkey}"),
        "/ve".to_owned(),
    ]
}

/// `reg add HKCU\<subkey> [/ve | /v <name>] /t REG_SZ /d <data> /f`
/// argv for one value. Arguments travel as separate argv entries
/// (std's Command quoting handles the embedded quotes in paths
/// with spaces), never through a shell.
pub fn reg_add_args(subkey: &str, name: &str, data: &str) -> Vec<String> {
    let mut args = vec![
        "add".to_owned(),
        format!("HKCU\\{subkey}"),
    ];
    if name.is_empty() {
        args.push("/ve".to_owned());
    } else {
        args.push("/v".to_owned());
        args.push(name.to_owned());
    }
    args.push("/t".to_owned());
    args.push("REG_SZ".to_owned());
    args.push("/d".to_owned());
    args.push(data.to_owned());
    args.push("/f".to_owned());
    args
}

/// Parse `reg query … /ve` output: the default value's REG_SZ
/// data, if present. Output lines look like
/// `    (Default)    REG_SZ    "C:\…\starsync.exe" "%1"`.
pub fn parse_reg_query_output(output: &str) -> Option<String> {
    for line in output.lines() {
        let Some(at) = line.find("REG_SZ") else { continue };
        let data = line[at + "REG_SZ".len()..].trim();
        if !data.is_empty() {
            return Some(data.to_owned());
        }
    }
    None
}

/// Register `starsync://` for this exe (Windows, release builds)
/// on a detached thread, Dart's `unawaited(registerWindowsScheme())`.
/// No-op on other platforms (Linux registers via the .desktop
/// entry + `xdg-mime`, handled elsewhere).
#[cfg(windows)]
pub fn spawn_register_url_scheme() {
    // Dart gates registration on release builds: a dev run must
    // not hijack the user's scheme handler.
    #[cfg(not(debug_assertions))]
    std::thread::spawn(register_url_scheme_windows);
}

#[cfg(windows)]
fn register_url_scheme_windows() {
    if std::env::var("STARSYNC_NO_URL_SCHEME").map(|v| v.trim() == "1").unwrap_or(false) {
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("starsync: url scheme: cannot resolve current exe: {error}");
            return;
        }
    };
    let values = windows_scheme_values(&exe);
    let command = values.last().expect("scheme values non-empty");
    // Already registered for this exe? (the Dart check)
    let mut query = std::process::Command::new("reg");
    query.args(reg_query_args(&command.0));
    if let Ok(out) = query.output() {
        if out.status.success() {
            let existing = parse_reg_query_output(&String::from_utf8_lossy(&out.stdout));
            if existing.as_deref() == Some(command.2.as_str()) {
                return;
            }
        }
    }
    for (subkey, name, data) in &values {
        let mut cmd = std::process::Command::new("reg");
        cmd.args(reg_add_args(subkey, name, data));
        match cmd.status() {
            Ok(status) if status.success() => {}
            other => {
                eprintln!("starsync: url scheme: cannot write HKCU\\{subkey} ({other:?})");
                return;
            }
        }
    }
    eprintln!("starsync: url scheme: starsync:// links open {exe}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_values_match_dart() {
        let exe = r"C:\Program Files\Starsync\starsync.exe";
        let values = windows_scheme_values(exe);
        assert_eq!(
            values,
            vec![
                (
                    r"Software\Classes\starsync".to_owned(),
                    String::new(),
                    "URL:Starsync invite".to_owned()
                ),
                (
                    r"Software\Classes\starsync".to_owned(),
                    "URL Protocol".to_owned(),
                    String::new()
                ),
                (
                    r"Software\Classes\starsync\DefaultIcon".to_owned(),
                    String::new(),
                    "\"C:\\Program Files\\Starsync\\starsync.exe\",0".to_owned()
                ),
                (
                    r"Software\Classes\starsync\shell\open\command".to_owned(),
                    String::new(),
                    "\"C:\\Program Files\\Starsync\\starsync.exe\" \"%1\"".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn reg_add_args_quote_paths_with_spaces_as_single_argv() {
        let args = reg_add_args(
            r"Software\Classes\starsync\shell\open\command",
            "",
            r#""C:\Program Files\Starsync\starsync.exe" "%1""#,
        );
        assert_eq!(
            args,
            vec![
                "add",
                r"HKCU\Software\Classes\starsync\shell\open\command",
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                r#""C:\Program Files\Starsync\starsync.exe" "%1""#,
                "/f",
            ]
        );

        let named = reg_add_args(r"Software\Classes\starsync", "URL Protocol", "");
        assert_eq!(
            named,
            vec![
                "add",
                r"HKCU\Software\Classes\starsync",
                "/v",
                "URL Protocol",
                "/t",
                "REG_SZ",
                "/d",
                "",
                "/f",
            ]
        );
    }

    #[test]
    fn reg_query_output_parses_default_reg_sz() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Classes\\starsync\\shell\\open\\command\r\n    (Default)    REG_SZ    \"C:\\Program Files\\Starsync\\starsync.exe\" \"%1\"\r\n";
        assert_eq!(
            parse_reg_query_output(out).as_deref(),
            Some(r#""C:\Program Files\Starsync\starsync.exe" "%1""#)
        );
        assert_eq!(parse_reg_query_output("ERROR: not found\n"), None);
        assert_eq!(parse_reg_query_output("    (Default)    REG_SZ    \n"), None);
    }

    #[test]
    fn reg_query_args_shape() {
        assert_eq!(
            reg_query_args(r"Software\Classes\starsync\shell\open\command"),
            vec!["query", r"HKCU\Software\Classes\starsync\shell\open\command", "/ve"]
        );
    }
}

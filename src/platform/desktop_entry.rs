//! Runtime Linux launcher entry, hicolor icons and `starsync://`
//! default-handler registration.
//!
//! Port of Dart `platform/desktop_entry.dart` and the Linux part of
//! `platform/url_scheme.dart`, adapted to the Rune app's packaging:
//! the icon PNGs are embedded from `packaging/linux/icons` (the
//! single source of truth) and the template matches
//! `packaging/linux/starsync.desktop` (file name `starsync-rs.desktop`,
//! icon/WM class `starsync-rs`) except `Exec`, which names the running
//! binary. Runs at startup in release builds from an installed bundle
//! only, never in debug runs (unless `force`), never from a separate
//! `STARSYNC_PROFILE`, and only on the primary instance. Rewrites the
//! entry and copies an icon only when the content differs, then makes
//! the entry the default `x-scheme-handler/starsync` through
//! `xdg-mime` unless it already is. The legacy app id's exact entry
//! and icon files are removed like Dart does. Every failure is logged
//! and ignored; nothing blocks startup.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The launcher id (icon name and `StartupWMClass`), matching
/// `packaging/linux/starsync.desktop` and the Wayland app id.
pub const APP_ID: &str = "starsync-rs";
/// The launcher entry's file name.
pub const DESKTOP_FILE_NAME: &str = "starsync-rs.desktop";
/// The app id up to Flutter 1.2.x whose exact files Dart removes.
pub const LEGACY_APP_ID: &str = "moe.senkochan.watch_together";
/// The MIME type desktops look up for a `starsync://` link.
pub const SCHEME_MIME_TYPE: &str = "x-scheme-handler/starsync";

/// The hicolor icon sizes the app ships.
pub const ICON_SIZES: [u16; 7] = [16, 32, 48, 64, 128, 256, 512];

/// The embedded icons: `packaging/linux/icons/hicolor/<size>x<size>/apps/starsync-rs.png`.
const ICONS: &[(u16, &[u8])] = &[
    (
        16,
        include_bytes!("../../packaging/linux/icons/hicolor/16x16/apps/starsync-rs.png"),
    ),
    (
        32,
        include_bytes!("../../packaging/linux/icons/hicolor/32x32/apps/starsync-rs.png"),
    ),
    (
        48,
        include_bytes!("../../packaging/linux/icons/hicolor/48x48/apps/starsync-rs.png"),
    ),
    (
        64,
        include_bytes!("../../packaging/linux/icons/hicolor/64x64/apps/starsync-rs.png"),
    ),
    (
        128,
        include_bytes!("../../packaging/linux/icons/hicolor/128x128/apps/starsync-rs.png"),
    ),
    (
        256,
        include_bytes!("../../packaging/linux/icons/hicolor/256x256/apps/starsync-rs.png"),
    ),
    (
        512,
        include_bytes!("../../packaging/linux/icons/hicolor/512x512/apps/starsync-rs.png"),
    ),
];

/// The `.desktop` entry text with the running binary quoted in `Exec`
/// (the Dart template with this app's packaging metadata).
pub fn desktop_entry_text(exe: &str) -> Option<String> {
    if exe.is_empty() || exe.chars().any(char::is_control) {
        return None;
    }
    // Escape the quoted Exec argument, then escape its backslashes for
    // the desktop entry string parser. Only the final %u is a field code.
    let mut quoted = String::with_capacity(exe.len());
    for ch in exe.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => quoted.push('\\'),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(ch);
    }
    let exe = quoted.replace('\\', r"\\");
    Some(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Starsync RS\n\
         Comment=Watch videos together, in sync\n\
         Exec=\"{exe}\" %u\n\
         Icon={APP_ID}\n\
         StartupWMClass={APP_ID}\n\
         StartupNotify=true\n\
         MimeType={SCHEME_MIME_TYPE};\n\
         Categories=AudioVideo;Video;Player;Network;\n\
         Terminal=false\n"
    ))
}

/// What one external command printed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `xdg-mime` / `update-desktop-database`. Injectable so tests
/// see the calls; a missing tool is an `io::Error`, never a panic.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<CommandOutput>;
}

/// The real runner: child processes without a shell.
pub struct RealCommandRunner;

impl CommandRunner for RealCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<CommandOutput> {
        let out = std::process::Command::new(program).args(args).output()?;
        Ok(CommandOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// The install's scheme-registration hook (tests' recorder); called
/// with the entry's file name and the applications folder.
pub type RegisterScheme = Arc<dyn Fn(&str, &str) -> Vec<String> + Send + Sync>;

/// Resolve the per-user data home: `XDG_DATA_HOME` when non-empty,
/// else `$HOME/.local/share`, else `None` (Dart's rule, with an empty
/// variable ignored so it never writes into the working directory).
pub fn data_home_from_env(get: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = get("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    let home = get("HOME").filter(|v| !v.is_empty())?;
    Some(Path::new(&home).join(".local/share"))
}

/// Whether `exe` looks like an installed bundle (the unpacked tarball
/// with `share/` beside the binary, or a binary in a standard prefix's
/// `bin/` with `share/` beside it), not a `target/debug`/`target/release`
/// dev build. Dart gates on its Flutter bundle layout the same way.
pub fn installed_bundle(exe: &str) -> bool {
    let path = Path::new(exe);
    let Some(dir) = path.parent() else {
        return false;
    };
    if dir.join("share").is_dir() || dir.join("update.sh").is_file() {
        return true;
    }
    let Some(prefix) = dir.parent() else {
        return false;
    };
    dir.file_name().is_some_and(|name| name == "bin") && prefix.join("share").is_dir()
}

/// The knobs of [`install_desktop_entry`].
#[derive(Clone)]
pub struct InstallOptions {
    /// This binary (`Exec`).
    pub executable: String,
    /// The share prefix (`XDG_DATA_HOME`, else `$HOME/.local/share`),
    /// resolved for tests; the real call fills it from the environment.
    pub data_home: Option<PathBuf>,
    /// `$HOME` fallback when `data_home` is unset (tests).
    pub home: Option<PathBuf>,
    /// Only Linux installs.
    pub linux: bool,
    /// Debug runs never install (unless `force`, for tests).
    pub debug: bool,
    pub force: bool,
    /// Installed-bundle gate; `None` auto-detects from `executable`.
    pub installed: Option<bool>,
    /// `STARSYNC_PROFILE` (a second/test copy claims nothing).
    pub profile: String,
    pub register_scheme: Option<RegisterScheme>,
    pub runner: Option<Arc<dyn CommandRunner>>,
}

impl InstallOptions {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            data_home: None,
            home: None,
            linux: cfg!(target_os = "linux"),
            debug: cfg!(debug_assertions),
            force: false,
            installed: None,
            profile: String::new(),
            register_scheme: None,
            runner: None,
        }
    }

    pub fn with_data_home(mut self, data_home: impl Into<PathBuf>) -> Self {
        self.data_home = Some(data_home.into());
        self
    }

    pub fn with_data_home_option(mut self, data_home: Option<PathBuf>) -> Self {
        self.data_home = data_home;
        self
    }

    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    pub fn on_linux(mut self, linux: bool) -> Self {
        self.linux = linux;
        self
    }

    pub fn in_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    pub fn force(mut self) -> Self {
        self.force = true;
        self
    }

    pub fn with_installed(mut self, installed: bool) -> Self {
        self.installed = Some(installed);
        self
    }

    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = profile.into();
        self
    }

    pub fn with_register_scheme(mut self, hook: RegisterScheme) -> Self {
        self.register_scheme = Some(hook);
        self
    }

    pub fn with_command_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = Some(runner);
        self
    }
}

/// Installs the entry and icons for `options`, removing the legacy
/// app id's exact files first, and registers the scheme handler.
/// Returns the log lines (failures stop the run and are logged).
pub fn install_desktop_entry(options: InstallOptions) -> Vec<String> {
    let mut lines = Vec::new();
    if !options.linux || (options.debug && !options.force) {
        return lines;
    }
    if !options.profile.is_empty() {
        return lines;
    }
    let installed = options
        .installed
        .unwrap_or_else(|| installed_bundle(&options.executable));
    if !installed {
        return lines;
    }
    let share = match (&options.data_home, &options.home) {
        (Some(data_home), _) => data_home.clone(),
        (None, Some(home)) => home.join(".local/share"),
        (None, None) => {
            lines.push("desktop entry: no data home".to_owned());
            return lines;
        }
    };

    let Some(entry) = desktop_entry_text(&options.executable) else {
        lines.push("desktop entry: unsupported executable path".to_owned());
        return lines;
    };
    remove_legacy(&share, &mut lines);

    for &(size, bytes) in ICONS {
        let dst = share
            .join("icons")
            .join("hicolor")
            .join(format!("{size}x{size}"))
            .join("apps")
            .join(format!("{APP_ID}.png"));
        if let Err(error) = write_bytes_if_changed(&dst, bytes) {
            lines.push(format!("desktop entry: {error}"));
            return lines;
        }
    }

    let file = share.join("applications").join(DESKTOP_FILE_NAME);
    if let Err(error) = write_text_if_changed(&file, &entry) {
        lines.push(format!("desktop entry: {error}"));
        return lines;
    }

    let applications = file
        .parent()
        .map(Path::to_string_lossy)
        .unwrap_or_default()
        .into_owned();
    match options.register_scheme {
        Some(hook) => lines.extend(hook(DESKTOP_FILE_NAME, &applications)),
        None => {
            let runner: Arc<dyn CommandRunner> = options
                .runner
                .clone()
                .unwrap_or_else(|| Arc::new(RealCommandRunner));
            lines.extend(register_linux_scheme(
                DESKTOP_FILE_NAME,
                &applications,
                runner.as_ref(),
            ));
        }
    }
    lines
}

/// Linux: makes the app the default for `x-scheme-handler/starsync`
/// (`xdg-mime`, `~/.config/mimeapps.list`) unless it already is, then
/// refreshes the applications cache best-effort. Logs failures.
pub fn register_linux_scheme(
    desktop_file: &str,
    applications_dir: &str,
    runner: &dyn CommandRunner,
) -> Vec<String> {
    let mut lines = Vec::new();
    let query = runner.run(
        "xdg-mime",
        &[
            "query".to_owned(),
            "default".to_owned(),
            SCHEME_MIME_TYPE.to_owned(),
        ],
    );
    if let Ok(q) = query {
        if q.exit_code == 0 && q.stdout.trim() == desktop_file {
            return lines;
        }
    }
    let set = runner.run(
        "xdg-mime",
        &[
            "default".to_owned(),
            desktop_file.to_owned(),
            SCHEME_MIME_TYPE.to_owned(),
        ],
    );
    match set {
        Ok(r) if r.exit_code == 0 => {}
        Ok(r) => {
            lines.push(format!(
                "url scheme: xdg-mime default failed: {}",
                r.stderr.trim()
            ));
            return lines;
        }
        Err(error) => {
            lines.push(format!("url scheme: {error}"));
            return lines;
        }
    }
    // The MIME cache some desktops read (missing on some systems: fine).
    let _ = runner.run(
        "update-desktop-database",
        &["-q".to_owned(), applications_dir.to_owned()],
    );
    lines.push(format!("url scheme: starsync:// links open {desktop_file}"));
    lines
}

/// Removes only the exact files the legacy app id wrote.
fn remove_legacy(share: &Path, lines: &mut Vec<String>) {
    let mut files = vec![
        share
            .join("applications")
            .join(format!("{LEGACY_APP_ID}.desktop")),
    ];
    for size in ICON_SIZES {
        files.push(
            share
                .join("icons")
                .join("hicolor")
                .join(format!("{size}x{size}"))
                .join("apps")
                .join(format!("{LEGACY_APP_ID}.png")),
        );
    }
    for file in files {
        if !file.is_file() {
            continue;
        }
        match std::fs::remove_file(&file) {
            Ok(()) => lines.push(format!("desktop entry: removed {}", file.display())),
            Err(error) => lines.push(format!(
                "desktop entry: cannot remove {}: {error}",
                file.display()
            )),
        }
    }
}

fn write_bytes_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("no parent for {}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn write_text_if_changed(path: &Path, text: &str) -> Result<(), String> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(text) {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("no parent for {}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Linux release/installed startup: install the entry, icons and
/// scheme default on a detached thread (Dart
/// `unawaited(installDesktopEntry())`). Debug builds, non-installed
/// binaries, separate profiles and failures do nothing but log.
#[cfg(target_os = "linux")]
pub fn spawn_install_desktop_entry() {
    if cfg!(debug_assertions) {
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("starsync: desktop entry: cannot resolve current exe: {error}");
            return;
        }
    };
    let get = |key: &str| std::env::var(key).ok();
    let profile = get("STARSYNC_PROFILE").unwrap_or_default();
    let options = InstallOptions::new(exe)
        .with_data_home_option(data_home_from_env(&get))
        .with_profile(profile);
    std::thread::spawn(move || {
        for line in install_desktop_entry(options) {
            eprintln!("starsync: {line}");
        }
    });
}

/// No-op off Linux (Windows registers its scheme through `scheme.rs`).
#[cfg(not(target_os = "linux"))]
pub fn spawn_install_desktop_entry() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "starsync-desktop-entry-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn recorder() -> (Arc<Mutex<Vec<(String, String)>>>, RegisterScheme) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let hook: RegisterScheme = Arc::new(move |file, dir| {
            sink.lock().unwrap().push((file.to_owned(), dir.to_owned()));
            Vec::new()
        });
        (seen, hook)
    }

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        query_answer: Mutex<String>,
        set_exit: Mutex<i32>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> std::io::Result<CommandOutput> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            if program == "xdg-mime" && args.first().map(String::as_str) == Some("query") {
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: self.query_answer.lock().unwrap().clone(),
                    stderr: String::new(),
                });
            }
            if program == "xdg-mime" && args.first().map(String::as_str) == Some("default") {
                let code = *self.set_exit.lock().unwrap();
                return Ok(CommandOutput {
                    exit_code: code,
                    stdout: String::new(),
                    stderr: if code == 0 { String::new() } else { "refused".to_owned() },
                });
            }
            Ok(CommandOutput::default())
        }
    }

    #[test]
    fn exec_path_is_one_literal_argument() {
        assert!(desktop_entry_text("/opt/app\nName=other").is_none());
        assert!(desktop_entry_text("/opt/app\r").is_none());
        let entry = desktop_entry_text(r#"/opt/a "b"\$c`d%f/app"#).unwrap();
        let exec = entry.lines().find(|line| line.starts_with("Exec=")).unwrap();
        assert_eq!(exec, r#"Exec="/opt/a \\"b\\"\\\\\\$c\\`d%%f/app" %u"#);
    }

    #[test]
    fn the_entry_text_matches_the_packaging_template() {
        let exe = "/opt/Starsync Folder/starsync-rs";
        let text = desktop_entry_text(exe).unwrap();
        assert_eq!(
            text,
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Starsync RS\n\
             Comment=Watch videos together, in sync\n\
             Exec=\"/opt/Starsync Folder/starsync-rs\" %u\n\
             Icon=starsync-rs\n\
             StartupWMClass=starsync-rs\n\
             StartupNotify=true\n\
             MimeType=x-scheme-handler/starsync;\n\
             Categories=AudioVideo;Video;Player;Network;\n\
             Terminal=false\n"
        );
        assert_eq!(text.matches("x-scheme-handler/starsync").count(), 1);
        // The packaging template owns every line except Exec.
        let packaging = include_str!("../../packaging/linux/starsync.desktop");
        for line in packaging.lines() {
            if line.starts_with("Exec=") {
                continue;
            }
            assert!(text.lines().any(|l| l == line), "missing packaging line {line}");
        }
    }

    #[test]
    fn embedded_icons_match_the_packaging_files() {
        for &(size, bytes) in ICONS {
            let file = format!(
                "packaging/linux/icons/hicolor/{size}x{size}/apps/starsync-rs.png"
            );
            let on_disk = std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR")).join(&file),
            )
            .unwrap_or_else(|_| panic!("{file} exists"));
            assert_eq!(bytes, on_disk.as_slice(), "icon {size} embedded from packaging");
        }
        assert!(ICONS.iter().map(|(s, _)| *s).eq(ICON_SIZES));
    }

    #[test]
    fn writes_entry_icons_and_removes_only_legacy_files() {
        let tmp = temp_root("install");
        let share = tmp.join("share");
        let apps = share.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        let old_entry = apps.join(format!("{LEGACY_APP_ID}.desktop"));
        std::fs::write(&old_entry, "old").unwrap();
        let other = apps.join("other.app.desktop");
        std::fs::write(&other, "keep").unwrap();
        let old_icon_dir = share.join("icons/hicolor/48x48/apps");
        std::fs::create_dir_all(&old_icon_dir).unwrap();
        let old_icon = old_icon_dir.join(format!("{LEGACY_APP_ID}.png"));
        std::fs::write(&old_icon, "old-icon").unwrap();
        let other_icon = old_icon_dir.join("other.png");
        std::fs::write(&other_icon, "keep-icon").unwrap();

        let exe = tmp.join("starsync-rs");
        let (seen, hook) = recorder();
        let options = InstallOptions::new(exe.to_string_lossy().into_owned())
            .with_data_home(&share)
            .with_installed(true)
            .force()
            .with_register_scheme(hook);
        let lines = install_desktop_entry(options);
        assert!(lines.iter().any(|l| l.contains("removed")), "{lines:?}");

        assert!(!old_entry.exists());
        assert!(!old_icon.exists());
        assert!(other.is_file());
        assert!(other_icon.is_file());

        let entry = std::fs::read_to_string(apps.join(DESKTOP_FILE_NAME)).unwrap();
        assert_eq!(entry, desktop_entry_text(exe.to_string_lossy().as_ref()).unwrap());

        for &(size, bytes) in ICONS {
            let icon = share
                .join("icons/hicolor")
                .join(format!("{size}x{size}"))
                .join("apps")
                .join(format!("{APP_ID}.png"));
            assert_eq!(std::fs::read(&icon).unwrap(), bytes, "icon {size}");
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(DESKTOP_FILE_NAME.to_owned(), apps.to_string_lossy().into_owned())]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn second_run_is_idempotent_and_scheme_query_skips_the_set() {
        let tmp = temp_root("idem");
        let share = tmp.join("share");
        let exe = tmp.join("starsync-rs");
        let (seen, hook) = recorder();
        let first = InstallOptions::new(exe.to_string_lossy().into_owned())
            .with_data_home(&share)
            .with_installed(true)
            .force()
            .with_register_scheme(hook);
        assert!(install_desktop_entry(first).is_empty());

        // Nothing changed on the second pass: same content, same mtime.
        let entry = share.join("applications").join(DESKTOP_FILE_NAME);
        let icon = share.join("icons/hicolor/48x48/apps").join(format!("{APP_ID}.png"));
        let entry_before = (std::fs::read(&entry).unwrap(), std::fs::metadata(&entry).unwrap().modified().ok());
        let icon_before = std::fs::read(&icon).unwrap();
        let (seen2, hook2) = recorder();
        let second = InstallOptions::new(exe.to_string_lossy().into_owned())
            .with_data_home(&share)
            .with_installed(true)
            .force()
            .with_register_scheme(hook2);
        assert!(install_desktop_entry(second).is_empty());
        let entry_after = (std::fs::read(&entry).unwrap(), std::fs::metadata(&entry).unwrap().modified().ok());
        assert_eq!(entry_before, entry_after, "entry not rewritten");
        assert_eq!(icon_before, std::fs::read(&icon).unwrap());
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen2.lock().unwrap().len(), 1);

        // A moved executable rewrites only the entry.
        let (_, hook3) = recorder();
        let moved = InstallOptions::new("/opt/Starsync/starsync-rs")
            .with_data_home(&share)
            .with_installed(true)
            .force()
            .with_register_scheme(hook3);
        assert!(install_desktop_entry(moved).is_empty());
        let entry_text = std::fs::read_to_string(&entry).unwrap();
        assert!(entry_text.contains("Exec=\"/opt/Starsync/starsync-rs\" %u"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn stray_binary_debug_run_and_profile_install_nothing() {
        let tmp = temp_root("gates");
        let share = tmp.join("share");
        let stray = tmp.join("starsync-rs");
        let (seen, hook) = recorder();
        // Not an installed bundle (no share/ next to the binary).
        let lines = install_desktop_entry(
            InstallOptions::new(stray.to_string_lossy().into_owned())
                .with_data_home(&share)
                .force()
                .with_register_scheme(hook.clone()),
        );
        assert!(lines.is_empty());
        assert!(seen.lock().unwrap().is_empty());
        assert!(!share.join("applications").join(DESKTOP_FILE_NAME).exists());

        // Debug run even with an installed bundle.
        let bundle = tmp.join("bundle");
        std::fs::create_dir_all(bundle.join("share")).unwrap();
        let bundle_exe = bundle.join("starsync-rs");
        let lines = install_desktop_entry(
            InstallOptions::new(bundle_exe.to_string_lossy().into_owned())
                .with_data_home(&share)
                .in_debug(true)
                .with_register_scheme(hook.clone()),
        );
        assert!(lines.is_empty());
        assert!(seen.lock().unwrap().is_empty());

        // Separate profile claims nothing.
        let lines = install_desktop_entry(
            InstallOptions::new(bundle_exe.to_string_lossy().into_owned())
                .with_data_home(&share)
                .in_debug(false)
                .with_profile("test")
                .with_register_scheme(hook.clone()),
        );
        assert!(lines.is_empty());

        // Non-Linux (Windows) installs nothing.
        let lines = install_desktop_entry(
            InstallOptions::new(bundle_exe.to_string_lossy().into_owned())
                .with_data_home(&share)
                .on_linux(false)
                .force()
                .with_register_scheme(hook),
        );
        assert!(lines.is_empty());
        assert!(!share.join("applications").join(DESKTOP_FILE_NAME).exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn installed_bundle_detection() {
        let tmp = temp_root("bundle");
        let tarball = tmp.join("starsync-1.0-linux-x64");
        std::fs::create_dir_all(tarball.join("share")).unwrap();
        let exe = tarball.join("starsync-rs");
        assert!(installed_bundle(exe.to_string_lossy().as_ref()));
        assert!(!installed_bundle(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/release/starsync-rs")
                .to_string_lossy()
                .as_ref()
        ));
        let prefix = tmp.join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::create_dir_all(prefix.join("share")).unwrap();
        assert!(installed_bundle(
            prefix.join("bin/starsync-rs").to_string_lossy().as_ref()
        ));
        assert!(!installed_bundle(
            tmp.join("plain/starsync-rs").to_string_lossy().as_ref()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn data_home_env_rules() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(
            data_home_from_env(&env(&[("XDG_DATA_HOME", "/xdg/data"), ("HOME", "/home/me")])),
            Some(PathBuf::from("/xdg/data"))
        );
        assert_eq!(
            data_home_from_env(&env(&[("XDG_DATA_HOME", ""), ("HOME", "/home/me")])),
            Some(PathBuf::from("/home/me/.local/share"))
        );
        assert_eq!(data_home_from_env(&env(&[])), None);
    }

    #[test]
    fn scheme_registration_queries_then_sets_and_updates_cache() {
        let runner = Arc::new(FakeRunner::default());
        // Already the default: only the query, no set, no cache refresh.
        *runner.query_answer.lock().unwrap() = format!("{DESKTOP_FILE_NAME}\n");
        let lines = register_linux_scheme(DESKTOP_FILE_NAME, "/home/me/.local/share/applications", runner.as_ref());
        assert!(lines.is_empty());
        assert_eq!(
            runner.calls.lock().unwrap().len(),
            1,
            "query only: {:?}",
            *runner.calls.lock().unwrap()
        );

        // Different default: set + update-desktop-database.
        *runner.calls.lock().unwrap() = Vec::new();
        *runner.query_answer.lock().unwrap() = "other.desktop\n".to_owned();
        let lines = register_linux_scheme(DESKTOP_FILE_NAME, "/apps", runner.as_ref());
        assert_eq!(lines, vec!["url scheme: starsync:// links open starsync-rs.desktop"]);
        let calls = runner.calls.lock().unwrap().clone();
        assert_eq!(calls[0].0, "xdg-mime");
        assert_eq!(calls[0].1, vec!["query", "default", "x-scheme-handler/starsync"]);
        assert_eq!(calls[1].1, vec!["default", "starsync-rs.desktop", "x-scheme-handler/starsync"]);
        assert_eq!(calls[2].0, "update-desktop-database");
        assert_eq!(calls[2].1, vec!["-q", "/apps"]);

        // Refused set logs and skips the cache refresh.
        *runner.calls.lock().unwrap() = Vec::new();
        *runner.set_exit.lock().unwrap() = 1;
        let lines = register_linux_scheme(DESKTOP_FILE_NAME, "/apps", runner.as_ref());
        assert_eq!(lines, vec!["url scheme: xdg-mime default failed: refused"]);
        assert_eq!(runner.calls.lock().unwrap().len(), 2);
    }
}

use super::*;
use crate::files::store::WatchStore;
use crate::jellyfin::{AccountsStore, TrackPrefsStore};
use crate::state::settings::ConnectSettings;
use tempfile::tempdir;

// Flutter Hive CE settings frame for mpvControls=true, independent of
// the synthetic fixture builder below.
const FRAME: &[u8] = &[
    0x17, 0, 0, 0, 1, 11, b'm', b'p', b'v', b'C', b'o', b'n', b't', b'r', b'o', b'l', b's', 3, 1,
    0x99, 0x3f, 0x41, 0x03,
];

fn frame(key: &str, value: &[u8]) -> Vec<u8> {
    let mut bytes = ((10 + key.len() + value.len()) as u32)
        .to_le_bytes()
        .to_vec();
    bytes.extend([1, key.len() as u8]);
    bytes.extend(key.as_bytes());
    bytes.extend(value);
    bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
    bytes
}

fn string(s: &str) -> Vec<u8> {
    let mut result = vec![4];
    result.extend((s.len() as u32).to_le_bytes());
    result.extend(s.as_bytes());
    result
}

fn number(n: f64) -> Vec<u8> {
    let mut result = vec![1];
    result.extend(n.to_le_bytes());
    result
}

#[test]
fn dart_frame_replacement_and_deletion() {
    let mut bytes = FRAME.to_vec();
    assert_eq!(hive::decode(&bytes).unwrap()["mpvControls"], true);
    bytes.extend(frame("mpvControls", &[3, 0]));
    assert_eq!(hive::decode(&bytes).unwrap()["mpvControls"], false);
    bytes.extend(frame("mpvControls", &[]));
    assert_eq!(hive::decode(&bytes).unwrap(), json!({}));
}

#[test]
fn rejects_damaged_or_unbounded_values_before_installing() {
    let src = tempdir().unwrap();
    let dest = tempdir().unwrap();
    fs::write(src.path().join("settings.hive"), FRAME).unwrap();
    let mut bad = FRAME.to_vec();
    bad[18] ^= 1;
    let mut nested = [10, 1, 0, 0, 0].repeat(40);
    nested.push(0);
    for data in [
        bad,
        FRAME[..22].to_vec(),
        frame("x", &nested),
        frame("x", &[9, 255, 255, 255, 255]),
        frame("x", &[42]),
    ] {
        fs::write(src.path().join("files.hive"), data).unwrap();
        assert!(import(src.path(), dest.path(), false).is_err());
        assert_eq!(fs::read_dir(dest.path()).unwrap().count(), 0);
    }
}

#[test]
fn imports_settings_and_history_through_native_loaders() {
    let src = tempdir().unwrap();
    let dest = tempdir().unwrap();
    let dest = dest.path();
    let src = src.path();
    let profile = [
        frame("name", &string("Test%09\npassword=injected")),
        frame("profileColor", &number(0xff3388aau32 as f64)),
        frame("avatarPng", &[5, 3, 0, 0, 0, 1, 2, 3]),
        frame("host", &string("::1")),
        frame("port", &string("8790")),
        frame("secret", &string("dummy-secret")),
        frame(
            "recents",
            &string(r#"[{"host":"example.test","port":"8080","secret":"dummy-secret"}]"#),
        ),
        frame(
            "recentLinks",
            &string(r#"[{"url":"https://example.test","title":"Clip","sub":"Info","at":12}]"#),
        ),
    ]
    .concat();
    fs::write(src.join("connect_form.hive"), &profile).unwrap();
    fs::write(
        src.join("settings.hive"),
        [
            frame("playerVolume", &number(999.0)),
            frame("autoAdvance", &[3, 0]),
            frame("clientId", &string("dummy-id")),
            frame("shareDiagnostics", &[3, 0]),
        ]
        .concat(),
    )
    .unwrap();
    let mut folders = vec![9, 1, 0, 0, 0];
    folders.extend(&string("/media")[1..]);
    fs::write(src.join("files.hive"), frame("folders", &folders)).unwrap();
    let mut map = vec![11, 4, 0, 0, 0];
    for (k, v) in [
        ("played", vec![3, 0]),
        ("resumeAt", number(47.0)),
        ("title", string("Clip\tA")),
        ("at", string("1970-01-01T00:00:01.234Z")),
    ] {
        map.extend(string(k));
        map.extend(v);
    }
    fs::write(
        src.join("watch_history.hive"),
        frame("file:/media/a.mkv", &map),
    )
    .unwrap();
    fs::write(
        src.join("track_prefs.hive"),
        [
            frame("global", &string(r#"{"audio":{"language":"jpn"}}"#)),
            frame("series:one", &string(r#"{"subtitlesOff":true}"#)),
        ]
        .concat(),
    )
    .unwrap();
    import(src, dest, false).unwrap();
    let settings = dest.join("settings.txt");
    let mut s = ConnectSettings::load(settings.clone());
    assert_eq!(s.name, "Test%09\npassword=injected");
    assert_eq!(s.profile_color, "#3388aa");
    assert_eq!(s.avatar_png_b64.as_ref(), "AQID");
    assert_eq!(s.address, "[::1]:8790");
    assert!(s.password.is_empty() && s.recents[0].password.is_empty());
    assert_eq!(s.recents[0].address, "example.test:8080");
    assert_eq!(s.recent_links[0].subtitle.as_deref(), Some("Info"));
    assert_eq!(s.folders, ["/media"]);
    assert!(!s.auto_advance);
    assert_eq!(s.player_volume, 150.0);
    let raw = fs::read_to_string(&settings).unwrap();
    assert!(!raw.contains("dummy-"));
    assert!(!s.share_diagnostics);
    s.set_auto_advance(true);
    crate::state::settings::flush_persist_worker();
    let reloaded = ConnectSettings::load(settings.clone());
    assert!(reloaded.auto_advance);
    assert_eq!(reloaded.recents[0].address, "example.test:8080");
    assert!(!dest.join("identity.txt").exists());
    let prefs = TrackPrefsStore::load(dest.join("jellyfin-track-prefs.json"));
    assert!(prefs.choice_for(Some("one")).unwrap().subtitles_off);
    assert_eq!(
        prefs
            .choice_for(None)
            .unwrap()
            .audio
            .as_ref()
            .unwrap()
            .language
            .as_deref(),
        Some("jpn")
    );
    let history = WatchStore::load(dest.join("watch_history.txt"));
    let entry = history.entry_for_path("/media/a.mkv").unwrap();
    assert_eq!(entry.title, "Clip\tA");
    assert_eq!((entry.resume_at, entry.at_ms), (47.0, 1234));
    fs::write(&settings, "name=Keep").unwrap();
    import(src, dest, true).unwrap();
    assert_eq!(fs::read_to_string(settings).unwrap(), "name=Keep");
    assert_eq!(fs::read(src.join("connect_form.hive")).unwrap(), profile);
}

#[test]
fn sign_ins_require_explicit_opt_in() {
    let src = tempdir().unwrap();
    let src = src.path();
    fs::write(
        src.join("connect_form.hive"),
        [
            frame("name", &string("Viewer")),
            frame("secret", &string("dummy-secret")),
        ]
        .concat(),
    )
    .unwrap();
    fs::write(src.join("jellyfin.hive"),[
        frame("deviceId",&string("fixture-device")),
        frame("accounts",&string(r#"[{"serverId":"test","userId":"user","urls":["https://example.test"],"token":"dummy-token"}]"#)),
    ].concat()).unwrap();
    for enabled in [false, true] {
        let dest = tempdir().unwrap();
        import(src, dest.path(), enabled).unwrap();
        let accounts = dest.path().join("jellyfin-accounts.json");
        let settings = ConnectSettings::load(dest.path().join("settings.txt"));
        assert_eq!(accounts.exists(), enabled);
        assert_eq!(settings.password, if enabled { "dummy-secret" } else { "" });
        if enabled {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    accounts.metadata().unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            let store = AccountsStore::load(accounts);
            assert_eq!(store.device_id(), "fixture-device");
            assert_eq!(store.accounts().len(), 1);
            assert!(store.account("test").is_some());
        }
    }
}

#[test]
fn danmaku_map_survives_profile_import() {
    let settings = serde_json::json!({"danmakuStyle":{"avatars":false,"size":1.2}});
    let text = settings_text(&settings, &Value::Null, &Value::Null, false);
    let raw = text.lines().find_map(|l| l.strip_prefix("danmakuStyle=")).unwrap();
    let style = crate::danmaku::DanmakuStyle::read(raw);
    assert!(!style.avatars);
    assert_eq!(style.size, 1.2);
}

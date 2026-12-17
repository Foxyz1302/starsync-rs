//! Explicit, offline import from a Flutter desktop profile. The Flutter
//! boxes are never opened for writing. Each native store is create-only.
mod hive;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::jellyfin::{JellyfinAccount, TrackChoice};
use crate::state::settings::{LINK_PREVIEW_CAP, escape};

pub fn run(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let usage = || {
        io::Error::new(
            ErrorKind::InvalidInput,
            "usage: starsync-rs --import-flutter-profile HIVE_DIRECTORY [--include-sign-ins]",
        )
    };
    let source = args.next().ok_or_else(usage)?;
    let sign_ins = match args.next() {
        None => false,
        Some(flag) if flag == "--include-sign-ins" && args.next().is_none() => true,
        _ => return Err(usage()),
    };
    import(
        Path::new(&source),
        &crate::platform::paths::data_dir_current(),
        sign_ins,
    )
}

fn read_box(dir: &Path, name: &str) -> io::Result<Value> {
    const LIMIT: u64 = 32 << 20;
    let file = match File::open(dir.join(name)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Value::Null),
        other => other?,
    };
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{name} exceeds 32 MiB"),
        ));
    }
    hive::decode(&bytes).map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))
}

fn import(src: &Path, dest: &Path, sign_ins: bool) -> io::Result<()> {
    if !src.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "expected the directory containing Flutter .hive files",
        ));
    }
    // Decode all selected boxes before installing any output.
    let mut files = Vec::new();
    let settings = settings_text(
        &read_box(src, "settings.hive")?,
        &read_box(src, "connect_form.hive")?,
        &read_box(src, "files.hive")?,
        sign_ins,
    );
    if !settings.is_empty() {
        files.push(("settings.txt", settings));
    }
    let history = history_text(&read_box(src, "watch_history.hive")?);
    if !history.is_empty() {
        files.push(("watch_history.txt", history));
    }
    if let Some(data) = track_prefs(&read_box(src, "track_prefs.hive")?) {
        files.push(("jellyfin-track-prefs.json", data.to_string()));
    }
    if sign_ins {
        if let Some(data) = accounts(&read_box(src, "jellyfin.hive")?) {
            files.push(("jellyfin-accounts.json", data.to_string()));
        }
    } else {
        println!("Skipping server passwords and Jellyfin accounts");
    }
    if files.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "no supported profile entries found",
        ));
    }
    fs::create_dir_all(dest)?;
    if src.canonicalize()? == dest.canonicalize()? {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "source and destination must differ",
        ));
    }
    for (name, data) in files {
        let mut tmp = NamedTempFile::new_in(dest)?;
        tmp.write_all(data.as_bytes())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(dest.join(name)) {
            Ok(_) => println!("Imported {name}"),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                println!("Skipped existing {name}")
            }
            Err(e) => return Err(e.error),
        }
    }
    Ok(())
}

// Several Flutter stores wrap a JSON string in a Hive value.
fn decoded(value: &Value) -> Value {
    match value {
        Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
        other => other.clone(),
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn address(entry: &Value) -> Option<String> {
    let host = text(&entry["host"]).trim().trim_matches(['[', ']']);
    if host.is_empty() {
        return None;
    }
    let port = match &entry["port"] {
        Value::Number(n) => u16::try_from(n.as_u64()?).ok()?,
        Value::String(s) if !s.is_empty() => s.parse().ok()?,
        _ => 8080,
    };
    Some(
        starsync_core::InviteLink {
            host: host.into(),
            port,
            name: None,
            password: None,
        }
        .address(),
    )
}

fn settings_text(s: &Value, form: &Value, files: &Value, sign_ins: bool) -> String {
    // Emit only known native keys. The normal settings loader validates
    // enums, clamps numeric values and applies legacy control defaults.
    let mut body = String::new();
    let mut put = |key: &str, value: &str| {
        body.push_str(&format!("{key}={}\n", escape(value)));
    };
    for key in [
        "playerVolume",
        "subScale",
        "liftSubtitles",
        "screenResVideo",
        "autoAdvance",
        "timeDisplay",
        "hwdecMode",
        "hwdecCustom",
        "shaderPreset",
        "shaderQuality",
        "avatarShape",
        "waitDisplay",
        "badgeStyle",
        "avatarRow",
        "brbHoldMs",
        "continueHoldMs",
        "controlsSkin",
        "mpvControls",
        "controlsSize",
        "hideReReleases",
        "progressLine",
        "notifyStyle",
        "danmakuStyle",
        "chatPopups",
        "notifyPeople",
        "soundVolume",
        "soundPreset",
        "welcomeDismissed",
    ] {
        match &s[key] {
            Value::Bool(v) => put(key, if *v { "1" } else { "0" }),
            Value::Number(n) => put(key, &n.to_string()),
            Value::String(v) => put(key, v),
            Value::Object(_) if key == "danmakuStyle" => put(key, &s[key].to_string()),
            _ => {}
        }
    }
    // Rust defaults to sharing. Preserve a Flutter opt-out.
    if s["shareDiagnostics"] == false {
        put("shareDiagnostics", "0");
    }
    for key in ["hiddenControls", "soundsOff"] {
        if let Some(list) = s[key].as_array() {
            put(
                key,
                &list
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    }
    if let Some(map) = s["soundPresetFor"].as_object() {
        put(
            "soundPresetFor",
            &map.iter()
                .filter_map(|(key, v)| Some(format!("{key}={}", v.as_str()?)))
                .collect::<Vec<_>>()
                .join(";"),
        );
    }
    for (key, values) in [
        ("customShaders", &s["customShaders"]),
        ("folder", &files["folders"]),
        ("recentfile", &files["recent"]),
    ] {
        for item in values
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            put(key, item);
        }
    }
    for key in ["name", "avatarPng", "hostPort"] {
        if let Some(v) = form[key].as_str() {
            put(key, v);
        }
    }
    if let Some(color) = form["profileColor"].as_u64() {
        put("profileColor", &format!("#{:06x}", color & 0xffffff));
    }
    if let Some(addr) = address(form) {
        put("address", &addr);
    }
    if sign_ins {
        for (key, source) in [("password", "secret"), ("hostSecret", "hostSecret")] {
            if let Some(value) = form[source].as_str() {
                put(key, value);
            }
        }
    }
    // The loader splits composite values on tabs after unescaping.
    let field = |v: &Value| text(v).replace('\t', " ");
    for row in decoded(&form["recents"]).as_array().into_iter().flatten() {
        if row["hosted"] == true {
            continue;
        }
        if let Some(addr) = address(row) {
            let secret = if sign_ins { text(&row["secret"]) } else { "" };
            put(
                "recent",
                &format!(
                    "{}\t{}\t{secret}",
                    field(&form["name"]),
                    addr.replace('\t', " ")
                ),
            );
        }
    }
    for row in decoded(&form["recentLinks"])
        .as_array()
        .into_iter()
        .flatten()
    {
        put(
            "link",
            &format!(
                "{}\t{}\t{}\t{}\t{}",
                field(&row["url"]),
                field(&row["title"]),
                field(&row["thumb"]),
                field(&row["sub"]),
                row["at"].as_i64().unwrap_or_default()
            ),
        );
    }
    if let Some(map) = decoded(&form["linkPreviews"]).as_object() {
        let mut previews: Vec<_> = map.iter().collect();
        previews.sort_by_key(|(_, row)| std::cmp::Reverse(row["at"].as_i64()));
        for (url, row) in previews.into_iter().take(LINK_PREVIEW_CAP) {
            put(
                "linkpreview",
                &format!(
                    "{}\t{}\t{}\t{}\t{}",
                    url.replace('\t', " "),
                    row["at"].as_i64().unwrap_or_default(),
                    field(&row["title"]),
                    field(&row["sub"]),
                    field(&row["thumb"])
                ),
            );
        }
    }
    body
}

fn history_text(history: &Value) -> String {
    let mut rows = Vec::new();
    for (key, row) in history.as_object().into_iter().flatten() {
        if !key.starts_with("file:") {
            continue;
        }
        let Some(at) = starsync_core::parse_iso8601_utc_ms(text(&row["at"])) else {
            continue;
        };
        let played = row["played"] == true;
        let resume = if played {
            0.0
        } else {
            row["resumeAt"].as_f64().unwrap_or_default().max(0.0)
        };
        rows.push((
            at,
            format!(
                "w={}\t{}\t{resume}\t{at}\t{}\n",
                escape(key),
                u8::from(played),
                escape(text(&row["title"]))
            ),
        ));
    }
    rows.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut body = String::new();
    for (_, line) in rows.into_iter().take(crate::files::store::WATCH_CAP) {
        if body.len() + line.len() <= 8 << 20 {
            body.push_str(&line);
        }
    }
    body
}

fn track_prefs(prefs: &Value) -> Option<Value> {
    let mut result = json!({"series":{}});
    for (key, value) in prefs.as_object()? {
        let Some(choice) = TrackChoice::from_json_value(&decoded(value)) else {
            continue;
        };
        if key == "global" {
            result["global"] = choice.to_json_value();
        } else if let Some(id) = key.strip_prefix("series:") {
            result["series"][id] = choice.to_json_value();
        }
    }
    (result["global"] != Value::Null || result["series"] != json!({})).then_some(result)
}

fn accounts(store: &Value) -> Option<Value> {
    let list: Vec<_> = decoded(&store["accounts"])
        .as_array()?
        .iter()
        .filter_map(JellyfinAccount::from_json_value)
        .map(|a| a.to_json_value())
        .collect();
    (!list.is_empty()).then(|| {
        json!({
            "device_id":text(&store["deviceId"]),
            "default_server_id":store["defaultServer"].as_str(),
            "accounts":list,
        })
    })
}

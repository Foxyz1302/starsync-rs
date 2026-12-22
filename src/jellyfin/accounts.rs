//! Linked Jellyfin servers: one account per ServerId, persisted in
//! a plain JSON file (`jellyfin-accounts.json` beside the identity
//! settings), unix 0600, written atomically (temp file + rename) —
//! the `state/settings.rs` pattern. A port of the storage half of
//! Dart `apps/desktop/lib/src/jellyfin/accounts.dart` (its Hive box
//! becomes one JSON file here; the env-seeded sign-in below stands
//! in for the sign-in UI until the library-shell slice).
//!
//! Only tokens this app obtained itself (password sign-in here,
//! Quick Connect in the next slice) are ever stored or used:
//! Jellyfin overwrites a token's device name and app version with
//! whatever header comes with it, so borrowing another client's
//! token would rename that client's device (accounts.dart:14-17).
//! Tokens are never logged: `Debug` redacts them.
//!
//! Env seeding (spike wiring, like `STARSYNC_SERVER`):
//! `STARSYNC_JELLYFIN=<baseUrl>|<username>|<password>` with several
//! accounts `;`-separated, e.g.
//! `http://192.168.1.5:8096|alice|s3cret;https://jelly.example.com|bob|pw`.
//! The password is the rest of its entry (it may contain `|` but not
//! `;`). Each entry is authenticated on a worker at startup and
//! stored like a sign-in.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map as JsonMap, Value};
use starsync_core::JellyfinClientInfo;

use crate::sync::IdentityStore;

/// One signed-in user on one server (accounts.dart:28-105).
#[derive(Clone, PartialEq)]
pub struct JellyfinAccount {
    pub server_id: String,
    pub server_name: String,
    pub server_version: String,
    /// Addresses this server was reached at, preferred first.
    pub urls: Vec<String>,
    pub user_id: String,
    pub user_name: String,
    pub user_image_tag: Option<String>,
    pub token: String,
    /// The server rejected this token (401 on validate/report):
    /// shown as "reconnect" by the shell slice; excluded from the
    /// own-account predicate and `report.jf` meanwhile. Persisted
    /// here because there is no Hive box to hold runtime status;
    /// startup validation refreshes it.
    pub expired: bool,
}

impl std::fmt::Debug for JellyfinAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinAccount")
            .field("server_id", &self.server_id)
            .field("server_name", &self.server_name)
            .field("server_version", &self.server_version)
            .field("urls", &self.urls)
            .field("user_id", &self.user_id)
            .field("user_name", &self.user_name)
            .field("user_image_tag", &self.user_image_tag)
            .field("token", &"<redacted>")
            .field("expired", &self.expired)
            .finish()
    }
}

impl JellyfinAccount {
    /// The preferred address (accounts.dart:49).
    pub fn base_url(&self) -> &str {
        self.urls.first().map(String::as_str).unwrap_or_default()
    }

    /// Display name: the server name, or its host (accounts.dart:55-56).
    pub fn display_name(&self) -> String {
        if !self.server_name.is_empty() {
            return self.server_name.clone();
        }
        host_of(self.base_url()).unwrap_or_else(|| self.base_url().to_owned())
    }

    pub(crate) fn to_json_value(&self) -> Value {
        let mut map = JsonMap::new();
        map.insert("serverId".into(), Value::String(self.server_id.clone()));
        map.insert("serverName".into(), Value::String(self.server_name.clone()));
        map.insert("serverVersion".into(), Value::String(self.server_version.clone()));
        map.insert(
            "urls".into(),
            Value::Array(self.urls.iter().map(|u| Value::String(u.clone())).collect()),
        );
        map.insert("userId".into(), Value::String(self.user_id.clone()));
        map.insert("userName".into(), Value::String(self.user_name.clone()));
        if let Some(tag) = &self.user_image_tag {
            map.insert("userImageTag".into(), Value::String(tag.clone()));
        }
        map.insert("token".into(), Value::String(self.token.clone()));
        map.insert("expired".into(), Value::Bool(self.expired));
        Value::Object(map)
    }

    /// Dart `fromJson` strictness (accounts.dart:87-104): a missing
    /// server id, user id, token or urls list drops the account.
    pub(crate) fn from_json_value(j: &Value) -> Option<Self> {
        let map = j.as_object()?;
        let text = |key: &str| match map.get(key) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        let server_id = text("serverId")?;
        let user_id = text("userId")?;
        let token = text("token")?;
        let urls: Vec<String> = match map.get("urls") {
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(|u| match u {
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => return None,
        };
        if server_id.is_empty() || token.is_empty() || urls.is_empty() {
            return None;
        }
        Some(Self {
            server_id,
            server_name: text("serverName").unwrap_or_default(),
            server_version: text("serverVersion").unwrap_or_default(),
            urls,
            user_id,
            user_name: text("userName").unwrap_or_default(),
            user_image_tag: text("userImageTag"),
            token,
            expired: matches!(map.get("expired"), Some(Value::Bool(true))),
        })
    }
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => authority.split(':').next().unwrap_or(authority),
    };
    (!host.is_empty()).then(|| host.to_owned())
}

/// Keep only the latest unsaved route and dismissal state. The worker
/// takes ownership before serializing, so the UI never waits for disk I/O
/// while replacing a pending browse snapshot.
#[derive(Clone, Default)]
pub(crate) struct BrowseWrite(Arc<Mutex<Option<AccountsStore>>>);

impl BrowseWrite {
    pub(crate) fn run(self) {
        let snapshot = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(store) = snapshot {
            store.write_now();
        }
    }
}

/// All linked Jellyfin servers plus the install-wide device id.
#[derive(Clone)]
pub struct AccountsStore {
    path: Option<PathBuf>,
    device_id: String,
    default_server_id: Option<String>,
    accounts: Vec<JellyfinAccount>,
    // Identity shared by unmodified clones. Route and dismissal writes
    // do not affect credentials or which server is selected.
    account_revision: std::sync::Arc<()>,
    /// Continue-row dismissals per server: continueKey → dismissed-at
    /// epoch ms (accounts.dart `dismissed:` values, newest 200 kept).
    dismissed: std::collections::HashMap<String, std::collections::HashMap<String, i64>>,
    /// Persisted browser route stack per server (Dart `browse:<id>`
    /// JSON route stack, accounts.dart:476-492; saved on every move).
    browse: std::collections::HashMap<String, Value>,
    pending_browse: Option<BrowseWrite>,
}

impl std::fmt::Debug for AccountsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountsStore")
            .field("path", &self.path)
            .field("device_id", &self.device_id)
            .field("default_server_id", &self.default_server_id)
            .field("accounts", &self.accounts)
            .finish()
    }
}

impl Default for AccountsStore {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl AccountsStore {
    /// Empty store with no file behind it (`State::default` and
    /// tests must not touch the disk).
    pub fn ephemeral() -> Self {
        Self {
            path: None,
            device_id: String::new(),
            default_server_id: None,
            accounts: Vec::new(),
            account_revision: Default::default(),
            dismissed: std::collections::HashMap::new(),
            browse: std::collections::HashMap::new(),
            pending_browse: None,
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path.clone()),
            ..Self::ephemeral()
        };
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                if let Some(Value::String(id)) = map.get("device_id") {
                    if !id.is_empty() {
                        store.device_id = id.clone();
                    }
                }
                if let Some(Value::String(def)) = map.get("default_server_id") {
                    store.default_server_id = Some(def.clone());
                }
                if let Some(Value::Array(list)) = map.get("accounts") {
                    for entry in list {
                        if let Some(account) = JellyfinAccount::from_json_value(entry) {
                            if store.accounts.iter().all(|a| a.server_id != account.server_id) {
                                store.accounts.push(account);
                            }
                        }
                    }
                }
                // Dismissals (accounts.dart continueDismissed reads):
                // string keys with integer ms values only; anything
                // else is skipped, a bad shape reads as empty.
                if let Some(Value::Object(by_server)) = map.get("browse") {
                    for (server_id, value) in by_server {
                        if !value.is_null() {
                            store.browse.insert(server_id.clone(), value.clone());
                        }
                    }
                }
                if let Some(Value::Object(by_server)) = map.get("dismissed") {
                    for (server_id, entries) in by_server {
                        if let Value::Object(entries) = entries {
                            let map_for_server: std::collections::HashMap<String, i64> = entries
                                .iter()
                                .filter_map(|(k, v)| v.as_i64().map(|ms| (k.clone(), ms)))
                                .collect();
                            if !map_for_server.is_empty() {
                                store.dismissed.insert(server_id.clone(), map_for_server);
                            }
                        }
                    }
                }
            }
        }
        if store.device_id.is_empty() {
            // Stable per install (accounts.dart:245-251): mint once.
            store.device_id = new_device_id();
            store.persist();
        }
        store
    }

    /// `jellyfin-accounts.json` beside the identity file.
    pub fn load_default() -> Self {
        let path = crate::platform::paths::data_dir_current().join("jellyfin-accounts.json");
        Self::load(path)
    }

    pub(crate) fn account_revision(&self) -> &std::sync::Arc<()> {
        &self.account_revision
    }

    fn accounts_changed(&mut self) {
        self.account_revision = Default::default();
        self.persist();
    }

    pub fn accounts(&self) -> &[JellyfinAccount] {
        &self.accounts
    }

    pub fn account(&self, server_id: &str) -> Option<&JellyfinAccount> {
        self.accounts.iter().find(|a| a.server_id == server_id)
    }

    /// The chosen default, else the first linked server
    /// (accounts.dart:205-206).
    pub fn default_account(&self) -> Option<&JellyfinAccount> {
        self.default_server_id
            .as_deref()
            .and_then(|id| self.account(id))
            .or_else(|| self.accounts.first())
    }

    /// Whether this install plays Jellyfin `<server_id>` with its
    /// own account (Dart `ownJellyfin`, media_pipeline.dart:414-416):
    /// linked and not known expired.
    pub fn own_jellyfin(&self, server_id: &str) -> bool {
        self.account(server_id).is_some_and(|a| !a.expired)
    }

    /// Server ids for `report.jf`'s linked set: every account that
    /// works, in store order (session_coordinator.dart `_jfAccessFor`).
    pub fn linked_server_ids(&self) -> Vec<String> {
        self.accounts
            .iter()
            .filter(|a| !a.expired)
            .map(|a| a.server_id.clone())
            .collect()
    }

    pub fn has_usable_account(&self) -> bool {
        self.accounts.iter().any(|a| !a.expired)
    }

    /// Stable per install; empty until loaded/minted.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The client identity every Jellyfin request sends
    /// (accounts.dart:222-228): the old app name on purpose, the
    /// hostname as device, this install's device id, our version.
    pub fn client_info(&self) -> JellyfinClientInfo {
        JellyfinClientInfo {
            client: "Watch Together".to_owned(),
            device: hostname().to_owned(),
            device_id: if self.device_id.is_empty() {
                "unknown".to_owned()
            } else {
                self.device_id.clone()
            },
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    /// Store a sign-in made by this app (accounts.dart `link`,
    /// minus the best-effort revoke of a replaced token, which
    /// rides the sign-in UI slice): replaces any account on the
    /// same server, new base URL preferred first.
    pub fn upsert(&mut self, account: JellyfinAccount) {
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.server_id == account.server_id) {
            let mut merged = account;
            for url in existing.urls.iter() {
                if !merged.urls.contains(url) {
                    merged.urls.push(url.clone());
                }
            }
            *existing = merged;
        } else {
            self.accounts.push(account);
        }
        if self.default_server_id.is_none() {
            self.default_server_id = Some(
                self.accounts
                    .last()
                    .map(|a| a.server_id.clone())
                    .unwrap_or_default(),
            )
            .filter(|id| !id.is_empty());
        }
        self.accounts_changed();
    }

    /// A 401 came back for this server's token: mark it expired
    /// (accounts.dart `markExpired`).
    pub fn mark_expired(&mut self, server_id: &str) {
        if let Some(account) = self.accounts.iter_mut().find(|a| a.server_id == server_id) {
            if !account.expired {
                account.expired = true;
                // A 401 changes status only. Invalidate access immediately and
                // let the next credential change drain this metadata write.
                self.account_revision = Default::default();
                self.queue_browse_write();
            }
        }
    }

    /// Startup validation answered on [url] (accounts.dart:353-358):
    /// that address first, fresh user name/avatar, no longer expired.
    pub fn apply_validated(&mut self, server_id: &str, url_used: &str, user_name: Option<&str>, user_image_tag: Option<String>) {
        let Some(account) = self.accounts.iter_mut().find(|a| a.server_id == server_id) else {
            return;
        };
        let name = user_name.filter(|n| !n.is_empty());
        if !account.expired && account.urls.first().is_some_and(|url| url == url_used)
            && !account.urls.iter().skip(1).any(|url| url == url_used)
            && name.is_none_or(|name| name == account.user_name)
            && account.user_image_tag == user_image_tag
        {
            return;
        }
        account.urls.retain(|u| u != url_used);
        account.urls.insert(0, url_used.to_owned());
        if let Some(name) = name {
            name.clone_into(&mut account.user_name);
        }
        account.user_image_tag = user_image_tag;
        account.expired = false;
        // Validation only refreshes metadata for a stored token. Use the
        // browse queue so later sign-out still drains it before removal.
        self.account_revision = Default::default();
        self.queue_browse_write();
    }

    /// Make [server_id] the default account (Settings' "Use as
    /// default"); unknown ids are ignored.
    pub fn set_default(&mut self, server_id: &str) {
        if self.account(server_id).is_some() && self.default_server_id.as_deref() != Some(server_id) {
            self.default_server_id = Some(server_id.to_owned());
            self.account_revision = Default::default();
            self.queue_browse_write();
        }
    }

    /// The browser's saved route stack on [server_id].
    pub fn browse_location(&self, server_id: &str) -> Option<&Value> {
        self.browse.get(server_id)
    }

    /// Save [location] (encoded route stack) for [server_id]
    /// (Dart `saveBrowseLocation`, accounts.dart:485-492).
    pub fn save_browse_location(&mut self, server_id: &str, location: Value) {
        if self.browse.get(server_id) == Some(&location) {
            return;
        }
        self.browse.insert(server_id.to_owned(), location);
        self.queue_browse_write();
    }

    /// Continue-row entries removed by hand on [server_id]
    /// (key → when, epoch ms) — accounts.dart `continueDismissed`.
    pub fn continue_dismissed(&self, server_id: &str) -> std::collections::HashMap<String, i64> {
        self.dismissed.get(server_id).cloned().unwrap_or_default()
    }

    /// Keeps [key] out of the Continue row on [server_id] until it is
    /// played after [at_ms]. The newest 200 are kept
    /// (accounts.dart `dismissContinue`).
    pub fn dismiss_continue(&mut self, server_id: &str, key: &str, at_ms: i64) {
        let entries = self.dismissed.entry(server_id.to_owned()).or_default();
        entries.insert(key.to_owned(), at_ms);
        if entries.len() > 200 {
            let mut all: Vec<(String, i64)> = entries.iter().map(|(k, v)| (k.clone(), *v)).collect();
            all.sort_by(|a, b| b.1.cmp(&a.1));
            all.truncate(200);
            *entries = all.into_iter().collect();
        }
        self.queue_browse_write();
    }

    /// Forget an account locally (sign-out's storage half).
    pub fn remove(&mut self, server_id: &str) {
        self.accounts.retain(|a| a.server_id != server_id);
        if self.default_server_id.as_deref() == Some(server_id) {
            self.default_server_id = self.accounts.first().map(|a| a.server_id.clone());
        }
        self.accounts_changed();
    }

    fn queue_browse_write(&mut self) {
        if self.path.is_none() { return; }
        let mut snapshot = self.clone();
        // The snapshot must not retain a reference to its own queue.
        snapshot.pending_browse = None;
        let pending = self.pending_browse.get_or_insert_with(Default::default);
        let replaced = pending.0.lock().unwrap_or_else(|e| e.into_inner()).replace(snapshot);
        if replaced.is_none() {
            crate::state::settings::persist_browse(pending.clone());
        }
    }

    fn persist(&mut self) {
        // A sign-out or credential change must never be overwritten by
        // an older route write. Preserve synchronous durability here.
        if self.pending_browse.take().is_some() {
            crate::state::settings::flush_persist_worker();
        }
        self.write_now();
    }

    fn write_now(&self) {
        let Some(path) = &self.path else { return };
        let mut map = JsonMap::new();
        map.insert("device_id".into(), Value::String(self.device_id.clone()));
        match &self.default_server_id {
            Some(def) => {
                map.insert("default_server_id".into(), Value::String(def.clone()));
            }
            None => {
                map.insert("default_server_id".into(), Value::Null);
            }
        }
        map.insert(
            "accounts".into(),
            Value::Array(self.accounts.iter().map(JellyfinAccount::to_json_value).collect()),
        );
        if !self.dismissed.is_empty() {
            let mut by_server = JsonMap::new();
            for (server_id, entries) in &self.dismissed {
                let mut obj = JsonMap::new();
                for (key, ms) in entries {
                    obj.insert(key.clone(), Value::Number((*ms).into()));
                }
                by_server.insert(server_id.clone(), Value::Object(obj));
            }
            map.insert("dismissed".into(), Value::Object(by_server));
        }
        if !self.browse.is_empty() {
            let mut by_server = JsonMap::new();
            for (server_id, location) in &self.browse {
                by_server.insert(server_id.clone(), location.clone());
            }
            map.insert("browse".into(), Value::Object(by_server));
        }
        let body = serde_json::to_string(&Value::Object(map)).unwrap_or_default();
        write_atomic_0600(path, &body);
    }
}

/// Write [body] to [path] atomically (temp file + rename), mode
/// 0600 on unix — the settings.rs pattern. Failures are silent,
/// like `ConnectSettings::persist` (the file is a cache of what a
/// sign-in already proved; a failed write surfaces as a re-sign-in
/// next start, never as corrupt state).
pub(crate) fn write_atomic_0600(path: &std::path::Path, body: &str) {
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into()),
        std::process::id()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 16 random bytes as 32 hex chars (accounts.dart:266-269), from
/// `/dev/urandom`; a time/pid xorshift stands in where that is
/// unreadable (non-Linux).
fn new_device_id() -> String {
    let mut bytes = [0u8; 16];
    // NOTE: read_exact, never fs::read — /dev/urandom has no EOF,
    // so read-to-end allocates forever (OOM-killed the test binary
    // at ~14G anon RSS on 2026-12-17).
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes))
        .is_ok();
    if !filled {
        let mut state = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32)
            ^ 0x9e37_79b9_7f4a_7c15;
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state >> 32) as u8;
        }
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The device name sent to Jellyfin: the hostname, or "Desktop"
/// (accounts.dart:230-237).
fn hostname() -> &'static str {
    static HOST: std::sync::LazyLock<String> = std::sync::LazyLock::new(read_hostname);
    HOST.as_str()
}

fn read_hostname() -> String {
    // Bounded read: procfs files report size 0 and some never EOF
    // usefully; a hostname is one short line either way.
    let text = std::fs::File::open("/proc/sys/kernel/hostname").ok().and_then(|file| {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::Read::take(file, 256).read_to_string(&mut buf).ok().map(|_| buf)
    });
    if let Some(text) = text {
        let name = text.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    match std::env::var("HOSTNAME") {
        Ok(name) if !name.trim().is_empty() => name.trim().to_owned(),
        _ => match std::env::var("COMPUTERNAME") {
            // Windows sets COMPUTERNAME; /proc above never exists there.
            Ok(name) if !name.trim().is_empty() => name.trim().to_owned(),
            _ => "Desktop".to_owned(),
        },
    }
}

/// One env-seeded sign-in (`STARSYNC_JELLYFIN`, see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvAccount {
    pub base_url: String,
    pub username: String,
    pub password: String,
}

/// Parses `STARSYNC_JELLYFIN`'s value: `;`-separated
/// `<baseUrl>|<username>|<password>` entries (password = the rest
/// of its entry). Malformed entries are skipped.
pub fn env_accounts(text: &str) -> Vec<EnvAccount> {
    let mut out = Vec::new();
    for entry in text.split(';') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, '|');
        let (Some(base), Some(user), Some(password)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let base = base.trim();
        let user = user.trim();
        if base.is_empty() || user.is_empty() {
            continue;
        }
        out.push(EnvAccount {
            base_url: base.to_owned(),
            username: user.to_owned(),
            password: password.to_owned(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(server_id: &str, token: &str) -> JellyfinAccount {
        JellyfinAccount {
            server_id: server_id.to_owned(),
            server_name: format!("Server {server_id}"),
            server_version: "10.11.11".to_owned(),
            urls: vec!["http://192.168.1.5:8096".to_owned()],
            user_id: "user1".to_owned(),
            user_name: "alice".to_owned(),
            user_image_tag: None,
            token: token.to_owned(),
            expired: false,
        }
    }

    #[test]
    fn accounts_round_trip_0600_and_token_never_in_debug() {
        let dir = std::env::temp_dir().join(format!("starsync-jf-accounts-{}", std::process::id()));
        let path = dir.join("jellyfin-accounts.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = AccountsStore::load(path.clone());
        assert_eq!(store.device_id().len(), 32, "device id minted");
        assert!(store.device_id().bytes().all(|b| b.is_ascii_hexdigit()));
        store.upsert(account("srv1", "SECRET-TOKEN-1"));
        store.upsert(account("srv2", "SECRET-TOKEN-2"));
        assert!(store.own_jellyfin("srv1"));
        assert!(!store.own_jellyfin("nope"));
        assert_eq!(store.linked_server_ids(), vec!["srv1", "srv2"]);

        let debugged = format!("{store:?}");
        assert!(!debugged.contains("SECRET-TOKEN"), "token never in Debug: {debugged}");
        assert!(debugged.contains("<redacted>"));

        crate::state::settings::flush_persist_worker();
        let reloaded = AccountsStore::load(path.clone());
        assert_eq!(reloaded.accounts.len(), 2);
        assert_eq!(reloaded.account("srv1").unwrap().token, "SECRET-TOKEN-1");
        assert_eq!(reloaded.device_id(), store.device_id(), "device id stable");
        assert_eq!(reloaded.default_account().unwrap().server_id, "srv1");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "accounts file is 0600");
        }

        // Re-link replaces in place, urls merged preferred-first.
        let mut again = account("srv1", "SECRET-TOKEN-3");
        again.urls = vec!["https://jelly.example.com".to_owned()];
        let mut store = reloaded;
        store.upsert(again);
        assert_eq!(store.accounts.len(), 2);
        let a = store.account("srv1").unwrap();
        assert_eq!(a.base_url(), "https://jelly.example.com");
        assert_eq!(a.urls.len(), 2);
        assert_eq!(a.token, "SECRET-TOKEN-3");

        // Browse location per server round-trips in the same JSON.
        store.save_browse_location("srv1", serde_json::json!([{"r": "lib", "id": "v1", "name": "Shows", "type": "CollectionFolder"}]));
        crate::state::settings::flush_persist_worker();
        let reloaded = AccountsStore::load(path.clone());
        assert_eq!(
            reloaded.browse_location("srv1").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1),
            "saved browse location reloads"
        );
        assert!(reloaded.browse_location("srv2").is_none());
        let mut store = reloaded;
        // Expiry drops it from the predicate and the linked set.
        store.mark_expired("srv1");
        assert!(!store.own_jellyfin("srv1"));
        assert_eq!(store.linked_server_ids(), vec!["srv2"]);
        crate::state::settings::flush_persist_worker();
        assert!(AccountsStore::load(path).account("srv1").unwrap().expired);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_validation_skips_unchanged_accounts_and_coalesces_profile_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let mut store = AccountsStore::load(path.clone());
        store.upsert(account("first", "fixture"));
        store.upsert(account("second", "fixture"));
        let revision = store.account_revision().clone();
        let saved = store.account("second").unwrap().clone();
        store.apply_validated("second", saved.base_url(), Some(""), saved.user_image_tag.clone());
        assert!(std::sync::Arc::ptr_eq(&revision, store.account_revision()));
        assert!(store.pending_browse.is_none());
        store.set_default("second");
        store.apply_validated("second", "https://new.invalid", Some("New"), Some("tag".into()));
        assert!(!std::sync::Arc::ptr_eq(&revision, store.account_revision()));
        crate::state::settings::flush_persist_worker();
        let loaded = AccountsStore::load(path);
        let selected = loaded.default_account().unwrap();
        assert_eq!(selected.server_id, "second");
        assert_eq!(selected.base_url(), "https://new.invalid");
        assert_eq!(selected.user_name, "New");
        assert_eq!(selected.user_image_tag.as_deref(), Some("tag"));
    }

    #[test]
    fn queued_expiry_cannot_overwrite_relinked_or_removed_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let mut store = AccountsStore::load(path.clone());
        store.upsert(account("srv", "first"));
        let linked = store.account_revision().clone();
        store.mark_expired("srv");
        assert!(store.pending_browse.is_some());
        let expired = store.account_revision().clone();
        assert!(!Arc::ptr_eq(&linked, &expired));
        store.mark_expired("srv");
        assert!(Arc::ptr_eq(&expired, store.account_revision()));

        store.upsert(account("srv", "replacement"));
        assert!(AccountsStore::load(path.clone()).own_jellyfin("srv"));
        crate::state::settings::flush_persist_worker();
        let saved = AccountsStore::load(path.clone());
        assert_eq!(saved.account("srv").unwrap().token, "replacement");
        assert!(saved.own_jellyfin("srv"));

        store.mark_expired("srv");
        store.remove("srv");
        assert!(AccountsStore::load(path.clone()).account("srv").is_none());
        crate::state::settings::flush_persist_worker();
        assert!(AccountsStore::load(path).account("srv").is_none());
    }

    #[test]
    fn queued_navigation_cannot_restore_a_signed_out_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let mut store = AccountsStore::load(path.clone());
        store.upsert(account("srv", "fixture"));
        for page in 0..50 {
            store.save_browse_location("srv", serde_json::json!({"page": page}));
        }
        store.remove("srv");
        drop(store);
        crate::state::settings::flush_persist_worker();
        let saved = AccountsStore::load(path);
        assert!(saved.account("srv").is_none());
        assert_eq!(saved.browse_location("srv"), Some(&serde_json::json!({"page": 49})));
    }

    #[test]
    fn dismissed_continue_round_trips_and_keeps_newest_200() {
        // accounts.dart:497-524: per-server key -> ms, newest 200.
        let dir = std::env::temp_dir().join(format!("starsync-jf-dismissed-{}", std::process::id()));
        let path = dir.join("jellyfin-accounts.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = AccountsStore::load(path.clone());
        store.dismiss_continue("srv1", "show-a", 1_000);
        store.dismiss_continue("srv1", "show-b", 2_000);
        store.dismiss_continue("srv2", "show-c", 3_000);
        let got = store.continue_dismissed("srv1");
        assert_eq!(got.len(), 2);
        assert_eq!(got["show-a"], 1_000);
        assert!(store.continue_dismissed("nope").is_empty());

        crate::state::settings::flush_persist_worker();
        let reloaded = AccountsStore::load(path.clone());
        assert_eq!(reloaded.continue_dismissed("srv1")["show-b"], 2_000);
        assert_eq!(reloaded.continue_dismissed("srv2")["show-c"], 3_000);

        // Cap: newest 200 per server survive.
        let mut capped = AccountsStore::ephemeral();
        for n in 0..205 {
            capped.dismiss_continue("srv", &format!("k{n}"), n);
        }
        let kept = capped.continue_dismissed("srv");
        assert_eq!(kept.len(), 200);
        assert!(!kept.contains_key("k0") && !kept.contains_key("k4"), "oldest dropped");
        assert_eq!(kept["k204"], 204);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "dismissed rides the 0600 accounts file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_account_json_is_dropped_like_dart() {
        // accounts.dart:87-104: sid/uid/token/urls required.
        for bad in [
            r#"{"serverId":"","userId":"u","token":"t","urls":["http://h"]}"#,
            r#"{"serverId":"s","userId":"u","token":"","urls":["http://h"]}"#,
            r#"{"serverId":"s","userId":"u","token":"t","urls":[]}"#,
            r#"{"serverId":"s","token":"t","urls":["http://h"]}"#,
            r#"{"serverId":"s","userId":"u","token":"t"}"#,
        ] {
            assert_eq!(JellyfinAccount::from_json_value(&serde_json::from_str(bad).unwrap()), None, "{bad}");
        }
    }

    #[test]
    fn env_format_parses_entries_and_keeps_password_tail() {
        let parsed = env_accounts(
            "http://192.168.1.5:8096|alice|s3cret; https://jelly.example.com|bob|p|pe ;junk|only-two",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].base_url, "http://192.168.1.5:8096");
        assert_eq!(parsed[0].username, "alice");
        assert_eq!(parsed[0].password, "s3cret");
        assert_eq!(parsed[1].password, "p|pe", "password is the rest of its entry");
        assert!(env_accounts("").is_empty());
        assert!(env_accounts(" | | ").is_empty());
    }

    #[test]
    fn client_info_matches_dart_accounts() {
        // accounts.dart:222-228.
        let mut store = AccountsStore::ephemeral();
        let info = store.client_info();
        assert_eq!(info.client, "Watch Together");
        assert_eq!(info.device_id, "unknown", "empty device id reads unknown");
        assert!(!info.device.is_empty());
        assert_eq!(info.device, hostname());
        assert!(std::ptr::eq(hostname(), hostname()));
        store.device_id = "abc123".to_owned();
        assert_eq!(store.client_info().device_id, "abc123");
    }
}

use super::*;
use crate::state::settings::base64_encode;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::HashMap, fs, path::Path};

fn pair() -> Ed25519KeyPair {
    let pkcs = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(pkcs.as_ref()).unwrap()
}

struct Signer(Ed25519KeyPair);

impl Signer {
    fn new() -> Self {
        Self(pair())
    }

    fn key(&self) -> String {
        base64_encode(self.0.public_key().as_ref())
    }

    fn sign(&self, bytes: &[u8]) -> Vec<u8> {
        format!("{}\n", base64_encode(self.0.sign(bytes).as_ref())).into_bytes()
    }
}

#[derive(Default)]
struct Hosts {
    files: HashMap<String, Vec<u8>>,
    hits: RefCell<Vec<String>>,
}

impl Hosts {
    fn publish(&mut self, url: &str, value: &Value, signer: Option<&Signer>) {
        let body = serde_json::to_vec(value).unwrap();
        self.files.insert(url.to_owned(), body.clone());
        if let Some(signer) = signer {
            self.files.insert(format!("{url}.sig"), signer.sign(&body));
        } else {
            self.files.remove(&format!("{url}.sig"));
        }
    }

    fn fetch(&self) -> impl Fn(&str, usize) -> Result<Vec<u8>> + '_ {
        move |url, limit| {
            self.hits.borrow_mut().push(url.to_owned());
            let data = self.files.get(url).ok_or("missing")?;
            if data.len() > limit {
                return Err("too large");
            }
            Ok(data.clone())
        }
    }
}

fn url(path: &str) -> String {
    format!("https://hosts.example{path}")
}

fn config(serial: u64, config_urls: &[&str], stable: &str, next_key: Option<&str>) -> Value {
    let mut value = json!({
        "schema": 1,
        "serial": serial,
        "configUrls": config_urls,
        "updates": {
            "stable": [stable],
            "dev": ["https://d/m.json"],
        },
    });
    if let Some(next_key) = next_key {
        value["nextKey"] = json!(next_key);
    }
    value
}

fn source(
    dir: Option<&Path>,
    extra: Option<&str>,
    urls: Vec<String>,
    keys: Vec<String>,
) -> RemoteConfigSource {
    RemoteConfigSource::new(
        dir.map(Path::to_path_buf),
        extra.map(str::to_owned),
        keys,
        urls,
        RemoteConfig::built_in(),
    )
}

#[test]
fn from_json_reads_schema_one_and_drops_non_https_addresses() {
    let signer = Signer::new();
    let key_a = signer.key();
    let mut value = config(3, &[], "https://s/m.json", None);
    value["configUrls"] = json!(["https://x/c.json", "ftp://x/c.json", 7, "http://x/c.json"]);
    let cfg = RemoteConfig::from_json(&value).unwrap();
    assert_eq!(cfg.serial, 3);
    assert_eq!(cfg.config_urls, ["https://x/c.json"]);
    assert_eq!(cfg.stable, ["https://s/m.json"]);
    assert_eq!(cfg.dev, ["https://d/m.json"]);
    assert_eq!(cfg.next_key, None);

    let with_key = config(1, &[], "https://s/m.json", Some(&format!("  {key_a}  ")));
    let parsed = RemoteConfig::from_json(&with_key).unwrap();
    assert_eq!(parsed.next_key.as_deref(), Some(key_a.as_str()));
}

#[test]
fn from_json_refuses_other_schema_bad_serial_urls_or_next_key() {
    let mut schema = config(1, &[], "https://s/m.json", None);
    schema["schema"] = json!(2);
    assert!(RemoteConfig::from_json(&schema).is_err());

    let mut zero = config(0, &[], "https://s/m.json", None);
    assert!(RemoteConfig::from_json(&zero).is_err());
    zero["serial"] = json!(-1);
    assert!(RemoteConfig::from_json(&zero).is_err());

    let mut string_serial = config(1, &[], "https://s/m.json", None);
    string_serial["serial"] = json!("2");
    assert!(RemoteConfig::from_json(&string_serial).is_err());

    assert!(RemoteConfig::from_json(&config(1, &[], "not a url", None)).is_err());

    let mut no_updates = config(1, &[], "https://s/m.json", None);
    no_updates["updates"] = Value::Null;
    assert!(RemoteConfig::from_json(&no_updates).is_err());

    let mut bad_key = config(1, &[], "https://s/m.json", None);
    bad_key["nextKey"] = json!("abc");
    assert!(RemoteConfig::from_json(&bad_key).is_err());

    assert!(RemoteConfig::from_json(&json!([])).is_err());
    assert!(
        RemoteConfig::from_json(&json!({
            "schema": 1,
            "serial": 1,
            "updates": {"stable": ["https://s/m.json"], "dev": []}
        }))
        .is_err()
    );
}

#[test]
fn no_copy_anywhere_uses_built_in_values() {
    let signer = Signer::new();
    let key_a = signer.key();
    let hosts = Hosts::default();
    let mut s = source(
        None,
        None,
        vec![url("/one.json"), url("/two.json")],
        vec![key_a.clone()],
    );
    let cfg = s.refresh_with(hosts.fetch());
    assert_eq!(cfg.serial, 0);
    assert_eq!(cfg.stable, [STABLE_MANIFEST_URL]);
    assert_eq!(s.keys().to_vec(), vec![key_a]);
}

#[test]
fn first_good_copy_with_higher_serial_is_taken_and_saved() {
    let a = Signer::new();
    let key_a = a.key();
    let mut hosts = Hosts::default();
    let one = url("/one.json");
    let two = url("/two.json");
    let urls = vec![one.clone(), two.clone()];
    hosts.publish(&one, &config(2, &[], "https://one/m.json", None), Some(&a));
    hosts.publish(&two, &config(3, &[], "https://two/m.json", None), Some(&a));
    let dir = tempfile::tempdir().unwrap();
    let mut s = source(Some(dir.path()), None, urls.clone(), vec![key_a]);

    let cfg = s.refresh_with(hosts.fetch());
    assert_eq!(cfg.stable, ["https://one/m.json"]);
    assert!(!hosts.hits.borrow().iter().any(|hit| hit == &urls[1]));
    assert!(dir.path().join(CONFIG_FILE_NAME).exists());

    assert_eq!(s.refresh_with(hosts.fetch()).stable, ["https://two/m.json"]);
    assert_eq!(s.refresh_with(hosts.fetch()).serial, 3);
}

#[test]
fn unsigned_or_foreign_signed_config_is_refused_and_next_address_tried() {
    let a = Signer::new();
    let c = Signer::new();
    let mut hosts = Hosts::default();
    let one = url("/one.json");
    let two = url("/two.json");
    let three = url("/three.json");
    hosts.publish(&one, &config(5, &[], "https://evil/m.json", None), None);
    hosts.publish(&two, &config(6, &[], "https://evil/m.json", None), Some(&c));
    hosts.publish(
        &three,
        &config(2, &[], "https://good/m.json", None),
        Some(&a),
    );
    let mut s = source(None, None, vec![one, two, three], vec![a.key()]);
    let cfg = s.refresh_with(hosts.fetch());
    assert_eq!(cfg.stable, ["https://good/m.json"]);
    assert_eq!(cfg.serial, 2);
    let bytes = serde_json::to_vec(&config(9, &[], "https://s/m.json", None)).unwrap();
    assert!(matches!(
        s.accept(&bytes, None),
        Err(ConfigError::Refused { .. })
    ));
}

#[test]
fn every_fetch_fails_falls_back_to_saved_copy_and_ignores_tampered_saved_copy() {
    let a = Signer::new();
    let key_a = a.key();
    let mut hosts = Hosts::default();
    let one = url("/one.json");
    let two = url("/two.json");
    let urls = vec![one.clone(), two.clone()];
    hosts.publish(
        &one,
        &config(4, &[], "https://saved/m.json", None),
        Some(&a),
    );
    let dir = tempfile::tempdir().unwrap();
    source(Some(dir.path()), None, urls.clone(), vec![key_a.clone()]).refresh_with(hosts.fetch());

    hosts.files.clear();
    let mut later = source(Some(dir.path()), None, urls.clone(), vec![key_a.clone()]);
    let cfg = later.refresh_with(hosts.fetch());
    assert_eq!(cfg.serial, 4);
    assert_eq!(cfg.stable, ["https://saved/m.json"]);

    fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        serde_json::to_vec(&config(9, &[], "https://evil/m.json", None)).unwrap(),
    )
    .unwrap();
    let mut tampered = source(Some(dir.path()), None, urls, vec![key_a]);
    tampered.load();
    assert_eq!(tampered.current().serial, 0);
}

#[test]
fn config_setting_then_copy_urls_then_built_in_list() {
    let a = Signer::new();
    let c = Signer::new();
    let key_a = a.key();
    let mut hosts = Hosts::default();
    let mirror = url("/mirror.json");
    let moved = url("/moved.json");
    let one = url("/one.json");
    let two = url("/two.json");
    hosts.publish(
        &mirror,
        &config(2, &[moved.as_str()], "https://s/m.json", None),
        Some(&a),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut s = source(
        Some(dir.path()),
        Some(&mirror),
        vec![one.clone(), two.clone()],
        vec![key_a.clone()],
    );
    assert_eq!(s.candidates().first(), Some(&mirror));
    assert_eq!(s.refresh_with(hosts.fetch()).serial, 2);
    assert_eq!(
        s.candidates(),
        vec![mirror.clone(), moved.clone(), one.clone(), two.clone()]
    );

    hosts.publish(
        &moved,
        &config(3, &[], "https://moved/m.json", None),
        Some(&a),
    );
    hosts.publish(&one, &config(7, &[], "https://one/m.json", None), Some(&a));
    assert_eq!(
        s.refresh_with(hosts.fetch()).stable,
        ["https://moved/m.json"]
    );

    hosts.publish(
        &mirror,
        &config(50, &[], "https://evil/m.json", None),
        Some(&c),
    );
    assert_eq!(s.refresh_with(hosts.fetch()).stable, ["https://one/m.json"]);

    let fresh = source(
        Some(dir.path()),
        Some("  not a url "),
        vec![one.clone(), two.clone()],
        vec![key_a],
    );
    assert_eq!(fresh.candidates(), vec![one, two]);
}

#[test]
fn key_handover_trusts_next_key_then_retires_old_key_when_new_one_signs() {
    let a = Signer::new();
    let b = Signer::new();
    let c = Signer::new();
    let key_a = a.key();
    let key_b = b.key();
    let key_c = c.key();
    let mut hosts = Hosts::default();
    let one = url("/one.json");
    let two = url("/two.json");
    hosts.publish(
        &one,
        &config(2, &[], "https://s/m.json", Some(&key_b)),
        Some(&a),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut s = source(
        Some(dir.path()),
        None,
        vec![one.clone(), two.clone()],
        vec![key_a.clone()],
    );
    s.refresh_with(hosts.fetch());
    assert_eq!(s.keys().to_vec(), vec![key_a.clone(), key_b.clone()]);

    hosts.publish(
        &one,
        &config(3, &[], "https://s/m.json", Some(&key_b)),
        Some(&b),
    );
    s.refresh_with(hosts.fetch());
    assert_eq!(s.current().serial, 3);
    assert_eq!(s.keys().to_vec(), vec![key_b.clone()]);
    assert!(dir.path().join(CONFIG_KEYS_FILE_NAME).exists());

    hosts.publish(
        &one,
        &config(4, &[], "https://old-key/m.json", None),
        Some(&a),
    );
    assert_eq!(s.refresh_with(hosts.fetch()).serial, 3);

    let mut later = source(Some(dir.path()), None, vec![], vec![key_a.clone()]);
    later.load();
    assert_eq!(later.keys().to_vec(), vec![key_b.clone()]);
    assert_eq!(later.current().serial, 3);

    hosts.publish(
        &one,
        &config(5, &[], "https://s/m.json", Some(&key_c)),
        Some(&c),
    );
    assert_eq!(s.refresh_with(hosts.fetch()).serial, 3);
    assert_eq!(s.keys().to_vec(), vec![key_b]);
}

#[test]
fn without_data_folder_nothing_is_kept() {
    let a = Signer::new();
    let mut hosts = Hosts::default();
    let one = url("/one.json");
    hosts.publish(&one, &config(2, &[], "https://s/m.json", None), Some(&a));
    let dir = tempfile::tempdir().unwrap();
    let mut s = source(None, None, vec![one], vec![a.key()]);
    assert_eq!(s.refresh_with(hosts.fetch()).serial, 2);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn built_in_mapping_matches_the_rust_publisher_paths() {
    assert_eq!(RemoteConfig::built_in().stable, [STABLE_MANIFEST_URL]);
    assert_eq!(RemoteConfig::built_in().dev, [DEV_MANIFEST_URL]);
    for address in [CONFIG_URL, STABLE_MANIFEST_URL, DEV_MANIFEST_URL] {
        assert!(crate::update::valid_address(address), "{address}");
        assert!(
            address.starts_with(
                "https://raw.githubusercontent.com/Foxyz1302/starsync-rs/main/updates/"
            )
        );
    }
}

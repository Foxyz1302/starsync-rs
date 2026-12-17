//! Resolve pasted links on their linked account. Keep the account and image
//! URLs local, and send only the public reference and bounded thumbnail.
use super::*;
use crate::jellyfin::{AccountSnap, client::JellyfinClient};
use starsync_core::{ItemKind, JellyfinItem};
use std::{collections::VecDeque, sync::mpsc, time::Duration};

struct Pick {
    reference: JellyfinRef,
    next: bool,
    user: String,
    base: String,
}

#[derive(Default)]
pub(crate) struct Pending {
    picks: VecDeque<Pick>,
    active: Option<mpsc::Receiver<Result<Option<Details>, String>>>,
}

struct Details {
    reference: JellyfinRef,
    identity: Option<Value>,
    thumb: String,
}

fn identity(item: &JellyfinItem, series: Option<&JellyfinItem>) -> Option<Value> {
    if !crate::state::library::is_playable(item) {
        return None;
    }
    let episode = item.kind() == ItemKind::Episode;
    let special = episode && item.parent_index_number == Some(0);
    let title = if episode {
        item.series_name
            .as_ref()
            .or_else(|| series.map(|s| &s.name))
            .unwrap_or(&item.name)
    } else {
        &item.name
    };
    let kind = if special {
        "extra"
    } else if episode {
        "episode"
    } else {
        "movie"
    };
    let mut r = serde_json::json!({"kind":kind,"title":clean_queue_text(title)});
    if episode && !special {
        if let Some(n) = item.parent_index_number {
            r["season"] = n.into();
        }
        if let Some(n) = item.index_number {
            r["ep"] = n.into();
        }
    }
    // Episode provider IDs identify the episode, not the series.
    if let Some(owner) = if episode { series } else { Some(item) } {
        for (name, key) in [("AniList", "anilistId"), ("Tvdb", "tvdbId")] {
            if let Some(id) = owner.provider_id(name).filter(|n| *n > 0) {
                r[key] = id.into();
            }
        }
    }
    Some(r)
}

fn lookup(account: AccountSnap, original: JellyfinRef) -> Result<Option<Details>, String> {
    let client = JellyfinClient::with_auth(
        &account.base_url,
        account.client_info,
        Some(account.token),
        Some(account.user_id),
        Duration::from_secs(5),
    );
    let item = match client.item(&original.item_id) {
        Ok(item) if item.id == original.item_id => item,
        Err(e) if e.is_unauthorized() => {
            return Err(
                "Jellyfin sign-in expired — reconnect it in Settings → Library & accounts".into(),
            );
        }
        _ => return Ok(None),
    };
    if !crate::state::library::is_playable(&item) {
        return Err("Choose a Jellyfin episode or movie to add to Up next".into());
    }
    let mut reference = JellyfinRef::from_item(&item, &original.server_id);
    if original.media_source_id.is_some() {
        reference.media_source_id = original.media_source_id;
    }
    let series = item
        .series_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .and_then(|id| {
            client
                .item(id)
                .ok()
                .filter(|s| s.id == id && s.kind() == ItemKind::Series)
        });
    let thumb = crate::state::library::card_image_ref(&item, true)
        .and_then(|image| {
            crate::jellyfin::client::fetch_image(&client.image_url(&image, Some(480), None, 82))
                .ok()
        })
        .and_then(|bytes| crate::state::art::shrink_thumb(&bytes))
        .map(|bytes| base64_encode(&bytes))
        .unwrap_or_default();
    Ok(Some(Details {
        identity: identity(&item, series.as_ref()),
        reference,
        thumb,
    }))
}

impl State {
    pub(crate) fn queue_adding(&self) -> bool {
        self.queue_add_pending.is_some() || !self.jf_queue.picks.is_empty()
    }

    pub(super) fn queue_jellyfin_link(
        &mut self,
        reference: JellyfinRef,
        next: bool,
    ) -> Result<(), String> {
        let account = self
            .account_snap(&reference.server_id)
            .ok_or("Jellyfin server is no longer linked")?;
        if self.jf_queue.picks.len() >= starsync_core::constants::MAX_QUEUE_ITEMS as usize {
            return Err("Too many pending items".into());
        }
        self.jf_queue.picks.push_back(Pick {
            reference,
            next,
            user: account.user_id,
            base: account.base_url,
        });
        self.queue_add_note = None;
        Ok(())
    }

    pub(crate) fn poll_jellyfin_queue(&mut self, now: f64) -> bool {
        let Some(pick) = self.jf_queue.picks.front() else {
            return false;
        };
        let current = self.jellyfin_accounts.as_ref().is_some_and(|store| {
            lock(store)
                .account(&pick.reference.server_id)
                .is_some_and(|a| !a.expired && a.user_id == pick.user && a.base_url() == pick.base)
        });
        let account = current
            .then(|| self.account_snap(&pick.reference.server_id))
            .flatten();
        let result = if let Some(account) = account {
            if let Some(rx) = &self.jf_queue.active {
                match rx.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => return false,
                    Err(_) => Ok(None),
                }
            } else {
                let reference = pick.reference.clone();
                let (send, rx) = mpsc::channel();
                let wake = self.waker.clone();
                std::thread::spawn(move || {
                    let _ = send.send(lookup(account, reference));
                    if let Some(wake) = wake {
                        wake();
                    }
                });
                self.jf_queue.active = Some(rx);
                return true;
            }
        } else {
            Err("Jellyfin account changed while adding to Up next".into())
        };
        self.jf_queue.active = None;
        let pick = self.jf_queue.picks.pop_front().unwrap();
        let result = result.and_then(|data| {
            let details = data.unwrap_or(Details {
                reference: pick.reference,
                identity: None,
                thumb: String::new(),
            });
            self.send_jellyfin_pick(
                &details.reference,
                pick.next,
                now,
                details.identity,
                &details.thumb,
            )
        });
        if let Err(e) = result {
            self.queue_add_note = Some(e);
        }
        if self.link_queue_pending && !self.queue_adding() {
            self.link_queue_pending = false;
            self.link_busy = false;
        }
        true
    }

    pub(crate) fn queue_browsed_item(
        &mut self,
        server: &str,
        item: &JellyfinItem,
        next: bool,
        now: f64,
    ) -> Result<(), String> {
        let (identity, thumb) = self.browsed_queue_data(server, item);
        self.send_jellyfin_pick(
            &JellyfinRef::from_item(item, server),
            next,
            now,
            identity,
            &thumb,
        )
    }

    pub(super) fn browsed_queue_data(
        &self,
        server: &str,
        item: &JellyfinItem,
    ) -> (Option<Value>, String) {
        let series = self
            .details
            .as_ref()
            .filter(|d| d.server_id == server)
            .and_then(|d| d.series.as_ref())
            .filter(|s| Some(s.id.as_str()) == item.series_id.as_deref())
            .or_else(|| {
                self.series_page()
                    .filter(|p| p.server_id == server)
                    .map(|p| &p.series)
            })
            .filter(|s| Some(s.id.as_str()) == item.series_id.as_deref());
        let thumb = [
            self.episode_image_url(server, item, 176.),
            self.details_episode_image_url(server, item),
            self.card_image_url(server, item, true),
            self.card_image_url(server, item, false),
        ]
        .into_iter()
        .flatten()
        .filter_map(|url| self.image_bytes.get(&url))
        .find(|b| b.len() <= starsync_core::constants::MAX_POSTER_BYTES as usize)
        .map(|bytes| base64_encode(bytes))
        .unwrap_or_default();
        (identity(item, series), thumb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn item(data: Value) -> JellyfinItem {
        JellyfinItem::from_json(data.as_object().unwrap())
    }
    #[test]
    fn specials_and_episode_ids_are_not_show_numbers() {
        let special = item(
            json!({"Type":"Episode","Name":"Special","SeriesName":"Show","ParentIndexNumber":0,"IndexNumber":1,"ProviderIds":{"Tvdb":"123"}}),
        );
        assert_eq!(
            identity(&special, None).unwrap(),
            json!({"kind":"extra","title":"Show"})
        );
        let movie = item(
            json!({"Type":"Movie","Name":"Movie","ProviderIds":{"Tvdb":"234","AniList":"345"}}),
        );
        assert_eq!(
            identity(&movie, None).unwrap(),
            json!({"kind":"movie","title":"Movie","tvdbId":234,"anilistId":345})
        );
    }

    #[test]
    fn missing_metadata_falls_back_and_folders_are_rejected() {
        let (base, _server) = crate::schedule::tests::fixture(|path, _| match path {
            "/Items/folder" => json!({"Id":"folder","Type":"Series","IsFolder":true}),
            _ => json!({}),
        });
        let account = AccountSnap {
            server_id: "server".into(),
            base_url: base,
            token: "fixture".into(),
            user_id: "user".into(),
            client_info: crate::jellyfin::AccountsStore::ephemeral().client_info(),
        };
        let pick = |id: &str| JellyfinRef {
            server_id: "server".into(),
            item_id: id.into(),
            ..Default::default()
        };
        assert!(lookup(account.clone(), pick("missing")).unwrap().is_none());
        assert!(lookup(account, pick("folder")).is_err());
    }
}

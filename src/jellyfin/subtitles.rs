//! Direct playback only. Rebuild under the signed-in server's base
//! (including reverse proxy paths), never a stream's DeliveryUrl.
use super::{AccountSnap, TrackChoice};
use mpv_session::ExternalSubtitle;
use starsync_core::{
    MediaSource, StreamType, jellyfin::links::encode_query_component, match_track,
};

pub fn external_tracks(
    account: &AccountSnap,
    item: &str,
    source: &MediaSource,
    choice: Option<&TrackChoice>,
) -> (Vec<ExternalSubtitle>, Option<i64>) {
    let preferred = choice
        .filter(|c| !c.subtitles_off)
        .and_then(|c| c.subtitle.as_ref())
        .and_then(|p| match_track(p, &source.media_streams))
        .filter(|s| s.is_external)
        .map(|s| s.index);
    let mut tracks = Vec::new();
    let Some(base) = starsync_core::normalize_server_url(&account.base_url) else {
        return (tracks, None);
    };
    if [item, &source.id]
        .iter()
        .any(|id| matches!(*id, "" | "." | ".."))
    {
        return (tracks, None);
    }
    for s in &source.media_streams {
        if !s.is_external || s.stream_type != StreamType::Subtitle || s.index < 0 {
            continue;
        }
        let ext = match s
            .codec
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "sup" | "pgs" | "hdmv_pgs_subtitle" | "pgssub" => "sup",
            "vobsub" | "dvdsub" | "dvd_subtitle" => "vobsub",
            "ass" | "ssa" => "ass",
            "webvtt" | "vtt" => "vtt",
            "subrip" | "srt" | "mov_text" | "text" => "srt",
            _ if s.is_text_subtitle_stream => "srt",
            _ => continue,
        };
        let segment = |id: &str| encode_query_component(id).replace('+', "%20");
        let url = format!(
            "{base}/Videos/{}/{}/Subtitles/{}/Stream.{ext}?api_key={}",
            segment(item),
            segment(&source.id),
            s.index,
            encode_query_component(&account.token)
        );
        let language = s.language.clone().unwrap_or_default();
        tracks.push(ExternalSubtitle {
            index: s.index,
            url,
            language: language.clone(),
            title: s
                .display_title
                .clone()
                .or_else(|| s.title.clone())
                .unwrap_or(language),
        });
    }
    (tracks, preferred)
}

//! The private half of a segmented relay. Only the piece list travels
//! over the source channel. Resolve playlists on the probe worker.
use starsync_core::relay_pieces::{DashFragment, UpstreamPieces, dash_pieces, parse_hls_playlist};
use starsync_core::yt_dlp::YtDlpFormat;
use std::{io::Read, sync::Arc};
use url::Url;

fn web(text: &str) -> Result<Url, String> {
    Url::parse(text)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| "invalid media URL".into())
}

fn get(
    agent: &ureq::Agent,
    base: &Url,
    url: &Url,
    headers: &[(String, String)],
    range: Option<(u64, u64)>,
) -> Result<(Url, ureq::Body, u64), String> {
    let mut url = url.clone();
    for _ in 0..=5 {
        let mut req = agent
            .get(url.as_str())
            .header("Accept-Encoding", "identity");
        for (name, value) in headers {
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "range" | "accept-encoding" | "content-length" | "host" | "connection"
            ) {
                continue;
            }
            if url.origin() != base.origin()
                && !matches!(lower.as_str(), "user-agent" | "accept" | "accept-language")
            {
                continue;
            }
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some((start, end)) = range {
            req = req.header("Range", format!("bytes={start}-{end}"));
        }
        let response = req.call().map_err(|_| "could not read media piece")?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let next = response
                .headers()
                .get("location")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| url.join(h).ok())
                .ok_or("invalid media redirect")?;
            url = web(next.as_str())?;
            continue;
        }
        if let Some((start, end)) = range {
            // Some CDNs ignore Range. Consume the prefix locally and
            // stop after the requested length in the pull worker.
            if status == 200 {
                return Ok((url, response.into_body(), start));
            }
            let expected = format!("bytes {start}-{end}/");
            if status != 206
                || !response
                    .headers()
                    .get("content-range")
                    .and_then(|h| h.to_str().ok())
                    .is_some_and(|s| s.starts_with(&expected))
            {
                return Err("upstream did not honor the piece range".into());
            }
        } else if !matches!(status, 200 | 206) {
            return Err(format!("upstream HTTP {status}"));
        }
        return Ok((url, response.into_body(), 0));
    }
    Err("too many media redirects".into())
}

// Playlists are read eagerly. Piece bodies may sit idle while the
// receiver withholds credit, so only time actual I/O for those.
fn agent(streaming: bool) -> ureq::Agent {
    let timeout = Some(std::time::Duration::from_secs(30));
    let builder = ureq::Agent::config_builder();
    let builder = if streaming {
        builder.timeout_resolve(timeout)
            .timeout_connect(timeout)
            .timeout_send_request(timeout)
            .timeout_recv_response(timeout)
            .timeout_per_read(timeout)
    } else {
        builder.timeout_global(timeout)
    };
    builder
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent()
}

pub fn probe(format: &YtDlpFormat) -> Result<Arc<UpstreamPieces>, String> {
    let pieces = if let Some(fragments) = &format.fragments {
        let fragments = fragments
            .iter()
            .map(|f| {
                Ok(DashFragment {
                    url: web(&f.url)?,
                    duration: f.duration,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        dash_pieces(&fragments)
    } else {
        let url = web(&format.url)?;
        let (base, mut body, _) = get(&agent(false), &url, &url, &format.headers, None)?;
        let text = body
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_to_string()
            .map_err(|_| "cannot read HLS playlist")?;
        parse_hls_playlist(&text, &base)
    }
    .map_err(|e| e.message)?;
    Ok(Arc::new(pieces))
}

pub struct PieceReader {
    pub pieces: Arc<UpstreamPieces>,
    agent: ureq::Agent,
    base: String,
    headers: Vec<(String, String)>,
}

impl PieceReader {
    pub fn new(pieces: Arc<UpstreamPieces>, base: String, headers: Vec<(String, String)>) -> Self {
        Self {
            pieces,
            agent: agent(true),
            base,
            headers,
        }
    }

    pub fn open(&self, index: usize) -> Result<(Box<dyn Read>, Option<u64>), String> {
        let piece = self.pieces.sources.get(index).ok_or("unknown piece")?;
        let range = match (piece.offset, piece.length) {
            (Some(start), Some(len)) => Some((
                start,
                len.checked_sub(1)
                    .and_then(|n| start.checked_add(n))
                    .ok_or("bad piece range")?,
            )),
            (None, None) => None,
            _ => return Err("incomplete piece range".into()),
        };
        let (_, body, skip) = get(
            &self.agent,
            &web(&self.base)?,
            &piece.url,
            &self.headers,
            range,
        )?;
        let mut reader = body.into_reader();
        if skip > 0
            && std::io::copy(&mut reader.by_ref().take(skip), &mut std::io::sink())
                .map_err(|_| "piece read failed")?
                != skip
        {
            return Err("incomplete piece range".into());
        }
        Ok((Box::new(reader), piece.length))
    }
}

#[test]
fn piece_timeout_excludes_time_waiting_for_relay_credit() {
    let piece = agent(true);
    assert!(piece.config().timeouts().global.is_none());
    assert!(piece.config().timeout_per_read().is_some());
    assert!(agent(false).config().timeouts().global.is_some());
}

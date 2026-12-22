//! The swapper only needs the newest outgoing artwork. Keep one encode
//! in flight and one replaceable input, independent of slow HTTP fetches.

use super::{ArtMessage, HashMap, shrink_thumb};
use std::sync::{Arc, Mutex, mpsc};

pub(super) enum Images {
    Shared(Vec<u8>),
    Pair(Option<Vec<u8>>, Option<Vec<u8>>),
}

pub(super) struct Encoded {
    pub message: ArtMessage,
    pub bytes: HashMap<String, Vec<u8>>,
}

fn encode(media_id: i64, images: Images) -> Option<Encoded> {
    let mut bytes = HashMap::new();
    let mut slot = |image: Vec<u8>| {
        let wire = crate::state::settings::base64_encode(&image);
        bytes.insert(
            starsync_server_core::sync_engine::avatar_hash_of(&image),
            image,
        );
        wire
    };
    let (poster, banner) = match images {
        Images::Shared(mut image) => {
            if image.len() > starsync_core::constants::MAX_POSTER_BYTES as usize {
                image = shrink_thumb(&image)?;
            }
            let wire = slot(image);
            (Some(wire.clone()), Some(wire))
        }
        Images::Pair(poster, banner) => (poster.map(&mut slot), banner.map(&mut slot)),
    };
    if bytes.is_empty() {
        return None;
    }
    Some(Encoded {
        message: ArtMessage {
            media_id,
            poster,
            banner,
            ..Default::default()
        },
        bytes,
    })
}

struct Request {
    media_id: i64,
    images: Images,
    reply: mpsc::Sender<Option<Encoded>>,
}

pub(crate) struct Encoder {
    next: Arc<Mutex<Option<Request>>>,
    signal: mpsc::SyncSender<()>,
    result: Option<mpsc::Receiver<Option<Encoded>>>,
}

impl Encoder {
    pub(super) fn start(wake: rune::Waker) -> Option<Self> {
        let next = Arc::new(Mutex::new(None::<Request>));
        let work = next.clone();
        let (signal, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("room-art-upload".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    let request = work.lock().unwrap_or_else(|e| e.into_inner()).take();
                    if let Some(Request {
                        media_id,
                        images,
                        reply,
                    }) = request
                    {
                        if reply.send(encode(media_id, images)).is_ok() {
                            wake();
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            next,
            signal,
            result: None,
        })
    }

    pub(super) fn submit(&mut self, media_id: i64, images: Images) {
        let (reply, rx) = mpsc::channel();
        self.result = Some(rx);
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(Request {
            media_id,
            images,
            reply,
        });
        // A full channel already guarantees a wake to take the latest job.
        let _ = self.signal.try_send(());
    }

    pub(super) fn poll(&mut self) -> Option<Encoded> {
        let result = match self.result.as_ref()?.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.result = None;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_only_publishes_the_latest_pair_and_reuses_shared_bytes() {
        let (wake, woke) = mpsc::channel();
        let mut encoder = Encoder::start(Arc::new(move || {
            let _ = wake.send(std::thread::current().id());
        }))
        .unwrap();
        for id in 0..100 {
            encoder.submit(id, Images::Shared(vec![id as u8]));
        }
        let current = loop {
            let worker = woke
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
            assert_ne!(worker, std::thread::current().id());
            if let Some(current) = encoder.poll() {
                break current;
            }
        };
        assert_eq!(current.message.media_id, 99);
        assert_eq!(current.message.poster, current.message.banner);
        assert_eq!(current.bytes.len(), 1);
        assert_eq!(current.bytes.values().next().unwrap(), &[99]);
        assert!(encoder.poll().is_none());
    }
}

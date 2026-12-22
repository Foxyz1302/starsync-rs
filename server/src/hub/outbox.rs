//! One producer-facing queue per viewer. Enqueue never waits on the network.
use super::{Arc, HubSocket, Mutex, Notify, Utf8Bytes};
use std::collections::VecDeque;

const MAX_COMMANDS: usize = 256;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketCommand {
    Text(Utf8Bytes, Option<i64>),
    Close { code: u16, reason: String },
    TryClose,
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<SocketCommand>,
    bytes: usize,
    closed: bool,
}

#[derive(Clone, Default)]
pub struct ChannelSocket {
    queue: Arc<Mutex<Queue>>,
    ready: Arc<Notify>,
}

impl ChannelSocket {
    pub fn mark_closed(&self) {
        self.queue.lock().closed = true;
        self.ready.notify_one();
    }

    fn enqueue(&self, command: SocketCommand) -> bool {
        let mut q = self.queue.lock();
        if q.closed {
            return false;
        }
        if let SocketCommand::Text(text, media) = &command {
            if media.is_some()
                && matches!(q.commands.back(),
                Some(SocketCommand::Text(_, previous)) if previous == media)
            {
                if let Some(SocketCommand::Text(old, _)) = q.commands.pop_back() {
                    q.bytes -= old.len();
                }
            }
            q.bytes += text.len();
            if q.bytes > MAX_BYTES || q.commands.len() >= MAX_COMMANDS {
                // A slow viewer must reconnect for a fresh state instead of
                // silently losing ordered control, chat or withdrawal frames.
                q.commands.clear();
                q.bytes = 0;
                q.closed = true;
                q.commands.push_back(SocketCommand::Close {
                    code: 1013,
                    reason: "slow reader".into(),
                });
                self.ready.notify_one();
                return false;
            }
        } else {
            q.closed = true;
        }
        q.commands.push_back(command);
        self.ready.notify_one();
        true
    }

    /// Drain ready text messages only. A close stays queued behind them.
    pub(crate) fn try_text(&self) -> Option<Utf8Bytes> {
        let mut q = self.queue.lock();
        if !matches!(q.commands.front(), Some(SocketCommand::Text(..))) {
            return None;
        }
        let Some(SocketCommand::Text(text, _)) = q.commands.pop_front() else { unreachable!() };
        q.bytes -= text.len();
        Some(text)
    }

    /// One consumer. notify_one retains a permit across the check/await gap.
    pub async fn recv(&self) -> SocketCommand {
        loop {
            {
                let mut q = self.queue.lock();
                if let Some(cmd) = q.commands.pop_front() {
                    if let SocketCommand::Text(text, _) = &cmd {
                        q.bytes -= text.len();
                    }
                    return cmd;
                }
                if q.closed {
                    return SocketCommand::TryClose;
                }
            }
            self.ready.notified().await;
        }
    }
}

impl HubSocket for ChannelSocket {
    fn try_send_text(&self, text: &str) {
        self.send_text(text);
    }
    fn send_text(&self, text: &str) -> bool {
        self.enqueue(SocketCommand::Text(text.into(), None))
    }
    fn broadcast(&self, text: &Utf8Bytes, media: Option<i64>) {
        self.enqueue(SocketCommand::Text(text.clone(), media));
    }
    fn close(&self, code: u16, reason: &str) {
        self.enqueue(SocketCommand::Close {
            code,
            reason: reason.into(),
        });
    }
    fn try_close(&self) {
        self.enqueue(SocketCommand::TryClose);
    }
    fn is_closed(&self) -> bool {
        self.queue.lock().closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn try_text_accounts_bytes_and_stops_at_close() {
        let socket = ChannelSocket::default();
        socket.send_text("one");
        socket.send_text("two");
        socket.close(1000, "done");
        assert_eq!(socket.try_text().unwrap().as_str(), "one");
        assert_eq!(socket.queue.lock().bytes, 3);
        assert_eq!(socket.try_text().unwrap().as_str(), "two");
        assert!(socket.try_text().is_none());
        assert!(matches!(socket.recv().await, SocketCommand::Close { code: 1000, .. }));
    }

    #[tokio::test]
    async fn coalesces_only_adjacent_snapshots_for_one_item() {
        let socket = ChannelSocket::default();
        for (s, id) in [
            ("old", Some(1)),
            ("new", Some(1)),
            ("withdraw", None),
            ("again", Some(1)),
            ("next", Some(2)),
        ] {
            socket.broadcast(&s.into(), id);
        }
        for expected in ["new", "withdraw", "again", "next"] {
            let SocketCommand::Text(text, _) = socket.recv().await else {
                panic!()
            };
            assert_eq!(text.as_str(), expected);
        }
        assert_eq!(socket.queue.lock().bytes, 0);
    }

    #[tokio::test]
    async fn limits_frames_and_bytes_independently() {
        for (size, count) in [(1, MAX_COMMANDS), (MAX_BYTES / 2, 2)] {
            let socket = ChannelSocket::default();
            let text = "x".repeat(size);
            for _ in 0..count {
                assert!(socket.send_text(&text));
            }
            assert!(!socket.send_text("overflow"));
            assert!(socket.is_closed());
            assert!(matches!(
                socket.recv().await,
                SocketCommand::Close { code: 1013, .. }
            ));
        }
    }
}

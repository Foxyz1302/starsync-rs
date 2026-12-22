//! One paused engine under construction, one replaceable request.
//! A stale session is always destroyed by the worker, including when
//! the room closes after completion but before the UI drains the result.

use super::{Waker, lock};
use std::sync::{Arc, Condvar, Mutex};

type Job<T> = Box<dyn FnOnce() -> Result<T, String> + Send>;

struct Slot<T> {
    running: bool,
    next: Option<(Job<T>, Waker)>,
    result: Option<Result<T, String>>,
    cancelled: bool,
}

type Shared<T> = Arc<(Mutex<Slot<T>>, Condvar)>;

pub struct Opening<T> {
    shared: Option<Shared<T>>,
    worker: Option<std::thread::JoinHandle<()>>,
    pending: bool,
}

impl<T> Default for Opening<T> {
    fn default() -> Self {
        Self {
            shared: None,
            worker: None,
            pending: false,
        }
    }
}

impl<T> Opening<T> {
    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    pub(crate) fn cancel(&mut self) {
        if self.pending {
            self.pending = false;
            let shared = self.shared.as_ref().unwrap();
            let mut slot = lock(&shared.0);
            slot.next = None;
            slot.cancelled = true;
            shared.1.notify_one();
        }
    }

    pub(crate) fn poll(&mut self) -> Option<Result<T, String>> {
        if !self.pending {
            return None;
        }
        let shared = self.shared.as_ref().unwrap();
        let mut slot = lock(&shared.0);
        // A replacement may have arrived before the worker disposed
        // of the previous result. Only that worker can clear next.
        if slot.next.is_some() {
            return None;
        }
        let result = slot.result.take()?;
        self.pending = false;
        shared.1.notify_one();
        Some(result)
    }
}

impl<T: Send + 'static> Opening<T> {
    pub(crate) fn start(
        &mut self,
        wake: Waker,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<(), String> {
        let shared = self.shared.get_or_insert_with(|| {
            Arc::new((
                Mutex::new(Slot {
                    running: false,
                    next: None,
                    result: None,
                    cancelled: false,
                }),
                Condvar::new(),
            ))
        });
        let mut slot = lock(&shared.0);
        if !slot.running {
            let worker = shared.clone();
            let handle = std::thread::Builder::new()
                .name("player-open".into())
                .spawn(move || run(worker))
                .map_err(|error| format!("Could not start player worker: {error}"))?;
            self.worker = Some(handle);
            slot.running = true;
        }
        slot.next = Some((Box::new(job), wake));
        slot.cancelled = false;
        self.pending = true;
        shared.1.notify_one();
        Ok(())
    }
}

impl<T> Drop for Opening<T> {
    fn drop(&mut self) {
        // The owner survives ordinary swaps and room changes. Only
        // application shutdown drains a still-running initialization.
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run<T>(shared: Shared<T>) {
    let mut slot = lock(&shared.0);
    loop {
        let Some((job, wake)) = slot.next.take() else {
            slot.running = false;
            return;
        };
        drop(slot);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
            .unwrap_or_else(|_| Err("Player initialization failed".into()));
        slot = lock(&shared.0);
        if slot.next.is_none() && !slot.cancelled {
            slot.result = Some(result);
            drop(slot);
            wake();
            slot = lock(&shared.0);
            while slot.result.is_some() && slot.next.is_none() && !slot.cancelled {
                slot = shared.1.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
            let stale = slot.result.take();
            drop(slot);
            drop(stale);
        } else {
            drop(slot);
            drop(result);
        }
        slot = lock(&shared.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    const LIMIT: Duration = Duration::from_secs(5);

    #[test]
    fn cold_open_coalesces_replacements_and_discards_superseded_error() {
        let (tx, rx) = mpsc::channel();
        let wake: Waker = Arc::new(move || tx.send(()).unwrap());
        let (started, busy) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut opening = Opening::default();
        opening
            .start(wake.clone(), move || {
                started.send(thread::current().id()).unwrap();
                blocked.recv_timeout(LIMIT).unwrap();
                Err("stale".into())
            })
            .unwrap();
        let worker = busy.recv_timeout(LIMIT).unwrap();
        assert_ne!(worker, thread::current().id());
        assert!(opening.poll().is_none());
        opening.cancel();
        let (ran, unexpected) = mpsc::channel();
        opening
            .start(wake.clone(), move || {
                ran.send(()).unwrap();
                Ok(thread::current().id())
            })
            .unwrap();
        opening.start(wake, || Ok(thread::current().id())).unwrap();
        release.send(()).unwrap();
        rx.recv_timeout(LIMIT).unwrap();
        assert_eq!(opening.poll(), Some(Ok(worker)));
        assert!(opening.poll().is_none());
        assert!(unexpected.try_recv().is_err());
    }

    #[test]
    fn cold_open_shutdown_waits_for_worker_disposal_even_after_cancellation() {
        let mut opening = Opening::default();
        let (started, busy) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        opening
            .start(
                Arc::new(|| panic!("cancelled open woke the UI")),
                move || {
                    started.send(()).unwrap();
                    blocked.recv_timeout(LIMIT).unwrap();
                    done.send(()).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        busy.recv_timeout(LIMIT).unwrap();
        opening.cancel();
        assert!(!opening.pending());
        release.send(()).unwrap();
        drop(opening);
        assert_eq!(finished.try_recv(), Ok(()));
    }

    #[test]
    fn cold_open_never_drops_a_completed_stale_player_on_the_ui_thread() {
        struct Player(mpsc::Sender<thread::ThreadId>);
        impl Drop for Player {
            fn drop(&mut self) {
                self.0.send(thread::current().id()).unwrap();
            }
        }
        for leave in [false, true] {
            let (tx, rx) = mpsc::channel();
            let wake: Waker = Arc::new(move || tx.send(()).unwrap());
            let (retire, retired) = mpsc::channel();
            let mut opening = Opening::default();
            opening
                .start(wake.clone(), move || Ok(Player(retire)))
                .unwrap();
            rx.recv_timeout(LIMIT).unwrap();
            if leave {
                drop(opening);
            } else {
                opening.cancel();
                opening.start(wake, || Err("current".into())).unwrap();
                rx.recv_timeout(LIMIT).unwrap();
                assert!(matches!(opening.poll(), Some(Err(message)) if message == "current"));
            }
            assert_ne!(retired.recv_timeout(LIMIT).unwrap(), thread::current().id());
        }
    }
}

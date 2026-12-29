//! Two ordered stages with one shared limit. A request owns its slot from
//! admission through the end of the save, including time between stages.

use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

const SLOTS: usize = 2;

pub(super) struct Burst<T> {
    input: Option<mpsc::Sender<(T, OwnedSemaphorePermit)>>,
    slots: Arc<Semaphore>,
}

impl<T: Send + 'static> Burst<T> {
    pub fn new<U, Capture, Save>(
        mut capture: impl FnMut(T) -> Capture + Send + 'static,
        mut save: impl FnMut(U) -> Save + Send + 'static,
    ) -> Self
    where
        U: Send + 'static,
        Capture: Future<Output = Option<U>> + Send,
        Save: Future<Output = ()> + Send,
    {
        let (input, mut requests) = mpsc::channel(SLOTS);
        let (frames, mut ready) = mpsc::channel(SLOTS);

        tokio::spawn(async move {
            while let Some((request, slot)) = requests.recv().await {
                if let Some(frame) = capture(request).await
                    && frames.send((frame, slot)).await.is_err()
                {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some((frame, _slot)) = ready.recv().await {
                save(frame).await;
            }
        });

        Self {
            input: Some(input),
            slots: Arc::new(Semaphore::new(SLOTS)),
        }
    }

    // Never enqueue a hotkey to be captured later when both slots are full.
    pub fn try_submit(&self, request: impl FnOnce() -> T) -> bool {
        let Some(input) = &self.input else {
            return false;
        };
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return false;
        };
        input.try_send((request(), slot)).is_ok()
    }

    // Let the capture worker finish its requests and drop its backend sender
    // independently of the time needed to finish encoding.
    pub fn close(&mut self) {
        self.input = None;
    }

    // Called after the controller stops accepting new actions.
    pub async fn idle(&self) {
        let _ = self.slots.acquire_many(SLOTS as u32).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn captures_second_while_first_save_is_blocked_and_rejects_third() {
        let (events, mut observed) = mpsc::unbounded_channel();
        let (release, gate) = oneshot::channel();
        let mut first = Some(gate);
        let acquired = events.clone();
        let queue = Burst::new(
            move |n| {
                acquired.send(("capture", n)).unwrap();
                std::future::ready(Some(n))
            },
            move |n| {
                let events = events.clone();
                let wait = first.take();
                async move {
                    events.send(("save", n)).unwrap();
                    if let Some(gate) = wait {
                        gate.await.unwrap();
                    }
                    events.send(("done", n)).unwrap();
                }
            },
        );
        timeout(Duration::from_secs(5), async {
            assert!(queue.try_submit(|| 1));
            assert_eq!(observed.recv().await, Some(("capture", 1)));
            assert_eq!(observed.recv().await, Some(("save", 1)));
            assert!(queue.try_submit(|| 2));
            assert_eq!(observed.recv().await, Some(("capture", 2)));
            assert!(!queue.try_submit(|| panic!("allocated a third frame")));
            assert!(observed.try_recv().is_err());
            release.send(()).unwrap();
            queue.idle().await;
            assert_eq!(observed.recv().await, Some(("done", 1)));
            assert_eq!(observed.recv().await, Some(("save", 2)));
            assert_eq!(observed.recv().await, Some(("done", 2)));
            assert_eq!(queue.slots.available_permits(), SLOTS);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn shutdown_services_backend_requests_and_releases_backend_before_saves_finish() {
        let (backend, mut requests) = mpsc::channel(1);
        let (saved, mut results) = mpsc::unbounded_channel();
        let (release, gate) = oneshot::channel();
        let mut gate = Some(gate);
        let mut queue = Burst::new(
            move |n| {
                let backend = backend.clone();
                async move {
                    let (reply, completed) = oneshot::channel();
                    backend.send((n, reply)).await.unwrap();
                    completed.await.ok()
                }
            },
            move |n| {
                let gate = gate.take();
                let saved = saved.clone();
                async move {
                    if let Some(gate) = gate {
                        gate.await.unwrap();
                    }
                    saved.send(n).unwrap();
                }
            },
        );
        assert!(queue.try_submit(|| 1));
        assert!(queue.try_submit(|| 2));
        queue.close();
        assert!(!queue.try_submit(|| panic!("accepted a shot during shutdown")));
        timeout(Duration::from_secs(5), async {
            while let Some((n, reply)) = requests.recv().await {
                reply.send(n).unwrap();
            }
            assert!(results.try_recv().is_err());
            release.send(()).unwrap();
            queue.idle().await;
        })
        .await
        .unwrap();
        assert_eq!(results.try_recv(), Ok(1));
        assert_eq!(results.try_recv(), Ok(2));
    }

    #[tokio::test]
    async fn failed_capture_releases_capacity_and_queued_requests_keep_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queue = Burst::new(
            |n| async move { (n != 0).then_some(n) },
            move |n| {
                tx.send(n).unwrap();
                std::future::ready(())
            },
        );
        timeout(Duration::from_secs(5), async {
            for pair in [[0, 1], [2, 3]] {
                for n in pair {
                    assert!(queue.try_submit(|| n));
                }
                queue.idle().await;
            }
        })
        .await
        .unwrap();
        for n in 1..=3 {
            assert_eq!(rx.try_recv().unwrap(), n);
        }
        assert!(rx.try_recv().is_err());
    }
}

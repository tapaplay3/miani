use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// A sticky "stop" signal that can be triggered from any thread (e.g. the
/// Ctrl+C handler) and awaited from async code without polling.
#[derive(Default)]
pub struct Interrupt {
    flag: AtomicBool,
    notify: Notify,
}

impl Interrupt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn trigger(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Completes as soon as `trigger()` is called, or immediately if it was
    /// already triggered. A trigger that lands right after this future is
    /// created is never missed.
    pub async fn wait(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Register as a waiter before checking the flag, so a trigger in
        // between the check and the await cannot be lost.
        notified.as_mut().enable();
        if self.is_set() {
            return;
        }
        notified.await;
    }
}

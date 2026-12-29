// SPDX-License-Identifier: AGPL-3.0-only
//! A download that transfers now and takes its name later (RC2 issue 12).
//!
//! The Add dialog's pre-download runs as any download does, at full engine
//! speed, into its staging folder. Its finished bytes are verified as usual,
//! and then it waits here, before the file is published under any name: the
//! user has not said yet where it goes, or whether they want it at all.
//!
//! * [`PublishGate::open_to`] (Download Now): the file is published at the
//!   destination given then, which may differ from the one it started with.
//! * Cancel, Download Later, the setting turned off: the app stops the
//!   session as it stops any (its cancel flag); the gate's wait sees that
//!   within 100 ms and the session ends in [`crate::Error::Cancelled`],
//!   without publishing. Dropping every [`PublishGate`] handle does the same.
//!
//! Nothing about the transfer differs from a normal download: the gate only
//! decides when, and where, the verified file takes its name.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Hold,
    Publish(PathBuf),
}

/// Shared by the app (which opens it) and the session (which waits on it).
#[derive(Debug, Clone)]
pub struct PublishGate {
    tx: std::sync::Arc<watch::Sender<Decision>>,
}

impl Default for PublishGate {
    fn default() -> Self {
        Self::new()
    }
}

impl PublishGate {
    /// A gate that holds until opened.
    pub fn new() -> Self {
        let (tx, _) = watch::channel(Decision::Hold);
        Self { tx: std::sync::Arc::new(tx) }
    }

    /// Let the file be published, at `destination`. Idempotent; a second
    /// call before the session reads it replaces the destination.
    pub fn open_to(&self, destination: PathBuf) {
        self.tx.send_replace(Decision::Publish(destination));
    }

    /// Whether it has been opened.
    pub fn is_open(&self) -> bool {
        matches!(*self.tx.borrow(), Decision::Publish(_))
    }

    /// Wait until the gate opens: the destination to publish at, or `None`
    /// when `cancel` was raised first.
    pub async fn wait(&self, cancel: &AtomicBool) -> Option<PathBuf> {
        let mut rx = self.tx.subscribe();
        loop {
            if let Decision::Publish(p) = &*rx.borrow_and_update() {
                return Some(p.clone());
            }
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }
}

/// Where the session's verified file is published: the request's own
/// destination, or, for a gated request, the one its gate opens to. `None`
/// when the user stopped it while it waited.
pub(crate) async fn destination(req: &super::DownloadRequest, cancel: &AtomicBool) -> Option<PathBuf> {
    match &req.publish_gate {
        None => Some(req.destination.clone()),
        Some(gate) => {
            if !gate.is_open() {
                tracing::info!("transfer complete; held for the Add dialog's decision before taking a name");
            }
            gate.wait(cancel).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_until_opened_and_takes_the_destination_given_then() {
        let gate = PublishGate::new();
        let cancel = AtomicBool::new(false);
        let g = gate.clone();
        let opener = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            g.open_to(PathBuf::from("later.bin"));
        });
        assert_eq!(gate.wait(&cancel).await, Some(PathBuf::from("later.bin")));
        opener.await.unwrap();
    }

    #[tokio::test]
    async fn a_cancel_ends_the_wait_without_a_destination() {
        let gate = PublishGate::new();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.store(true, Ordering::Relaxed);
        });
        let t = std::time::Instant::now();
        assert_eq!(gate.wait(&cancel).await, None);
        assert!(t.elapsed() < Duration::from_millis(400));
    }

    #[tokio::test]
    async fn opened_before_the_wait_publishes_at_once() {
        let gate = PublishGate::new();
        gate.open_to(PathBuf::from("now.bin"));
        assert_eq!(gate.wait(&AtomicBool::new(true)).await, Some(PathBuf::from("now.bin")));
    }
}

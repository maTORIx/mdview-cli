// File change watcher that drives hot-reload.
//
// notify runs on an OS-specific blocking thread, so we own a `RecommendedWatcher`
// behind a mutex and bridge its events into a tokio mpsc. The CLI watches every
// path the whitelist hands out — same set the viewer is allowed to fetch — and
// debounces back-to-back events (editors typically write via rename+swap) so a
// single save doesn't trigger a flurry of reloads.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, Mutex};
use tokio::time::Instant;
use tracing::{debug, warn};

const DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Clone)]
pub struct FileWatcher {
    inner: Arc<Mutex<RecommendedWatcher>>,
    events_rx: Arc<Mutex<mpsc::UnboundedReceiver<PathBuf>>>,
}

impl FileWatcher {
    pub fn new() -> Result<Self> {
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<Event>();
        let (debounced_tx, debounced_rx) = mpsc::unbounded_channel::<PathBuf>();

        let watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| match res {
                Ok(ev) => {
                    let _ = raw_tx.send(ev);
                }
                Err(e) => warn!("notify error: {e}"),
            },
            notify::Config::default(),
        )
        .context("create file watcher")?;

        // Debounce loop: collapse a burst of events for the same path into one
        // emission. Editors often write via rename+swap or truncate+write, both
        // of which surface as 2–3 events within a few ms.
        tokio::spawn(async move {
            let mut pending: HashMap<PathBuf, Instant> = HashMap::new();
            loop {
                let next_deadline = pending.values().min().copied();
                let sleep_for = match next_deadline {
                    Some(d) => d
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                    None => Duration::from_secs(3600),
                };
                tokio::select! {
                    ev = raw_rx.recv() => {
                        let Some(ev) = ev else { break };
                        if !is_reload_worthy(&ev.kind) { continue; }
                        let fire_at = Instant::now() + DEBOUNCE;
                        for path in ev.paths {
                            pending.insert(path, fire_at);
                        }
                    }
                    _ = tokio::time::sleep(sleep_for) => {
                        let now = Instant::now();
                        let ready: Vec<PathBuf> = pending
                            .iter()
                            .filter_map(|(p, t)| (*t <= now).then(|| p.clone()))
                            .collect();
                        for p in ready {
                            pending.remove(&p);
                            if debounced_tx.send(p).is_err() { return; }
                        }
                    }
                }
            }
        });

        Ok(Self {
            inner: Arc::new(Mutex::new(watcher)),
            events_rx: Arc::new(Mutex::new(debounced_rx)),
        })
    }

    /// Begin watching a file. Idempotent failures (already watched) are ignored.
    pub async fn watch(&self, path: &std::path::Path) {
        let mut w = self.inner.lock().await;
        if let Err(e) = w.watch(path, RecursiveMode::NonRecursive) {
            debug!("watch {} failed: {e}", path.display());
        }
    }

    /// Receive the next debounced change. Returns None when the watcher is
    /// shutting down.
    pub async fn recv(&self) -> Option<PathBuf> {
        self.events_rx.lock().await.recv().await
    }
}

fn is_reload_worthy(kind: &EventKind) -> bool {
    // Treat data/metadata mutations and atomic-replace renames as reload triggers.
    // Pure access events (reads) and untyped "Any" are ignored.
    matches!(
        kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
    )
}

//! Pending uploads: an object written to the edge is acknowledged once it is on the edge's disk and
//! reaches the store in the background. A marker file per pending object survives restarts; the
//! uploader works newest first, retries with growing back-off and asks the store first, so an
//! object it already holds never crosses the line again.
//!
//! The queue lives in memory: the directory is read once at start and again every few minutes (seeding
//! runs as its own process and writes markers beside a running edge), never once per upload. A marker's
//! name is `<enqueue time in ns, 24 digits>-<first 16 hex digits of the key hash>`, so the order and the
//! "still pending" set both come from the names alone; a marker's body (key and class) is read only when
//! it is uploaded. `parallel` workers each take the newest waiting marker as soon as they are free.

use crate::backend::Backend;
use crate::class::Class;
use crate::config::Uploads;
use crate::metrics::Metrics;
use crate::store::{Store, key_hash};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    key: String,
    class: Class,
}

/// A marker by its name: (enqueue time in ns, first 64 bits of the key hash).
type Id = (u128, u64);

/// How often the directory is read again while work is queued, and while the queue is empty.
const RESCAN_BUSY: Duration = Duration::from_secs(300);
const RESCAN_IDLE: Duration = Duration::from_secs(15);

#[derive(Default)]
struct State {
    /// Waiting markers; the last one is the newest.
    queue: BTreeSet<Id>,
    /// Taken by a worker.
    inflight: HashSet<Id>,
    /// Failed, waiting for their next attempt: (not before, marker, attempts so far).
    retry: Vec<(Instant, Id, u32)>,
    /// Key-hash prefixes of objects not yet in the store (the play evicts them last).
    pending: HashSet<u64>,
}

pub struct Spool {
    dir: PathBuf,
    state: Mutex<State>,
    wake: Notify,
}

fn parse_name(name: &str) -> Option<Id> {
    let (t, h) = name.split_once('-')?;
    if t.len() != 24 || h.len() != 16 {
        return None;
    }
    Some((t.parse().ok()?, u64::from_str_radix(h, 16).ok()?))
}

fn name_of(id: Id) -> String {
    format!("{:024}-{:016x}", id.0, id.1)
}

/// The key-hash prefix of a store path (its file name is the full key hash).
fn path_prefix(path: &Path) -> Option<u64> {
    let n = path.file_name()?.to_str()?;
    u64::from_str_radix(n.get(..16)?, 16).ok()
}

impl Spool {
    pub fn open(spool_dir: &Path, _store: &Store) -> Result<Spool> {
        let dir = spool_dir.join("pending");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let s = Spool {
            dir,
            state: Mutex::new(State::default()),
            wake: Notify::new(),
        };
        s.rescan();
        Ok(s)
    }

    /// Adds every marker in the directory that the queue does not know yet. Returns how many.
    fn rescan(&self) -> usize {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let ids: Vec<Id> = rd
            .flatten()
            .filter_map(|e| parse_name(e.file_name().to_str()?))
            .collect();
        let mut st = self.state.lock().expect("spool lock");
        let mut added = 0;
        for id in ids {
            let known = st.queue.contains(&id)
                || st.inflight.contains(&id)
                || st.retry.iter().any(|(_, r, _)| *r == id);
            if !known {
                st.queue.insert(id);
                st.pending.insert(id.1);
                added += 1;
            }
        }
        drop(st);
        if added > 0 {
            self.wake.notify_waiters();
        }
        added
    }

    pub fn enqueue(&self, _store: &Store, key: &str, class: Class) -> Result<()> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let h = u64::from_str_radix(&key_hash(key)[..16], 16).context("key hash")?;
        let id = (nanos, h);
        let name = name_of(id);
        let tmp = self.dir.join(format!(".{name}"));
        std::fs::write(
            &tmp,
            serde_json::to_vec(&Marker {
                key: key.into(),
                class,
            })?,
        )?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        let mut st = self.state.lock().expect("spool lock");
        st.queue.insert(id);
        st.pending.insert(h);
        drop(st);
        self.wake.notify_one();
        Ok(())
    }

    pub fn is_pending(&self, path: &Path) -> bool {
        path_prefix(path)
            .is_some_and(|p| self.state.lock().expect("spool lock").pending.contains(&p))
    }

    pub fn pending_count(&self) -> usize {
        let st = self.state.lock().expect("spool lock");
        st.queue.len() + st.inflight.len() + st.retry.len()
    }

    /// The next marker to upload: a failed one whose back-off is over, else the newest waiting one.
    fn take(&self) -> Option<(Id, u32)> {
        let mut st = self.state.lock().expect("spool lock");
        let now = Instant::now();
        let due = st
            .retry
            .iter()
            .enumerate()
            .filter(|(_, (t, _, _))| *t <= now)
            .min_by_key(|(_, (t, _, _))| *t)
            .map(|(i, _)| i);
        let (id, attempts) = match due {
            Some(i) => {
                let (_, id, a) = st.retry.swap_remove(i);
                (id, a)
            }
            None => (st.queue.pop_last()?, 0),
        };
        st.inflight.insert(id);
        Some((id, attempts))
    }

    fn done(&self, id: Id) {
        let _ = std::fs::remove_file(self.dir.join(name_of(id)));
        let mut st = self.state.lock().expect("spool lock");
        st.inflight.remove(&id);
        st.pending.remove(&id.1);
    }

    fn failed(&self, id: Id, attempts: u32) {
        let wait = Duration::from_secs((5u64 << attempts.min(6)).min(300));
        let mut st = self.state.lock().expect("spool lock");
        st.inflight.remove(&id);
        st.retry.push((Instant::now() + wait, id, attempts));
    }

    /// The uploader: `parallel` workers and the directory rescan. Runs until the process ends.
    pub async fn run(
        self: Arc<Self>,
        store: Store,
        backend: Backend,
        cfg: Uploads,
        metrics: Arc<Metrics>,
    ) {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..cfg.parallel.max(1) {
            let (this, store, backend, metrics) = (
                self.clone(),
                store.clone(),
                backend.clone(),
                metrics.clone(),
            );
            let head = cfg.head_before_put;
            tasks.spawn(async move { this.worker(store, backend, head, metrics).await });
        }
        let this = self.clone();
        tasks.spawn(async move {
            loop {
                let idle = this.state.lock().expect("spool lock").queue.is_empty();
                tokio::time::sleep(if idle { RESCAN_IDLE } else { RESCAN_BUSY }).await;
                let t = this.clone();
                if let Ok(n) = tokio::task::spawn_blocking(move || t.rescan()).await
                    && n > 0
                {
                    tracing::info!(markers = n, "pending uploads found by rescan");
                }
            }
        });
        while tasks.join_next().await.is_some() {}
    }

    async fn worker(
        self: Arc<Self>,
        store: Store,
        backend: Backend,
        head_first: bool,
        metrics: Arc<Metrics>,
    ) {
        loop {
            let Some((id, attempts)) = self.take() else {
                metrics.set("ccch_uploads_pending", self.pending_count() as f64);
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                continue;
            };
            match self.upload_one(id, &store, &backend, head_first).await {
                Ok(bytes) => {
                    metrics.add("ccch_upload_bytes_total", bytes as f64);
                    metrics.add("ccch_uploads_total", 1.0);
                }
                Err(e) => {
                    let attempts = attempts + 1;
                    tracing::warn!(marker = %name_of(id), attempts, "upload failed: {e:#}");
                    metrics.add("ccch_upload_errors_total", 1.0);
                    self.failed(id, attempts);
                }
            }
            metrics.set("ccch_uploads_pending", self.pending_count() as f64);
        }
    }

    /// Returns the bytes sent (0 when the store already held the object, or it or its marker is gone).
    async fn upload_one(
        &self,
        id: Id,
        store: &Store,
        backend: &Backend,
        head_first: bool,
    ) -> Result<u64> {
        let m = match read_marker(&self.dir.join(name_of(id))) {
            Ok(m) => m,
            Err(e) => {
                // Gone (another edge process finished it) or unreadable: nothing to upload.
                if !e
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    tracing::warn!(marker = %name_of(id), "dropping an unreadable marker: {e:#}");
                }
                self.done(id);
                return Ok(0);
            }
        };
        let Some(obj) = store.get(m.class, &m.key)? else {
            // Evicted (or never committed) before it was uploaded: caches are losable.
            self.done(id);
            return Ok(0);
        };
        if head_first && backend.head(&m.key).await? == Some(obj.meta.size) {
            self.done(id);
            return Ok(0);
        }
        backend
            .put_file(
                &m.key,
                &obj.path,
                obj.meta.size,
                obj.meta.content_type.as_deref(),
            )
            .await?;
        self.done(id);
        Ok(obj.meta.size)
    }
}

fn read_marker(p: &Path) -> Result<Marker> {
    Ok(serde_json::from_slice(&std::fs::read(p)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_first_pending_and_persistent() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open_root(&d.path().join("store")).unwrap();
        let s = Spool::open(&d.path().join("spool"), &store).unwrap();
        s.enqueue(&store, "a", Class::BuildCi).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        s.enqueue(&store, "b", Class::BuildCi).unwrap();
        assert!(s.is_pending(&store.path(Class::BuildCi, "a")));
        assert!(!s.is_pending(&store.path(Class::BuildCi, "c")));
        let again = Spool::open(&d.path().join("spool"), &store).unwrap();
        assert_eq!(again.pending_count(), 2);
        let (first, _) = s.take().unwrap();
        let m = read_marker(&s.dir.join(name_of(first))).unwrap();
        assert_eq!(m.key, "b");
        s.done(first);
        assert!(!s.is_pending(&store.path(Class::BuildCi, "b")));
        assert_eq!(s.pending_count(), 1);
    }

    #[test]
    fn rescan_finds_markers_of_another_process_once() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open_root(&d.path().join("store")).unwrap();
        let edge = Spool::open(&d.path().join("spool"), &store).unwrap();
        let seed = Spool::open(&d.path().join("spool"), &store).unwrap();
        seed.enqueue(&store, "x", Class::BuildTrusted).unwrap();
        assert_eq!(edge.rescan(), 1);
        let (id, _) = edge.take().unwrap();
        assert_eq!(edge.rescan(), 0, "an in-flight marker is not queued twice");
        edge.failed(id, 1);
        assert_eq!(
            edge.rescan(),
            0,
            "a marker waiting for its retry is not queued twice"
        );
        assert!(edge.take().is_none(), "back-off not over yet");
    }

    #[test]
    fn names_round_trip() {
        let id = (1_795_667_985_453_824_700u128, 0x7488_b439_83de_750c);
        assert_eq!(parse_name(&name_of(id)), Some(id));
        assert_eq!(
            parse_name("000001795667985453824700-7488b43983de750c"),
            Some((1_795_667_985_453_824_700, 0x7488_b439_83de_750c))
        );
        assert_eq!(
            parse_name(".000001795667985453824700-7488b43983de750c"),
            None
        );
    }
}

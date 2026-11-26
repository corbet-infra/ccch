//! Pending uploads: an object written to the edge is acknowledged once it is on the edge's disk and
//! reaches the store in the background. A marker file per pending object survives restarts; the
//! uploader works newest first, retries with growing back-off and asks the store first, so an
//! object it already holds never crosses the line again.

use crate::backend::Backend;
use crate::class::Class;
use crate::config::Uploads;
use crate::metrics::Metrics;
use crate::store::{Store, key_hash};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    key: String,
    class: Class,
}

pub struct Spool {
    dir: PathBuf,
    /// Store paths of objects not yet in the store (the play evicts them last).
    pending: Mutex<HashSet<PathBuf>>,
    wake: Notify,
}

impl Spool {
    pub fn open(spool_dir: &Path, store: &Store) -> Result<Spool> {
        let dir = spool_dir.join("pending");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut pending = HashSet::new();
        for e in std::fs::read_dir(&dir)?.flatten() {
            if let Ok(m) = read_marker(&e.path()) {
                pending.insert(store.path(m.class, &m.key));
            }
        }
        Ok(Spool {
            dir,
            pending: Mutex::new(pending),
            wake: Notify::new(),
        })
    }

    pub fn enqueue(&self, store: &Store, key: &str, class: Class) -> Result<()> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = format!("{nanos:024}-{}", &key_hash(key)[..16]);
        let tmp = self.dir.join(format!(".{name}"));
        std::fs::write(
            &tmp,
            serde_json::to_vec(&Marker {
                key: key.into(),
                class,
            })?,
        )?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        self.pending
            .lock()
            .expect("spool lock")
            .insert(store.path(class, key));
        self.wake.notify_one();
        Ok(())
    }

    pub fn is_pending(&self, path: &Path) -> bool {
        self.pending.lock().expect("spool lock").contains(path)
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().expect("spool lock").len()
    }

    fn markers_newest_first(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        !p.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v.reverse();
        v
    }

    fn done(&self, marker: &Path, store_path: &Path) {
        let _ = std::fs::remove_file(marker);
        self.pending.lock().expect("spool lock").remove(store_path);
    }

    /// The uploader. Runs until the process ends.
    pub async fn run(
        self: Arc<Self>,
        store: Store,
        backend: Backend,
        cfg: Uploads,
        metrics: Arc<Metrics>,
    ) {
        let mut retry_at: HashMap<PathBuf, (std::time::Instant, u32)> = HashMap::new();
        let parallel = cfg.parallel.max(1);
        loop {
            let now = std::time::Instant::now();
            let batch: Vec<PathBuf> = self
                .markers_newest_first()
                .into_iter()
                .filter(|m| retry_at.get(m).is_none_or(|(t, _)| *t <= now))
                .take(parallel)
                .collect();
            if batch.is_empty() {
                metrics.set("ccch_uploads_pending", self.pending_count() as f64);
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                continue;
            }
            let mut tasks = Vec::new();
            for m in batch {
                let (this, store, backend, head) = (
                    self.clone(),
                    store.clone(),
                    backend.clone(),
                    cfg.head_before_put,
                );
                tasks.push(tokio::spawn(async move {
                    let r = this.upload_one(&m, &store, &backend, head).await;
                    (m, r)
                }));
            }
            for t in tasks {
                let Ok((m, r)) = t.await else { continue };
                match r {
                    Ok(bytes) => {
                        retry_at.remove(&m);
                        metrics.add("ccch_upload_bytes_total", bytes as f64);
                        metrics.add("ccch_uploads_total", 1.0);
                    }
                    Err(e) => {
                        let attempts = retry_at.get(&m).map(|(_, a)| a + 1).unwrap_or(1);
                        let wait = Duration::from_secs((5u64 << attempts.min(6)).min(300));
                        tracing::warn!(marker = %m.display(), attempts, "upload failed: {e:#}");
                        metrics.add("ccch_upload_errors_total", 1.0);
                        retry_at.insert(m, (std::time::Instant::now() + wait, attempts));
                    }
                }
            }
            metrics.set("ccch_uploads_pending", self.pending_count() as f64);
        }
    }

    /// Returns the bytes sent (0 when the store already held the object or it is gone locally).
    async fn upload_one(
        &self,
        marker: &Path,
        store: &Store,
        backend: &Backend,
        head_first: bool,
    ) -> Result<u64> {
        let m = read_marker(marker)?;
        let path = store.path(m.class, &m.key);
        let Some(obj) = store.get(m.class, &m.key)? else {
            // Evicted (or never committed) before it was uploaded: caches are losable.
            self.done(marker, &path);
            return Ok(0);
        };
        if head_first && backend.head(&m.key).await? == Some(obj.meta.size) {
            self.done(marker, &path);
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
        self.done(marker, &path);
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
    fn markers_are_newest_first_and_persist() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open_root(&d.path().join("store")).unwrap();
        let s = Spool::open(&d.path().join("spool"), &store).unwrap();
        s.enqueue(&store, "a", Class::BuildCi).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        s.enqueue(&store, "b", Class::BuildCi).unwrap();
        let ms = s.markers_newest_first();
        assert_eq!(ms.len(), 2);
        assert_eq!(read_marker(&ms[0]).unwrap().key, "b");
        assert!(s.is_pending(&store.path(Class::BuildCi, "a")));
        let again = Spool::open(&d.path().join("spool"), &store).unwrap();
        assert_eq!(again.pending_count(), 2);
    }
}

//! The play on an edge's disk: the cache grows into whatever fits and gives space back, coldest
//! first, as soon as free space falls under the barrier (the lower of a relative and an absolute
//! value). Caches of other programs on the same file system (JuiceFS's read cache) take part with
//! their own factor; their write staging never does.
//!
//! Order of eviction (charter A26):
//! 1. not pending, not used within the grace period: highest effective age first;
//! 2. not pending, younger: highest effective age first;
//! 3. pending uploads (the only copy of an object the store does not hold yet), last;
//!    pinned publications never.

use crate::class::{Class, PUBLICATION_PINS, publication_group};
use crate::config::Config;
use crate::metrics::Metrics;
use crate::spool::Spool;
use crate::store::{self, Store};
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const GRACE_SECS: i64 = 24 * 3600;
/// After a sweep, free this fraction of the file system beyond the barrier.
pub const HYSTERESIS: f64 = 0.02;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub bytes: u64,
    pub last_use: i64,
    pub factor: f64,
    pub pending: bool,
    pub pinned: bool,
    pub foreign: bool,
}

impl Candidate {
    pub fn effective_age(&self, now: i64) -> f64 {
        (now - self.last_use).max(0) as f64 * self.factor
    }
}

/// Indexes of the candidates to evict, in order, until `need` bytes are freed (or nothing is left).
pub fn plan(c: &[Candidate], need: u64, now: i64, grace: i64) -> Vec<usize> {
    let mut stages: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (i, x) in c.iter().enumerate() {
        if x.pinned {
            continue;
        }
        let stage = if x.pending {
            2
        } else if now - x.last_use >= grace {
            0
        } else {
            1
        };
        stages[stage].push(i);
    }
    let mut out = Vec::new();
    let mut freed = 0u64;
    for mut s in stages {
        s.sort_by(|&a, &b| c[b].effective_age(now).total_cmp(&c[a].effective_age(now)));
        for i in s {
            if freed >= need {
                return out;
            }
            freed += c[i].bytes;
            out.push(i);
        }
    }
    out
}

/// (total, available) bytes of the file system holding `path`.
pub fn fs_space(path: &Path) -> Result<(u64, u64)> {
    let s = rustix::fs::statvfs(path)?;
    let frsize = if s.f_frsize > 0 {
        s.f_frsize
    } else {
        s.f_bsize
    };
    Ok((s.f_blocks * frsize, s.f_bavail * frsize))
}

/// The store's candidates, with publications pinned (newest `PUBLICATION_PINS` per publication).
pub fn store_candidates(cfg: &Config, store: &Store, spool: &Spool) -> Vec<Candidate> {
    let entries = store.scan();
    let mut out = Vec::with_capacity(entries.len());
    // Publications: group by (bucket prefix, publication) using the trailer's key.
    let mut groups: HashMap<String, Vec<(i64, usize)>> = HashMap::new();
    for e in entries {
        let idx = out.len();
        if e.class == Class::Publication
            && let Ok(Some(meta)) = store::read_meta(&e.path)
            && let Some(b) = cfg.bucket_of_store_key(&meta.key)
        {
            let g = format!(
                "{}{}",
                b.prefix,
                publication_group(&meta.key[b.prefix.len()..])
            );
            groups.entry(g).or_default().push((e.written, idx));
        }
        out.push(Candidate {
            pending: spool.is_pending(&e.path),
            path: e.path,
            bytes: e.bytes,
            last_use: e.last_use,
            factor: e.class.factor(),
            pinned: false,
            foreign: false,
        });
    }
    for (_, mut v) in groups {
        v.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, idx) in v.into_iter().take(PUBLICATION_PINS) {
            out[idx].pinned = true;
        }
    }
    out
}

/// Files of a foreign cache; any directory named `rawstaging` (JuiceFS's unsent writes) is skipped.
pub fn foreign_candidates(root: &Path, factor: f64) -> Vec<Candidate> {
    let mut out = Vec::new();
    walk_skip_staging(root, &mut |p, md| {
        out.push(Candidate {
            path: p.to_path_buf(),
            bytes: md.len(),
            last_use: store::last_use(md),
            factor,
            pending: false,
            pinned: false,
            foreign: true,
        })
    });
    out
}

fn walk_skip_staging(dir: &Path, f: &mut dyn FnMut(&Path, &std::fs::Metadata)) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            if e.file_name() == "rawstaging" {
                continue;
            }
            walk_skip_staging(&p, f);
        } else if ft.is_file()
            && let Ok(md) = e.metadata()
        {
            f(&p, &md);
        }
    }
}

/// One round of the play. Returns the bytes evicted.
pub fn round(cfg: &Config, store: &Store, spool: &Spool, metrics: &Metrics) -> Result<u64> {
    let (total, free) = fs_space(cfg.measure_path())?;
    let barrier = cfg.barrier.bytes(total);
    metrics.set("ccch_fs_total_bytes", total as f64);
    metrics.set("ccch_fs_free_bytes", free as f64);
    metrics.set("ccch_barrier_bytes", barrier as f64);
    if free >= barrier {
        return Ok(0);
    }
    let need = barrier + (HYSTERESIS * total as f64) as u64 - free;
    let mut cands = store_candidates(cfg, store, spool);
    for f in &cfg.foreign {
        cands.extend(foreign_candidates(&f.path, f.factor));
    }
    let now = crate::now_unix();
    let order = plan(&cands, need, now, GRACE_SECS);
    let mut evicted = 0u64;
    for i in order {
        let c = &cands[i];
        if std::fs::remove_file(&c.path).is_ok() {
            evicted += c.bytes;
            let series = if c.foreign {
                "ccch_evicted_foreign_bytes_total"
            } else {
                "ccch_evicted_bytes_total"
            };
            metrics.add(series, c.bytes as f64);
        }
    }
    tracing::info!(
        need,
        evicted,
        free,
        barrier,
        "play: freed space under the barrier"
    );
    Ok(evicted)
}

/// Runs the play every 30 seconds.
pub async fn run(cfg: Arc<Config>, store: Store, spool: Arc<Spool>, metrics: Arc<Metrics>) {
    loop {
        let (c, s, sp, m) = (cfg.clone(), store.clone(), spool.clone(), metrics.clone());
        let r = tokio::task::spawn_blocking(move || round(&c, &s, &sp, &m)).await;
        match r {
            Ok(Err(e)) => tracing::warn!("play round failed: {e:#}"),
            Err(e) => tracing::warn!("play round panicked: {e}"),
            Ok(Ok(_)) => {}
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(bytes: u64, last_use: i64, factor: f64, pending: bool, pinned: bool) -> Candidate {
        Candidate {
            path: PathBuf::new(),
            bytes,
            last_use,
            factor,
            pending,
            pinned,
            foreign: false,
        }
    }

    #[test]
    fn coldest_effective_age_first_and_stops_when_enough() {
        let now = 100 * 86400;
        let v = vec![
            c(10, now - 10 * 86400, 1.0, false, false), // age 10 d
            c(10, now - 3 * 86400, 4.0, false, false),  // effective 12 d (zot-like)
            c(10, now - 20 * 86400, 1.0, false, false), // 20 d
        ];
        assert_eq!(plan(&v, 15, now, GRACE_SECS), vec![2, 1]);
    }

    #[test]
    fn grace_pending_and_pins() {
        let now = 100 * 86400;
        let v = vec![
            c(10, now - 3600, 1.0, false, false), // used an hour ago: stage 2
            c(10, now - 50 * 86400, 1.0, true, false), // pending: last
            c(10, now - 90 * 86400, 8.0, false, true), // pinned publication: never
            c(10, now - 2 * 86400, 1.0, false, false), // stage 1
        ];
        assert_eq!(plan(&v, 1000, now, GRACE_SECS), vec![3, 0, 1]);
        assert_eq!(plan(&v, 5, now, GRACE_SECS), vec![3]);
    }

    #[test]
    fn foreign_walk_skips_staging() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("uuid/raw/chunks")).unwrap();
        std::fs::create_dir_all(d.path().join("uuid/rawstaging/chunks")).unwrap();
        std::fs::write(d.path().join("uuid/raw/chunks/1"), b"a").unwrap();
        std::fs::write(d.path().join("uuid/rawstaging/chunks/2"), b"b").unwrap();
        let v = foreign_candidates(d.path(), 1.0);
        assert_eq!(v.len(), 1);
        assert!(v[0].path.ends_with("uuid/raw/chunks/1"));
    }
}

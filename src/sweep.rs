//! The play on the store: one singleton run (a timer or a CronJob) that keeps the store bucket
//! inside its budget.
//!
//! Budget (charter A9), two modes. Fixed (`fixed_tib`): the bucket's budget is exactly that size
//! minus the barrier; nothing else is measured, no other bucket is listed. Shrinking (`allowance_tib`,
//! `cap_tib`, `floor_tib`): the bucket may use up to `cap`; it shrinks when the account's other
//! buckets need room, down to `floor`; the account's stored-bytes allowance (minus its barrier) wins
//! over the floor, with an alert.
//!
//! Order (charter A26): last use = the latest of the store's write time and every edge's reported
//! use; effective age = time since last use x class factor; highest first, down to `hysteresis`
//! under the budget. Never: `_ccch/`, protected prefixes, Nix data, the pinned publications.
//! Nothing used within the grace period, and nothing by age while an edge's report is late,
//! unless the allowance itself is at risk. A kache entry (manifest + pack) goes as a pair,
//! manifest first, so no reader sees a manifest without its pack.

use crate::backend::{Backend, ListEntry};
use crate::class::{Class, PUBLICATION_PINS, publication_group};
use crate::config::{Config, SweepMode};
use crate::metrics::Metrics;
use crate::play::{Candidate, plan};
use crate::readlog;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;

const SUMMARY_KEY: &str = "_ccch/lastuse.tsv.gz";
const SWEEPS_PREFIX: &str = "_ccch/sweeps/";

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub usage: u64,
    pub others: u64,
    pub budget: u64,
    pub allowance_alert: bool,
    pub allowance_at_risk: bool,
    pub stale_edges: Vec<String>,
    pub evicted_objects: usize,
    pub evicted_bytes: u64,
    pub dry_run: bool,
}

/// The budget from the account's numbers. Returns (budget, alert).
pub fn budget(allowance: f64, barrier: u64, others: u64, cap: f64, floor: f64) -> (u64, bool) {
    let room = allowance - barrier as f64 - others as f64;
    if room >= floor {
        (room.min(cap) as u64, false)
    } else {
        (room.max(0.0) as u64, true)
    }
}

/// Fixed mode: the budget is the fixed size minus the barrier (of the fixed size). "At risk" means
/// usage above that budget; there is no allowance alert, as there is no floor to fall under.
pub fn fixed_budget(tib: f64, barrier: &crate::config::Barrier, usage: u64) -> (u64, bool) {
    let size = tib * crate::TIB;
    let budget = (size - barrier.bytes(size as u64) as f64).max(0.0) as u64;
    (budget, usage > budget)
}

/// Budget and risk for a run. `others` measures the account's other buckets and is called only in
/// shrinking mode. Returns (others, budget, alert, at_risk).
pub async fn resolve_budget(
    mode: SweepMode,
    barrier: &crate::config::Barrier,
    usage: u64,
    others: impl AsyncFnOnce() -> Result<u64>,
) -> Result<(u64, u64, bool, bool)> {
    match mode {
        SweepMode::Fixed { tib } => {
            let (b, risk) = fixed_budget(tib, barrier, usage);
            Ok((0, b, false, risk))
        }
        SweepMode::Shrinking {
            allowance_tib,
            cap_tib,
            floor_tib,
        } => {
            let others = others().await?;
            let allowance = allowance_tib * crate::TIB;
            let bar = barrier.bytes(allowance as u64);
            let (b, alert) = budget(
                allowance,
                bar,
                others,
                cap_tib * crate::TIB,
                floor_tib * crate::TIB,
            );
            let risk = (usage + others + bar) as f64 > allowance;
            Ok((others, b, alert, risk))
        }
    }
}

/// The group an object belongs to: a kache entry's manifest and pack share one.
pub fn group_of(key: &str) -> String {
    if key.contains("/v3/manifests/") && key.ends_with(".json") {
        key.replacen("/v3/manifests/", "/v3/packs/", 1)
            .trim_end_matches(".json")
            .to_string()
    } else if key.contains("/v3/packs/") && key.ends_with(".tar.zst") {
        key.trim_end_matches(".tar.zst").to_string()
    } else {
        key.to_string()
    }
}

struct Group {
    members: Vec<String>,
    bytes: u64,
    last_use: i64,
    written: i64,
    class: Class,
    pin_group: Option<String>,
}

/// The eviction order for one listing. Returns the groups' member keys in deletion order.
#[allow(clippy::too_many_arguments)]
pub fn decide(
    cfg: &Config,
    objects: &[ListEntry],
    last_use: &HashMap<String, i64>,
    need: u64,
    now: i64,
    grace: i64,
    allowance_at_risk: bool,
    protect: &[String],
) -> Vec<(String, u64)> {
    let mut groups: HashMap<String, Group> = HashMap::new();
    for o in objects {
        if o.key.starts_with("_ccch/") || protect.iter().any(|p| o.key.starts_with(p.as_str())) {
            continue;
        }
        let Some(bucket) = cfg.bucket_of_store_key(&o.key) else {
            continue;
        };
        if !bucket.class.sweepable() {
            continue;
        }
        let lu = last_use
            .get(&o.key)
            .copied()
            .unwrap_or(0)
            .max(o.last_modified);
        let gid = group_of(&o.key);
        let pin_group = (bucket.class == Class::Publication).then(|| {
            format!(
                "{}{}",
                bucket.prefix,
                publication_group(&o.key[bucket.prefix.len()..])
            )
        });
        let g = groups.entry(gid).or_insert_with(|| Group {
            members: Vec::new(),
            bytes: 0,
            last_use: 0,
            written: 0,
            class: bucket.class,
            pin_group,
        });
        g.members.push(o.key.clone());
        g.bytes += o.size;
        g.last_use = g.last_use.max(lu);
        g.written = g.written.max(o.last_modified);
    }
    let mut ids: Vec<String> = groups.keys().cloned().collect();
    ids.sort();
    // Pins: the newest PUBLICATION_PINS groups per publication.
    let mut pubs: HashMap<String, Vec<(i64, usize)>> = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        if let Some(pg) = &groups[id].pin_group {
            pubs.entry(pg.clone())
                .or_default()
                .push((groups[id].written, i));
        }
    }
    let mut pinned = vec![false; ids.len()];
    for (_, mut v) in pubs {
        v.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, i) in v.into_iter().take(PUBLICATION_PINS) {
            pinned[i] = true;
        }
    }
    let mut cands = Vec::new();
    let mut cand_ids = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let g = &groups[id];
        if !allowance_at_risk && now - g.last_use < grace {
            continue;
        }
        cands.push(Candidate {
            path: PathBuf::new(),
            bytes: g.bytes,
            last_use: g.last_use,
            factor: g.class.factor(),
            pending: false,
            pinned: pinned[i],
            foreign: false,
        });
        cand_ids.push(id.clone());
    }
    let mut out = Vec::new();
    for ci in plan(&cands, need, now, grace) {
        let g = &groups[&cand_ids[ci]];
        let mut members = g.members.clone();
        // Manifests (descriptions) first, then the data.
        members.sort_by_key(|k| !k.contains("/v3/manifests/"));
        let sizes: HashMap<&String, u64> = objects
            .iter()
            .filter(|o| g.members.contains(&o.key))
            .map(|o| (&o.key, o.size))
            .collect();
        for k in members {
            let s = sizes.get(&k).copied().unwrap_or(0);
            out.push((k, s));
        }
    }
    out
}

async fn load_last_use(
    backend: &Backend,
    listing: &[ListEntry],
    edges: &[String],
    stale_secs: i64,
    now: i64,
) -> Result<(HashMap<String, i64>, Vec<String>)> {
    let mut last: HashMap<String, i64> = HashMap::new();
    let summary_lm = listing
        .iter()
        .find(|o| o.key == SUMMARY_KEY)
        .map(|o| o.last_modified)
        .unwrap_or(0);
    if summary_lm > 0
        && let Some(data) = backend.get_bytes(SUMMARY_KEY).await?
    {
        last.extend(readlog::decode(&data).context("reading the last-use summary")?);
    }
    let mut newest: HashMap<String, i64> = HashMap::new();
    for o in listing
        .iter()
        .filter(|o| o.key.starts_with(readlog::STORE_PREFIX))
    {
        let edge = o.key[readlog::STORE_PREFIX.len()..]
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let e = newest.entry(edge).or_insert(0);
        *e = (*e).max(o.last_modified);
        // Reports written since (a day before) the summary are merged again: today's report grows.
        if o.last_modified + 86400 >= summary_lm
            && let Some(data) = backend.get_bytes(&o.key).await?
        {
            for (k, t) in readlog::decode(&data).unwrap_or_default() {
                let e = last.entry(k).or_insert(t);
                if t > *e {
                    *e = t;
                }
            }
        }
    }
    let stale = edges
        .iter()
        .filter(|e| newest.get(*e).is_none_or(|t| now - t > stale_secs))
        .cloned()
        .collect();
    Ok((last, stale))
}

pub async fn run(
    cfg: &Config,
    backend: &Backend,
    dry_run: bool,
    metrics: &Metrics,
) -> Result<Report> {
    let sc = cfg
        .sweep
        .as_ref()
        .context("the configuration has no [sweep] section")?;
    let now = crate::now_unix();
    let listing = backend
        .list_all("")
        .await
        .context("listing the store bucket")?;
    let usage: u64 = listing.iter().map(|o| o.size).sum();
    let (others, budget_bytes, alert, at_risk) =
        resolve_budget(sc.mode()?, &sc.barrier, usage, async || {
            let mut others = 0u64;
            for b in backend
                .list_buckets()
                .await
                .context("listing the account's buckets")?
            {
                if b != backend.bucket() {
                    others += backend
                        .for_bucket(&b)
                        .list_all("")
                        .await
                        .with_context(|| format!("listing bucket {b}"))?
                        .iter()
                        .map(|o| o.size)
                        .sum::<u64>();
                }
            }
            Ok(others)
        })
        .await?;
    let (mut last, stale) = load_last_use(
        backend,
        &listing,
        &sc.edges,
        sc.report_stale_hours * 3600,
        now,
    )
    .await?;
    let mut report = Report {
        usage,
        others,
        budget: budget_bytes,
        allowance_alert: alert,
        allowance_at_risk: at_risk,
        stale_edges: stale.clone(),
        dry_run,
        ..Default::default()
    };

    let mut deleted: Vec<(String, u64)> = Vec::new();
    if usage > budget_bytes && (stale.is_empty() || at_risk) {
        let need = usage - (budget_bytes as f64 * (1.0 - sc.hysteresis)) as u64;
        let order = decide(
            cfg,
            &listing,
            &last,
            need,
            now,
            sc.grace_hours * 3600,
            at_risk,
            &sc.protect_prefixes,
        );
        let mut lines = String::new();
        for chunk in order.chunks(1000) {
            let keys: Vec<String> = chunk.iter().map(|(k, _)| k.clone()).collect();
            let failed = if dry_run {
                Vec::new()
            } else {
                backend.delete_many(&keys).await?
            };
            for (k, s) in chunk {
                if failed.contains(k) {
                    continue;
                }
                lines.push_str(&format!("{k}\t{s}\n"));
                deleted.push((k.clone(), *s));
            }
        }
        report.evicted_objects = deleted.len();
        report.evicted_bytes = deleted.iter().map(|(_, s)| s).sum();
        if !dry_run && !deleted.is_empty() {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut gz, lines.as_bytes())?;
            backend
                .put_bytes(
                    &format!(
                        "{SWEEPS_PREFIX}{}.tsv.gz",
                        readlog::date_of(now) + &format!("-{now}")
                    ),
                    gz.finish()?,
                    Some("application/gzip"),
                )
                .await?;
        }
    } else if usage > budget_bytes {
        tracing::warn!(
            ?stale,
            "over budget, but read reports are late: no eviction by age this run"
        );
    }

    // Keep the summary to keys that still exist.
    if !dry_run {
        let present: std::collections::HashSet<&str> =
            listing.iter().map(|o| o.key.as_str()).collect();
        let gone: std::collections::HashSet<&str> =
            deleted.iter().map(|(k, _)| k.as_str()).collect();
        last.retain(|k, _| present.contains(k.as_str()) && !gone.contains(k.as_str()));
        backend
            .put_bytes(
                SUMMARY_KEY,
                readlog::encode(&last)?,
                Some("application/gzip"),
            )
            .await?;
    }

    metrics.set(
        "ccch_store_usage_bytes",
        (usage - report.evicted_bytes) as f64,
    );
    // The names observability reads (used / share): used after this run's eviction, the budget, the end of the run.
    metrics.set(
        "ccch_store_used_bytes",
        (usage - report.evicted_bytes) as f64,
    );
    metrics.set("ccch_sweep_end_timestamp_seconds", crate::now_unix() as f64);
    metrics.set("ccch_store_others_bytes", others as f64);
    metrics.set("ccch_store_budget_bytes", budget_bytes as f64);
    metrics.set("ccch_store_allowance_alert", if alert { 1.0 } else { 0.0 });
    metrics.set(
        "ccch_store_allowance_at_risk",
        if at_risk { 1.0 } else { 0.0 },
    );
    metrics.set("ccch_sweep_stale_edges", stale.len() as f64);
    metrics.set("ccch_sweep_evicted_bytes", report.evicted_bytes as f64);
    metrics.set("ccch_sweep_timestamp_seconds", now as f64);
    metrics.write();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        toml::from_str(
            r#"
edge_id = "t"
store_dir = "/s"
spool_dir = "/p"
[backend]
endpoint = "https://x"
region = "r"
bucket = "cache"
credentials_file = "/c"
[barrier]
relative = 0.05
absolute_gib = 100
[[bucket]]
name = "kache-trusted"
prefix = "kache/trusted/"
class = "build-trusted"
[[bucket]]
name = "kache-ci"
prefix = "kache/ci/"
class = "build-ci"
[[bucket]]
name = "geo"
prefix = "geo/"
class = "publication"
[[bucket]]
name = "nix"
prefix = "nix/"
class = "nix"
"#,
        )
        .unwrap()
    }

    fn o(key: &str, size: u64, lm: i64) -> ListEntry {
        ListEntry {
            key: key.into(),
            size,
            last_modified: lm,
        }
    }

    const D: i64 = 86400;

    #[test]
    fn budget_rules() {
        let t = crate::TIB;
        let barrier = (100.0 * crate::GIB) as u64;
        // Plenty of room: the cap.
        let (b, a) = budget(3.0 * t, barrier, (0.5 * t) as u64, 1.5 * t, 1.0 * t);
        assert_eq!((b, a), ((1.5 * t) as u64, false));
        // Others grow: shrink towards the floor.
        let (b, a) = budget(3.0 * t, barrier, (1.7 * t) as u64, 1.5 * t, 1.0 * t);
        assert!(!a && b < (1.5 * t) as u64 && b >= (1.0 * t) as u64);
        // Below the floor: the allowance wins, with an alert.
        let (b, a) = budget(3.0 * t, barrier, (2.5 * t) as u64, 1.5 * t, 1.0 * t);
        assert!(a && b < (1.0 * t) as u64);
    }

    fn bar() -> crate::config::Barrier {
        crate::config::Barrier {
            relative: 0.05,
            absolute_gib: 100.0,
        }
    }

    #[tokio::test]
    async fn fixed_mode_never_lists_other_buckets() {
        let (others, budget, alert, risk) = resolve_budget(
            SweepMode::Fixed { tib: 0.5 },
            &bar(),
            466_468_704_270,
            async || -> Result<u64> { panic!("fixed mode must not measure other buckets") },
        )
        .await
        .unwrap();
        // 0.5 TiB: 5 % = 25.6 GiB is lower than 100 GiB, so the budget is 486.4 GiB.
        assert_eq!(others, 0);
        assert!(budget.abs_diff((486.4 * crate::GIB) as u64) <= 1);
        assert!(!alert && !risk);
    }

    #[test]
    fn fixed_budget_value_and_eviction_threshold() {
        // 2 TiB: 5 % = 102.4 GiB, the absolute 100 GiB applies.
        let (b, _) = fixed_budget(2.0, &bar(), 0);
        assert_eq!(b, ((2.0 * crate::TIB) - 100.0 * crate::GIB) as u64);
        // Eviction (and "at risk") starts exactly above the budget, not at it.
        assert_eq!(fixed_budget(2.0, &bar(), b), (b, false));
        assert_eq!(fixed_budget(2.0, &bar(), b + 1), (b, true));
    }

    #[tokio::test]
    async fn shrinking_mode_still_measures_others() {
        let t = crate::TIB;
        let m = SweepMode::Shrinking {
            allowance_tib: 3.0,
            cap_tib: 1.5,
            floor_tib: 1.0,
        };
        let (others, b, alert, _) = resolve_budget(m, &bar(), 0, async || Ok((0.5 * t) as u64))
            .await
            .unwrap();
        assert_eq!(
            (others, b, alert),
            ((0.5 * t) as u64, (1.5 * t) as u64, false)
        );
    }

    #[test]
    fn kache_pairs_go_together_manifest_first() {
        assert_eq!(
            group_of("kache/trusted/artifacts/v3/manifests/serde/k1.json"),
            "kache/trusted/artifacts/v3/packs/serde/k1"
        );
        assert_eq!(
            group_of("kache/trusted/artifacts/v3/packs/serde/k1.tar.zst"),
            "kache/trusted/artifacts/v3/packs/serde/k1"
        );
        let now = 100 * D;
        let objs = vec![
            o(
                "kache/trusted/artifacts/v3/packs/serde/k1.tar.zst",
                100,
                now - 40 * D,
            ),
            o(
                "kache/trusted/artifacts/v3/manifests/serde/k1.json",
                1,
                now - 40 * D,
            ),
            o(
                "kache/trusted/artifacts/v3/packs/serde/k2.tar.zst",
                100,
                now - 5 * D,
            ),
        ];
        let order = decide(&cfg(), &objs, &HashMap::new(), 50, now, D, false, &[]);
        let keys: Vec<&str> = order.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "kache/trusted/artifacts/v3/manifests/serde/k1.json",
                "kache/trusted/artifacts/v3/packs/serde/k1.tar.zst"
            ]
        );
    }

    #[test]
    fn reported_reads_protect_old_writes() {
        let now = 100 * D;
        let objs = vec![
            o("kache/trusted/a", 10, now - 60 * D),
            o("kache/trusted/b", 10, now - 30 * D),
        ];
        let mut last = HashMap::new();
        last.insert("kache/trusted/a".to_string(), now - 2 * D); // read two days ago at an edge
        let order = decide(&cfg(), &objs, &last, 5, now, D, false, &[]);
        assert_eq!(order[0].0, "kache/trusted/b");
    }

    #[test]
    fn ci_ages_twice_as_fast_and_nix_never_goes() {
        let now = 100 * D;
        let objs = vec![
            o("kache/trusted/a", 10, now - 30 * D), // 30 d
            o("kache/ci/b", 10, now - 20 * D),      // 40 d effective
            o("nix/c", 10, now - 90 * D),           // never
        ];
        let order = decide(&cfg(), &objs, &HashMap::new(), 1000, now, D, false, &[]);
        let keys: Vec<&str> = order.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["kache/ci/b", "kache/trusted/a"]);
    }

    #[test]
    fn grace_and_pins() {
        let now = 100 * D;
        let objs = vec![
            o("geo/motis/1.tar.zst", 10, now - 30 * D),
            o("geo/motis/2.tar.zst", 10, now - 20 * D),
            o("geo/motis/3.tar.zst", 10, now - 10 * D),
            o("kache/trusted/young", 10, now - 3600),
        ];
        // Not at risk: the young one stays, the two newest bundles are pinned.
        let order = decide(&cfg(), &objs, &HashMap::new(), 1000, now, D, false, &[]);
        assert_eq!(
            order.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec!["geo/motis/1.tar.zst"]
        );
        // At risk: the young one may go too; pins still never.
        let order = decide(&cfg(), &objs, &HashMap::new(), 1000, now, D, true, &[]);
        assert_eq!(order.len(), 2);
        assert!(
            order
                .iter()
                .all(|(k, _)| k != "geo/motis/2.tar.zst" && k != "geo/motis/3.tar.zst")
        );
    }

    #[test]
    fn unknown_and_internal_prefixes_are_never_deleted() {
        let now = 100 * D;
        let objs = vec![
            o("_ccch/lastuse.tsv.gz", 10, 0),
            o("other/x", 10, 0),
            o("kache/trusted/p", 10, 0),
        ];
        let order = decide(
            &cfg(),
            &objs,
            &HashMap::new(),
            1000,
            now,
            D,
            true,
            &["kache/trusted/p".to_string()],
        );
        assert!(order.is_empty());
    }
}

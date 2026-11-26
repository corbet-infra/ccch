//! Starting hot (charter A14): fill an edge from what its site already holds, locally, newest
//! first, and queue every object for the store (the uploader asks the store first, so an object
//! another site already uploaded never crosses the line again).

use crate::backend::Backend;
use crate::config::{Bucket, Config};
use crate::spool::Spool;
use crate::store::{self, Meta, Store};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use md5::{Digest as _, Md5};
use sha2::Sha256;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Copy)]
pub struct Seeded {
    pub objects: u64,
    pub bytes: u64,
    pub skipped: u64,
}

fn bucket<'a>(cfg: &'a Config, name: &str) -> Result<&'a Bucket> {
    cfg.bucket(name)
        .with_context(|| format!("bucket {name} is not configured"))
}

fn finish(
    cfg: &Config,
    store: &Store,
    spool: &Spool,
    b: &Bucket,
    tmp: &Path,
    meta: Meta,
    written: i64,
) -> Result<()> {
    let path = store.commit(b.class, tmp, &meta)?;
    store::set_times(&path, Some(written), Some(written))?;
    if cfg.uploads.enabled {
        spool.enqueue(store, &meta.key, b.class)?;
    }
    Ok(())
}

/// Seeds from a directory that holds one S3 bucket as files (versitygw's posix layout: the key is
/// the path below the directory). Names starting with `.` (versitygw's own state) are skipped.
pub fn from_dir(
    cfg: &Config,
    store: &Store,
    spool: &Spool,
    bucket_name: &str,
    dir: &Path,
    newer_than_days: Option<i64>,
) -> Result<Seeded> {
    let b = bucket(cfg, bucket_name)?;
    let cutoff = newer_than_days.map(|d| crate::now_unix() - d * 86400);
    let mut files: Vec<(i64, PathBuf, String)> = Vec::new();
    collect(dir, dir, &mut files)?;
    if let Some(c) = cutoff {
        files.retain(|(t, _, _)| *t >= c);
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = Seeded::default();
    let mut buf = vec![0u8; 256 * 1024];
    for (mtime, path, rel) in files {
        let skey = format!("{}{}", b.prefix, rel);
        if store.get(b.class, &skey)?.is_some() {
            out.skipped += 1;
            continue;
        }
        let tmp = store.tmp_path();
        let mut r = std::fs::File::open(&path)?;
        let mut w = std::fs::File::create(&tmp)?;
        let mut md5 = Md5::new();
        let mut sha = Sha256::new();
        let mut size = 0u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            md5.update(&buf[..n]);
            sha2::Digest::update(&mut sha, &buf[..n]);
            w.write_all(&buf[..n])?;
            size += n as u64;
        }
        drop(w);
        let meta = Meta {
            key: skey,
            size,
            etag: hex::encode(md5.finalize()),
            content_type: None,
            sha256: Some(hex::encode(sha2::Digest::finalize(sha))),
            written: mtime,
        };
        finish(cfg, store, spool, b, &tmp, meta, mtime)?;
        out.objects += 1;
        out.bytes += size;
        if out.objects % 10000 == 0 {
            tracing::info!(objects = out.objects, bytes = out.bytes, "seeding");
        }
    }
    Ok(out)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(i64, PathBuf, String)>) -> Result<()> {
    for e in std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .flatten()
    {
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let ft = e.file_type()?;
        let p = e.path();
        if ft.is_dir() {
            collect(root, &p, out)?;
        } else if ft.is_file() {
            let md = e.metadata()?;
            let rel = p
                .strip_prefix(root)?
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            out.push((store::mtime(&md), p, rel));
        }
    }
    Ok(())
}

/// Fetches one object to its own tmp file; two retries, then the error. `None`: gone at the source.
async fn fetch_one(
    store: &Store,
    src: &Backend,
    o: &crate::backend::ListEntry,
) -> Result<Option<(PathBuf, crate::backend::Fetched)>> {
    let mut attempt = 0;
    loop {
        let tmp = store.tmp_path();
        match src.get_to_file(&o.key, &tmp).await {
            Ok(Some(f)) if f.size != o.size => {
                let _ = std::fs::remove_file(&tmp);
                bail!("{}: listed {} bytes, fetched {}", o.key, o.size, f.size);
            }
            Ok(Some(f)) => return Ok(Some((tmp, f))),
            Ok(None) => {
                let _ = std::fs::remove_file(&tmp);
                return Ok(None);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                attempt += 1;
                if attempt > 2 {
                    return Err(e.context(format!("fetching {}", o.key)));
                }
                tracing::warn!(key = %o.key, attempt, "fetch failed, retrying: {e:#}");
            }
        }
    }
}

/// Seeds from another S3 endpoint (Frankfurt: the old JuiceFS gateway buckets).
#[allow(clippy::too_many_arguments)]
pub async fn from_s3(
    cfg: &Config,
    store: &Store,
    spool: &Spool,
    bucket_name: &str,
    src: &Backend,
    src_prefix: &str,
    newer_than_days: Option<i64>,
    concurrency: usize,
) -> Result<Seeded> {
    let b = bucket(cfg, bucket_name)?.clone();
    let cutoff = newer_than_days.map(|d| crate::now_unix() - d * 86400);
    let mut list = src.list_all(src_prefix).await?;
    if let Some(c) = cutoff {
        list.retain(|o| o.last_modified >= c);
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.last_modified));
    let mut out = Seeded::default();
    let mut todo = Vec::new();
    for o in list {
        let skey = format!("{}{}", b.prefix, &o.key[src_prefix.len()..]);
        if store.get(b.class, &skey)?.is_some() {
            out.skipped += 1;
        } else {
            todo.push((o, skey));
        }
    }
    // Fetches run concurrently (latency-bound); Store and Spool are only touched here, in one task.
    let mut fetched = futures_util::stream::iter(todo)
        .map(|(o, skey)| async move {
            let r = fetch_one(store, src, &o).await;
            (o, skey, r)
        })
        .buffer_unordered(concurrency.max(1));
    while let Some((o, skey, r)) = fetched.next().await {
        let Some((tmp, f)) = r? else { continue };
        let etag = match f.etag {
            Some(e) if !e.is_empty() => e,
            _ => {
                let mut h = Md5::new();
                h.update(std::fs::read(&tmp)?);
                hex::encode(h.finalize())
            }
        };
        let meta = Meta {
            key: skey,
            size: f.size,
            etag,
            content_type: f.content_type,
            sha256: None,
            written: o.last_modified,
        };
        finish(cfg, store, spool, &b, &tmp, meta, o.last_modified)?;
        out.objects += 1;
        out.bytes += f.size;
        if out.objects % 10000 == 0 {
            tracing::info!(objects = out.objects, bytes = out.bytes, "seeding");
        }
    }
    Ok(out)
}

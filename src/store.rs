//! The edge's hot copies: one file per object.
//!
//! Layout: `<root>/<class>/<h0h1>/<h2h3>/<sha256(store key)>`. A file holds the body, then a JSON
//! trailer with the object's metadata, then the trailer length (u32 LE) and the magic `CCH1`. A
//! torn file (crash while writing) fails the length check and is treated as absent. The file's
//! mtime is the object's write time; its atime is set explicitly on every use, so the play does not
//! depend on the file system's atime setting.

use crate::class::Class;
use crate::sigv4::sha256_hex;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 4] = b"CCH1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Meta {
    /// The key in the store bucket (with the bucket prefix).
    pub key: String,
    pub size: u64,
    /// Without quotes.
    pub etag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Hex SHA-256 of the body, when known (lets the uploader sign the payload).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Unix seconds.
    pub written: i64,
}

#[derive(Debug, Clone)]
pub struct Object {
    pub path: PathBuf,
    pub meta: Meta,
}

/// One file of the store as the play sees it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub class: Class,
    pub path: PathBuf,
    pub bytes: u64,
    /// Unix seconds: max(atime, mtime).
    pub last_use: i64,
    /// Unix seconds: mtime.
    pub written: i64,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

pub fn key_hash(key: &str) -> String {
    sha256_hex(key.as_bytes())
}

impl Store {
    pub fn open_root(root: &Path) -> Result<Store> {
        std::fs::create_dir_all(root.join("tmp"))
            .with_context(|| format!("creating {}", root.display()))?;
        for c in Class::ALL {
            std::fs::create_dir_all(root.join(c.dir()))?;
        }
        // Leftovers of writes interrupted by a crash. Only old ones: another process (a seed beside
        // the running edge) may be writing into the same directory right now.
        let hour_ago = crate::now_unix() - 3600;
        if let Ok(rd) = std::fs::read_dir(root.join("tmp")) {
            for e in rd.flatten() {
                if e.metadata().is_ok_and(|m| mtime(&m) < hour_ago) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(Store {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, class: Class, key: &str) -> PathBuf {
        let h = key_hash(key);
        self.root
            .join(class.dir())
            .join(&h[0..2])
            .join(&h[2..4])
            .join(&h)
    }

    /// A fresh temporary file name inside the store (same file system, so commit is a rename).
    pub fn tmp_path(&self) -> PathBuf {
        let n: u64 = rand::random();
        self.root.join("tmp").join(format!("{n:016x}"))
    }

    /// The object, if a complete copy is present.
    pub fn get(&self, class: Class, key: &str) -> Result<Option<Object>> {
        let path = self.path(class, key);
        match read_meta(&path) {
            Ok(Some(meta)) if meta.key == key => Ok(Some(Object { path, meta })),
            Ok(Some(_)) => Ok(None), // a hash collision; never serve someone else's object
            Ok(None) => {
                if path.exists() {
                    let _ = std::fs::remove_file(&path); // torn
                }
                Ok(None)
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Appends the trailer to `tmp` (which holds exactly the body) and moves it into place.
    pub fn commit(&self, class: Class, tmp: &Path, meta: &Meta) -> Result<PathBuf> {
        use std::io::Write;
        let len = std::fs::metadata(tmp)?.len();
        if len != meta.size {
            bail!("body is {len} bytes, metadata says {}", meta.size);
        }
        let json = serde_json::to_vec(meta)?;
        let mut f = std::fs::OpenOptions::new().append(true).open(tmp)?;
        f.write_all(&json)?;
        f.write_all(&(json.len() as u32).to_le_bytes())?;
        f.write_all(MAGIC)?;
        f.sync_data()?;
        drop(f);
        let dest = self.path(class, &meta.key);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(tmp, &dest)?;
        Ok(dest)
    }

    /// Every complete object file of the store (the play's view). Unreadable files are skipped.
    pub fn scan(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for c in Class::ALL {
            walk_files(&self.root.join(c.dir()), &mut |path, md| {
                out.push(Entry {
                    class: c,
                    path: path.to_path_buf(),
                    bytes: md.len(),
                    last_use: last_use(md),
                    written: mtime(md),
                });
            });
        }
        out
    }
}

/// Reads the trailer. `Ok(None)` when the file is not a complete object.
pub fn read_meta(path: &Path) -> Result<Option<Meta>> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len < 8 {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(len - 8))?;
    let mut tail = [0u8; 8];
    f.read_exact(&mut tail)?;
    if &tail[4..8] != MAGIC {
        return Ok(None);
    }
    let json_len = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as u64;
    if json_len + 8 > len {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(len - 8 - json_len))?;
    let mut json = vec![0u8; json_len as usize];
    f.read_exact(&mut json)?;
    let meta: Meta = match serde_json::from_slice(&json) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if meta.size + json_len + 8 != len {
        return Ok(None);
    }
    Ok(Some(meta))
}

pub fn walk_files(dir: &Path, f: &mut dyn FnMut(&Path, &std::fs::Metadata)) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            walk_files(&p, f);
        } else if ft.is_file()
            && let Ok(md) = e.metadata()
        {
            f(&p, &md);
        }
    }
}

fn secs(t: std::io::Result<SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn mtime(md: &std::fs::Metadata) -> i64 {
    secs(md.modified())
}

pub fn last_use(md: &std::fs::Metadata) -> i64 {
    secs(md.accessed()).max(mtime(md))
}

/// Records a use: atime = now, mtime unchanged.
pub fn touch(path: &Path) {
    let now = crate::now_unix();
    let _ = set_times(path, Some(now), None);
}

/// Sets atime and/or mtime (Unix seconds); `None` leaves a time unchanged.
pub fn set_times(path: &Path, atime: Option<i64>, mtime: Option<i64>) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
    let ts = |t: Option<i64>| match t {
        Some(s) => Timespec {
            tv_sec: s,
            tv_nsec: 0,
        },
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
    };
    let times = Timestamps {
        last_access: ts(atime),
        last_modification: ts(mtime),
    };
    utimensat(CWD, path, &times, AtFlags::empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(key: &str, size: u64) -> Meta {
        Meta {
            key: key.into(),
            size,
            etag: "e".into(),
            content_type: None,
            sha256: None,
            written: 1,
        }
    }

    #[test]
    fn commit_get_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open_root(d.path()).unwrap();
        let tmp = s.tmp_path();
        std::fs::write(&tmp, b"hello").unwrap();
        s.commit(Class::BuildTrusted, &tmp, &meta("kache/trusted/a", 5))
            .unwrap();
        let o = s
            .get(Class::BuildTrusted, "kache/trusted/a")
            .unwrap()
            .unwrap();
        assert_eq!(o.meta.size, 5);
        let mut body = vec![0u8; 5];
        std::fs::File::open(&o.path)
            .unwrap()
            .read_exact(&mut body)
            .unwrap();
        assert_eq!(&body, b"hello");
        assert!(s.get(Class::BuildCi, "kache/trusted/a").unwrap().is_none());
        assert_eq!(s.scan().len(), 1);
    }

    #[test]
    fn torn_file_is_absent_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open_root(d.path()).unwrap();
        let p = s.path(Class::BuildCi, "k");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"partial body without trailer").unwrap();
        assert!(s.get(Class::BuildCi, "k").unwrap().is_none());
        assert!(!p.exists());
    }

    #[test]
    fn commit_refuses_wrong_size() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open_root(d.path()).unwrap();
        let tmp = s.tmp_path();
        std::fs::write(&tmp, b"abc").unwrap();
        assert!(s.commit(Class::BuildCi, &tmp, &meta("k", 4)).is_err());
    }

    #[test]
    fn touch_keeps_write_time() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, b"x").unwrap();
        set_times(&p, Some(1000), Some(2000)).unwrap();
        touch(&p);
        let md = std::fs::metadata(&p).unwrap();
        assert_eq!(mtime(&md), 2000);
        assert!(last_use(&md) > 2000);
    }
}

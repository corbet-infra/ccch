//! Read reports: which store keys this edge served, and when last.
//!
//! The store never sees a hit on an edge's disk, so each edge reports its uses. One file per UTC
//! day (gzip, `key\tunix-seconds` per line, one line per key: the day's last use) is kept in the
//! spool and shipped to `_ccch/reads/<edge>/<YYYY-MM-DD>.tsv.gz` in the store; the sweeper merges
//! them into last-use times.

use crate::backend::Backend;
use anyhow::{Context, Result};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use time::OffsetDateTime;
use time::macros::format_description;

pub const STORE_PREFIX: &str = "_ccch/reads/";
/// Local report files older than this many days are deleted once shipped.
const KEEP_LOCAL_DAYS: i64 = 3;

pub fn date_of(ts: i64) -> String {
    let t = OffsetDateTime::from_unix_timestamp(ts).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    t.format(&format_description!("[year]-[month]-[day]"))
        .unwrap_or_default()
}

pub fn encode(map: &HashMap<String, i64>) -> Result<Vec<u8>> {
    let mut keys: Vec<_> = map.iter().collect();
    keys.sort();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    for (k, t) in keys {
        writeln!(gz, "{k}\t{t}")?;
    }
    Ok(gz.finish()?)
}

pub fn decode(data: &[u8]) -> Result<Vec<(String, i64)>> {
    let mut text = String::new();
    GzDecoder::new(data).read_to_string(&mut text)?;
    Ok(text
        .lines()
        .filter_map(|l| {
            let (k, t) = l.rsplit_once('\t')?;
            Some((k.to_string(), t.parse().ok()?))
        })
        .collect())
}

pub struct ReadLog {
    edge: String,
    dir: PathBuf,
    current: Mutex<(String, HashMap<String, i64>)>,
}

impl ReadLog {
    pub fn open(edge: &str, spool_dir: &Path) -> Result<ReadLog> {
        let dir = spool_dir.join("reads");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let today = date_of(crate::now_unix());
        let mut map = HashMap::new();
        if let Ok(data) = std::fs::read(dir.join(format!("{today}.tsv.gz"))) {
            map.extend(decode(&data).unwrap_or_default());
        }
        Ok(ReadLog {
            edge: edge.into(),
            dir,
            current: Mutex::new((today, map)),
        })
    }

    pub fn record(&self, key: &str, ts: i64) {
        let day = date_of(ts);
        let mut cur = self.current.lock().expect("read log lock");
        if cur.0 != day {
            let (old_day, old_map) = std::mem::take(&mut *cur);
            let _ = self.write_day(&old_day, &old_map);
            *cur = (day, HashMap::new());
        }
        let e = cur.1.entry(key.to_string()).or_insert(ts);
        if ts > *e {
            *e = ts;
        }
    }

    fn write_day(&self, day: &str, map: &HashMap<String, i64>) -> Result<()> {
        if day.is_empty() {
            return Ok(());
        }
        let path = self.dir.join(format!("{day}.tsv.gz"));
        let tmp = self.dir.join(format!(".{day}.tmp"));
        std::fs::write(&tmp, encode(map)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Writes the current day's report to the spool.
    pub fn flush(&self) -> Result<()> {
        let (day, map) = {
            let cur = self.current.lock().expect("read log lock");
            (cur.0.clone(), cur.1.clone())
        };
        self.write_day(&day, &map)
    }

    /// Uploads every local report and drops old ones that are safely in the store.
    pub async fn ship(&self, backend: &Backend) -> Result<()> {
        self.flush()?;
        let today = date_of(crate::now_unix());
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "gz")
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        files.sort();
        for p in files {
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let day = name.trim_end_matches(".tsv.gz").to_string();
            let data = std::fs::read(&p)?;
            backend
                .put_bytes(
                    &format!("{STORE_PREFIX}{}/{name}", self.edge),
                    data,
                    Some("application/gzip"),
                )
                .await
                .with_context(|| format!("shipping read report {name}"))?;
            if day < today && age_days(&day) > KEEP_LOCAL_DAYS {
                let _ = std::fs::remove_file(&p);
            }
        }
        Ok(())
    }
}

fn age_days(day: &str) -> i64 {
    let f = format_description!("[year]-[month]-[day]");
    match time::Date::parse(day, &f) {
        Ok(d) => (OffsetDateTime::now_utc().date() - d).whole_days(),
        Err(_) => i64::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let mut m = HashMap::new();
        m.insert("kache/trusted/a".to_string(), 10);
        m.insert("sccache/trusted/b\tc".to_string(), 20);
        let mut back = decode(&encode(&m).unwrap()).unwrap();
        back.sort();
        assert_eq!(
            back,
            vec![
                ("kache/trusted/a".to_string(), 10),
                ("sccache/trusted/b\tc".to_string(), 20)
            ]
        );
    }

    #[test]
    fn record_keeps_latest_and_persists() {
        let d = tempfile::tempdir().unwrap();
        let now = crate::now_unix();
        let log = ReadLog::open("e", d.path()).unwrap();
        log.record("k", now - 5);
        log.record("k", now);
        log.record("k", now - 10);
        log.flush().unwrap();
        let again = ReadLog::open("e", d.path()).unwrap();
        assert_eq!(again.current.lock().unwrap().1.get("k"), Some(&now));
    }

    #[test]
    fn dates() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(1_764_115_200), "2025-11-26");
    }
}

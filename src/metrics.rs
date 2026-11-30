//! Gauges and counters in the Prometheus text format, written to a file for the node exporter's
//! textfile collector (atomically: a temporary file, then a rename).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
pub struct Metrics {
    path: Option<PathBuf>,
    values: Mutex<BTreeMap<String, f64>>,
}

impl Metrics {
    pub fn new(path: Option<PathBuf>) -> Metrics {
        Metrics {
            path,
            values: Mutex::new(BTreeMap::new()),
        }
    }

    /// `series` is a name with optional labels: `ccch_store_bytes{class="build-ci"}`.
    pub fn set(&self, series: &str, v: f64) {
        self.values
            .lock()
            .expect("metrics lock")
            .insert(series.to_string(), v);
    }

    pub fn add(&self, series: &str, v: f64) {
        *self
            .values
            .lock()
            .expect("metrics lock")
            .entry(series.to_string())
            .or_insert(0.0) += v;
    }

    pub fn render(&self) -> String {
        let values = self.values.lock().expect("metrics lock");
        let mut out = String::new();
        for (k, v) in values.iter() {
            out.push_str(&format!("{k} {v}\n"));
        }
        out
    }

    pub fn write(&self) {
        let Some(path) = &self.path else { return };
        if let Err(e) = self.try_write(path) {
            tracing::warn!(path = %path.display(), error = %e, "writing the metrics file failed");
        }
    }

    /// Temporary file in the same directory, then a rename: a reader never sees half a file.
    fn try_write(&self, path: &std::path::Path) -> std::io::Result<()> {
        let tmp = path.with_extension("prom.tmp");
        std::fs::write(&tmp, self.render())?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_sorted_series() {
        let m = Metrics::new(None);
        m.set("b_total", 2.0);
        m.add("a{x=\"1\"}", 1.0);
        m.add("a{x=\"1\"}", 1.5);
        assert_eq!(m.render(), "a{x=\"1\"} 2.5\nb_total 2\n");
    }

    #[test]
    fn writes_the_file_atomically_and_it_parses() {
        let dir = std::env::temp_dir().join(format!("ccch-metrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ccch-sweep.prom");
        let m = Metrics::new(Some(path.clone()));
        m.set("ccch_store_used_bytes", 472624787306.0);
        m.set("ccch_store_budget_bytes", 1044536046388.0);
        m.write();
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: std::collections::BTreeMap<&str, f64> = text
            .lines()
            .map(|l| {
                let (k, v) = l.split_once(' ').unwrap();
                (k, v.parse().unwrap())
            })
            .collect();
        assert_eq!(parsed["ccch_store_used_bytes"], 472624787306.0);
        assert_eq!(parsed["ccch_store_budget_bytes"], 1044536046388.0);
        // No sample carries a timestamp, and no temporary file is left behind.
        assert!(text.lines().all(|l| l.split(' ').count() == 2));
        assert!(!dir.join("ccch-sweep.prom.tmp").exists());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}

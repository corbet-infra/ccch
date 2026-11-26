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
        let tmp = path.with_extension("prom.tmp");
        if std::fs::write(&tmp, self.render()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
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
}

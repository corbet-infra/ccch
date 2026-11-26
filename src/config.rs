//! The edge's configuration (one TOML file; secrets are referenced by path, never inlined).

use crate::class::Class;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The name of this edge in read reports (`srv`, `fra-b`, ...).
    pub edge_id: String,
    /// Addresses the S3 endpoint listens on (`127.0.0.1:7090`, `[::]:7090`).
    #[serde(default)]
    pub listen: Vec<String>,
    /// Hot copies, one file per object.
    pub store_dir: PathBuf,
    /// Pending uploads, multipart parts and read reports (survive restarts).
    pub spool_dir: PathBuf,
    /// The path whose file system the play measures (default: `store_dir`).
    pub measure_path: Option<PathBuf>,
    /// Prometheus text-format file (node exporter textfile collector), optional.
    pub metrics_file: Option<PathBuf>,
    pub backend: BackendConfig,
    pub barrier: Barrier,
    #[serde(default)]
    pub uploads: Uploads,
    #[serde(default, rename = "bucket")]
    pub buckets: Vec<Bucket>,
    #[serde(default, rename = "credential")]
    pub credentials: Vec<CredentialConfig>,
    /// Caches of other programs on the same file system that take part in the play (for example
    /// JuiceFS's read cache). Their write staging is never touched.
    #[serde(default, rename = "foreign_cache")]
    pub foreign: Vec<Foreign>,
    #[serde(default)]
    pub sweep: Option<SweepConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    /// `https://s3.eu-luxembourg-2.megas4.com`
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// AWS shared-credentials file (`aws_access_key_id`, `aws_secret_access_key`).
    pub credentials_file: PathBuf,
    /// Extra trusted root certificates (PEM), for a store behind a private CA.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

/// A relative and an absolute free-space barrier; the LOWER one in bytes applies (charter A7).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Barrier {
    pub relative: f64,
    pub absolute_gib: f64,
}

impl Barrier {
    /// Bytes that must stay free on a file system of `total` bytes.
    pub fn bytes(&self, total: u64) -> u64 {
        let rel = self.relative * total as f64;
        let abs = self.absolute_gib * crate::GIB;
        rel.min(abs).max(0.0) as u64
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uploads {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_parallel")]
    pub parallel: usize,
    /// Ask the store first and skip objects it already holds (saves the slow line).
    #[serde(default = "default_true")]
    pub head_before_put: bool,
}

impl Default for Uploads {
    fn default() -> Self {
        Uploads {
            enabled: true,
            parallel: default_parallel(),
            head_before_put: true,
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_parallel() -> usize {
    4
}

/// A bucket name the clients use, and where its objects live in the store.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bucket {
    pub name: String,
    /// Key prefix in the store bucket, ending in `/` (`kache/trusted/`).
    pub prefix: String,
    pub class: Class,
    /// Anonymous GetObject/HeadObject (never List).
    #[serde(default)]
    pub anonymous_read: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialConfig {
    /// AWS shared-credentials file holding this client's key pair.
    pub file: PathBuf,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Foreign {
    pub path: PathBuf,
    #[serde(default = "default_factor")]
    pub factor: f64,
}

fn default_factor() -> f64 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepConfig {
    /// The stored-bytes allowance of the whole account (all buckets).
    pub allowance_tib: f64,
    /// The store bucket may grow up to this ...
    pub cap_tib: f64,
    /// ... and shrinks for other buckets down to this; the allowance wins over the floor.
    pub floor_tib: f64,
    /// Free headroom kept in the allowance (lower of the two, as everywhere).
    pub barrier: Barrier,
    /// Edges whose read reports must be fresh before anything is evicted by age.
    #[serde(default)]
    pub edges: Vec<String>,
    #[serde(default = "default_stale_hours")]
    pub report_stale_hours: i64,
    #[serde(default = "default_grace_hours")]
    pub grace_hours: i64,
    /// Evict this fraction below the budget, so the next run does not start at once.
    #[serde(default = "default_hysteresis")]
    pub hysteresis: f64,
    /// Key prefixes the sweeper never deletes (besides `_ccch/` and non-sweepable classes).
    #[serde(default)]
    pub protect_prefixes: Vec<String>,
}

fn default_stale_hours() -> i64 {
    48
}
fn default_grace_hours() -> i64 {
    24
}
fn default_hysteresis() -> f64 {
    0.02
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.edge_id.is_empty() || self.edge_id.contains('/') {
            bail!("edge_id must be a non-empty name without '/'");
        }
        for b in &self.buckets {
            if !b.prefix.ends_with('/')
                || b.prefix.starts_with('/')
                || b.prefix.starts_with("_ccch")
            {
                bail!(
                    "bucket {}: prefix must end in '/', not start with '/' or '_ccch'",
                    b.name
                );
            }
        }
        for (i, a) in self.buckets.iter().enumerate() {
            for b in &self.buckets[i + 1..] {
                if a.name == b.name {
                    bail!("bucket {} is declared twice", a.name);
                }
                if a.prefix.starts_with(&b.prefix) || b.prefix.starts_with(&a.prefix) {
                    bail!(
                        "buckets {} and {} have overlapping prefixes",
                        a.name,
                        b.name
                    );
                }
            }
        }
        for c in &self.credentials {
            for name in c.read.iter().chain(c.write.iter()) {
                if self.bucket(name).is_none() {
                    bail!(
                        "credential {} names unknown bucket {}",
                        c.file.display(),
                        name
                    );
                }
            }
        }
        for f in &self.foreign {
            if f.path
                .components()
                .any(|c| matches!(c, Component::Normal(n) if n == "rawstaging"))
            {
                bail!(
                    "foreign cache {} is inside a write staging directory",
                    f.path.display()
                );
            }
            if f.factor <= 0.0 {
                bail!(
                    "foreign cache {}: factor must be positive",
                    f.path.display()
                );
            }
        }
        if !(0.0..=1.0).contains(&self.barrier.relative) || self.barrier.absolute_gib < 0.0 {
            bail!("barrier: relative must be within 0..1 and absolute_gib non-negative");
        }
        Ok(())
    }

    pub fn bucket(&self, name: &str) -> Option<&Bucket> {
        self.buckets.iter().find(|b| b.name == name)
    }

    /// The bucket whose prefix holds this store key.
    pub fn bucket_of_store_key(&self, key: &str) -> Option<&Bucket> {
        self.buckets.iter().find(|b| key.starts_with(&b.prefix))
    }

    pub fn measure_path(&self) -> &Path {
        self.measure_path.as_deref().unwrap_or(&self.store_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> &'static str {
        r#"
edge_id = "srv"
store_dir = "/tmp/s"
spool_dir = "/tmp/p"
[backend]
endpoint = "https://s3.example"
region = "r"
bucket = "cache"
credentials_file = "/run/s4"
[barrier]
relative = 0.05
absolute_gib = 100
[[bucket]]
name = "kache-trusted"
prefix = "kache/trusted/"
class = "build-trusted"
anonymous_read = true
"#
    }

    #[test]
    fn lower_barrier_applies() {
        let b = Barrier {
            relative: 0.05,
            absolute_gib: 100.0,
        };
        // 10 TiB: 5 % is 512 GiB, so the absolute 100 GiB applies.
        assert_eq!(
            b.bytes((10.0 * crate::TIB) as u64),
            (100.0 * crate::GIB) as u64
        );
        // 208 GiB at 20 % / 40 GiB: 41.6 GiB vs 40 GiB -> 40 GiB.
        let s = Barrier {
            relative: 0.20,
            absolute_gib: 40.0,
        };
        assert_eq!(
            s.bytes((208.0 * crate::GIB) as u64),
            (40.0 * crate::GIB) as u64
        );
    }

    #[test]
    fn parses_and_validates() {
        let cfg: Config = toml::from_str(base()).unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.bucket("kache-trusted").unwrap().class,
            Class::BuildTrusted
        );
        assert!(
            cfg.bucket_of_store_key("kache/trusted/artifacts/x")
                .is_some()
        );
    }

    #[test]
    fn refuses_staging_as_foreign_cache() {
        let text = format!(
            "{}\n[[foreign_cache]]\npath = \"/c/jfs-b/uuid/rawstaging\"\n",
            base()
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn refuses_overlapping_prefixes() {
        let text = format!(
            "{}\n[[bucket]]\nname = \"x\"\nprefix = \"kache/\"\nclass = \"build-ci\"\n",
            base()
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        assert!(cfg.validate().is_err());
    }
}

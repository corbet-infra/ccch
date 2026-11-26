use anyhow::{Context, Result};
use ccch::backend::Backend;
use ccch::config::Config;
use ccch::creds::read_key_pair;
use ccch::metrics::Metrics;
use ccch::readlog::ReadLog;
use ccch::server::Edge;
use ccch::spool::Spool;
use ccch::store::Store;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "ccch",
    version,
    about = "The cache edge: hot copies of one S3 store, one eviction play for every cache level"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the edge: the S3 endpoint, the uploader, the play and the read reports.
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    /// One run of the store sweeper (a singleton: a timer or a CronJob).
    Sweep {
        #[arg(long)]
        config: PathBuf,
        /// Decide and report, delete nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// One round of the play on this edge's disk.
    Play {
        #[arg(long)]
        config: PathBuf,
    },
    /// Fill the edge from a directory holding one bucket as files (versitygw's posix layout).
    SeedDir {
        #[arg(long)]
        config: PathBuf,
        /// The client bucket name (from the configuration) the objects belong to.
        #[arg(long)]
        bucket: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        newer_than_days: Option<i64>,
        /// Do nothing when this file exists; create it after a successful seed (a one-off Job).
        #[arg(long)]
        once_marker: Option<PathBuf>,
    },
    /// Fill the edge from another S3 endpoint.
    SeedS3 {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        bucket: String,
        #[arg(long)]
        endpoint: String,
        #[arg(long, default_value = "us-east-1")]
        region: String,
        #[arg(long)]
        src_bucket: String,
        /// AWS shared-credentials file for the source.
        #[arg(long)]
        credentials_file: PathBuf,
        #[arg(long, default_value = "")]
        prefix: String,
        /// Extra trusted root certificates (PEM) for the source endpoint.
        #[arg(long)]
        ca_file: Option<PathBuf>,
        #[arg(long)]
        newer_than_days: Option<i64>,
        /// Do nothing when this file exists; create it after a successful seed (a one-off Job).
        #[arg(long)]
        once_marker: Option<PathBuf>,
        /// Objects fetched at once.
        #[arg(long, default_value_t = 16)]
        concurrency: usize,
    },
    /// Load and check a configuration, then exit.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
}

fn init_tracing() {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

struct Parts {
    cfg: Arc<Config>,
    store: Store,
    backend: Backend,
    metrics: Arc<Metrics>,
    spool: Arc<Spool>,
}

fn parts(config: &std::path::Path) -> Result<Parts> {
    let cfg = Arc::new(Config::load(config)?);
    let store = Store::open_root(&cfg.store_dir)?;
    let backend = Backend::from_config(&cfg.backend)?;
    let metrics = Arc::new(Metrics::new(cfg.metrics_file.clone()));
    let spool = Arc::new(Spool::open(&cfg.spool_dir, &store)?);
    Ok(Parts {
        cfg,
        store,
        backend,
        metrics,
        spool,
    })
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("installing SIGTERM handler");
    tokio::select! {
        _ = ctrl_c => {}
        _ = term.recv() => {}
    }
}

async fn serve(config: PathBuf) -> Result<()> {
    let p = parts(&config)?;
    let reads = Arc::new(ReadLog::open(&p.cfg.edge_id, &p.cfg.spool_dir)?);
    let edge = Arc::new(Edge::new(
        p.cfg.clone(),
        p.store.clone(),
        p.backend.clone(),
        p.spool.clone(),
        reads.clone(),
        p.metrics.clone(),
    )?);
    if p.cfg.uploads.enabled {
        tokio::spawn(p.spool.clone().run(
            p.store.clone(),
            p.backend.clone(),
            p.cfg.uploads.clone(),
            p.metrics.clone(),
        ));
    }
    tokio::spawn(ccch::play::run(
        p.cfg.clone(),
        p.store.clone(),
        p.spool.clone(),
        p.metrics.clone(),
    ));
    {
        let (reads, backend) = (reads.clone(), p.backend.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(600)).await;
                if let Err(e) = reads.ship(&backend).await {
                    tracing::warn!("shipping read reports failed: {e:#}");
                }
            }
        });
    }
    {
        let metrics = p.metrics.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                metrics.write();
            }
        });
    }
    let server = tokio::spawn(ccch::server::serve(edge));
    tokio::select! {
        r = server => { r??; }
        _ = shutdown_signal() => { tracing::info!("stopping"); }
    }
    reads.flush()?;
    p.metrics.write();
    Ok(())
}

/// Creates the once-marker of a seed run.
fn mark(marker: Option<&std::path::Path>) -> Result<()> {
    if let Some(m) = marker {
        std::fs::write(m, format!("{}\n", ccch::now_unix()))
            .with_context(|| format!("writing {}", m.display()))?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    match Cli::parse().cmd {
        Cmd::Serve { config } => serve(config).await,
        Cmd::Sweep { config, dry_run } => {
            let cfg = Config::load(&config)?;
            let backend = Backend::from_config(&cfg.backend)?;
            let metrics = Metrics::new(cfg.metrics_file.clone());
            let r = ccch::sweep::run(&cfg, &backend, dry_run, &metrics).await?;
            println!(
                "usage {} others {} budget {} evicted {} objects / {} bytes{}{}{}",
                r.usage,
                r.others,
                r.budget,
                r.evicted_objects,
                r.evicted_bytes,
                if r.dry_run { " (dry run)" } else { "" },
                if r.allowance_alert {
                    " ALERT: the allowance leaves less than the floor"
                } else {
                    ""
                },
                if r.stale_edges.is_empty() {
                    String::new()
                } else {
                    format!(" late reports: {}", r.stale_edges.join(","))
                },
            );
            Ok(())
        }
        Cmd::Play { config } => {
            let p = parts(&config)?;
            let freed = ccch::play::round(&p.cfg, &p.store, &p.spool, &p.metrics)?;
            p.metrics.write();
            println!("evicted {freed} bytes");
            Ok(())
        }
        Cmd::SeedDir {
            config,
            bucket,
            dir,
            newer_than_days,
            once_marker,
        } => {
            if once_marker.as_ref().is_some_and(|m| m.exists()) {
                println!("already seeded");
                return Ok(());
            }
            // No store key needed: seeding only fills the edge's disk and queues uploads.
            let cfg = Config::load(&config)?;
            let store = Store::open_root(&cfg.store_dir)?;
            let spool = Spool::open(&cfg.spool_dir, &store)?;
            let r = tokio::task::spawn_blocking(move || {
                ccch::seed::from_dir(&cfg, &store, &spool, &bucket, &dir, newer_than_days)
            })
            .await??;
            println!(
                "seeded {} objects / {} bytes, {} already present",
                r.objects, r.bytes, r.skipped
            );
            mark(once_marker.as_deref())
        }
        Cmd::SeedS3 {
            config,
            bucket,
            endpoint,
            region,
            src_bucket,
            credentials_file,
            prefix,
            ca_file,
            newer_than_days,
            once_marker,
            concurrency,
        } => {
            if once_marker.as_ref().is_some_and(|m| m.exists()) {
                println!("already seeded");
                return Ok(());
            }
            let p = parts(&config)?;
            let kp = read_key_pair(&credentials_file)?;
            let src = Backend::with_ca(&endpoint, &region, &src_bucket, kp, ca_file.as_deref())
                .context("source endpoint")?;
            let r = ccch::seed::from_s3(
                &p.cfg,
                &p.store,
                &p.spool,
                &bucket,
                &src,
                &prefix,
                newer_than_days,
                concurrency,
            )
            .await?;
            println!(
                "seeded {} objects / {} bytes, {} already present",
                r.objects, r.bytes, r.skipped
            );
            mark(once_marker.as_deref())
        }
        Cmd::CheckConfig { config } => {
            let cfg = Config::load(&config)?;
            for c in &cfg.credentials {
                read_key_pair(&c.file)?;
            }
            println!(
                "ok: edge {} with {} bucket(s), {} credential(s)",
                cfg.edge_id,
                cfg.buckets.len(),
                cfg.credentials.len()
            );
            Ok(())
        }
    }
}

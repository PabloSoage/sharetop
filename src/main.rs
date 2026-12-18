//! sharetop: who is using how much of a shared Linux server, in one web page.
//!
//! Every few seconds a sample (system, containers, processes, GPUs, status files) is pushed live to the browser; every
//! 10 seconds a point goes into an in-memory history; every few hours the disk is broken down by owner.
//!
//! ```text
//! sharetop                                   # 127.0.0.1:8099, config in /etc/sharetop/sharetop.toml
//! sharetop --bind 0.0.0.0:8099               # also from the networks in [access], with its password if set
//! sharetop hash < password-file              # argon2 hash for [access] password_hash
//! ```
//!
//! It is meant to run in a container with `--pid=host`, `--network host` and the host's homes under `/host` (README).

mod access;
mod collect;
mod config;
mod disk;

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::header;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::sync::{watch, RwLock};
use tokio_stream::wrappers::WatchStream;
use tokio_stream::{Stream, StreamExt};

use crate::collect::{Collector, Snapshot};
use crate::config::ConfigFile;
use crate::disk::DiskReport;

const HISTORY_EVERY: u64 = 10;

#[derive(Serialize, Clone)]
struct Point {
    ts: u64,
    cpu: f32,
    mem: f32,
    swap: f32,
    psi: f32,
    gpu: f32,
    gpu_mem: f32,
    rx: f32,
    tx: f32,
    /// (owner, GiB of memory, cores)
    owners: Vec<(String, f32, f32)>,
}

impl Point {
    fn of(s: &Snapshot) -> Point {
        let n = s.gpus.len().max(1) as f32;
        Point {
            ts: s.ts,
            cpu: s.host.cpu_pct as f32,
            mem: (s.host.mem_total - s.host.mem_avail) as f32,
            swap: s.host.swap_used as f32,
            psi: s.host.psi_some10 as f32,
            gpu: s.gpus.iter().map(|g| g.util as f32).sum::<f32>() / n,
            gpu_mem: s.gpus.iter().map(|g| g.mem_used as f32).sum(),
            rx: s.host.net_rx as f32,
            tx: s.host.net_tx as f32,
            owners: s
                .owners
                .iter()
                .map(|o| (o.key.clone(), o.mem as f32, (o.cpu / 100.0) as f32))
                .collect(),
        }
    }
}

struct App {
    snap: watch::Receiver<Arc<Snapshot>>,
    history: RwLock<VecDeque<Point>>,
    disk: RwLock<Option<DiskReport>>,
}

struct Args {
    bind: SocketAddr,
    config: PathBuf,
    host_root: PathBuf,
    sample_secs: u64,
    history_hours: u64,
    disk_hours: u64,
}

const USAGE: &str = "\
sharetop: a tiny web monitor for shared Linux servers

USAGE: sharetop [OPTIONS]

  --bind ADDR:PORT       where to listen (default 127.0.0.1:8099)
  --config FILE          configuration (default /etc/sharetop/sharetop.toml; optional)
  --host-root DIR        where the host's /home and /etc/passwd are mounted (default /host; / outside a container)
  --sample-secs N        live sampling period (default 2)
  --history-hours N      in-memory history (default 24)
  --disk-hours N         disk breakdown period (default 6)
  -h, --help             this help

  sharetop hash          read a password on stdin and print its hash for [access] password_hash";

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        bind: "127.0.0.1:8099".parse().expect("valid default address"),
        config: "/etc/sharetop/sharetop.toml".into(),
        host_root: "/host".into(),
        sample_secs: 2,
        history_hours: 24,
        disk_hours: 6,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "-h" || flag == "--help" {
            println!("{USAGE}");
            std::process::exit(0);
        }
        let val = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let num = |v: &str| {
            v.parse::<u64>()
                .map_err(|_| format!("{flag}: not a number: {v}"))
        };
        match flag.as_str() {
            "--bind" => {
                a.bind = val
                    .parse()
                    .map_err(|_| format!("--bind: not an address:port: {val}"))?
            }
            "--config" => a.config = val.into(),
            "--host-root" => a.host_root = val.into(),
            "--sample-secs" => a.sample_secs = num(&val)?.max(1),
            "--history-hours" => a.history_hours = num(&val)?.max(1),
            "--disk-hours" => a.disk_hours = num(&val)?.max(1),
            other => return Err(format!("unknown option {other} (see --help)")),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("hash") {
        println!("{}", access::hash_from_stdin()?);
        return Ok(());
    }
    let a = parse_args().map_err(|e| anyhow::anyhow!(e))?;
    let cfg = ConfigFile::new(a.config.clone());
    let acc = Arc::new(access::Access::new(&cfg.config.access)?);
    let mut col = Collector::new(cfg, a.host_root.clone());
    let first = col.sample().await;
    let (tx, rx) = watch::channel(Arc::new(first));
    let app = Arc::new(App {
        snap: rx,
        history: RwLock::new(VecDeque::new()),
        disk: RwLock::new(None),
    });

    let max_points = (a.history_hours * 3600 / HISTORY_EVERY) as usize;
    let every = (HISTORY_EVERY / a.sample_secs).max(1);
    let sampler = app.clone();
    let period = Duration::from_secs(a.sample_secs);
    tokio::spawn(async move {
        let mut n: u64 = 0;
        loop {
            tokio::time::sleep(period).await;
            let s = col.sample().await;
            n += 1;
            if n.is_multiple_of(every) {
                let mut h = sampler.history.write().await;
                h.push_back(Point::of(&s));
                while h.len() > max_points {
                    h.pop_front();
                }
            }
            let _ = tx.send(Arc::new(s));
        }
    });

    let disker = app.clone();
    let (config, host_root, hours) = (a.config.clone(), a.host_root.clone(), a.disk_hours);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let cfg = ConfigFile::new(config.clone()).config;
            let r = disk::report(&cfg, &host_root).await;
            *disker.disk.write().await = Some(r);
            tokio::time::sleep(Duration::from_secs(hours * 3600)).await;
        }
    });

    let router = Router::new()
        .route("/", get(index))
        .route("/api/now", get(now))
        .route("/api/stream", get(stream))
        .route("/api/history", get(history))
        .route("/api/disk", get(disk_report))
        .with_state(app)
        .layer(axum::middleware::from_fn_with_state(
            acc.clone(),
            access::guard,
        ));
    let listener = tokio::net::TcpListener::bind(a.bind).await?;
    eprintln!(
        "sharetop listening on http://{} (access: {})",
        a.bind,
        acc.describe()
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn index() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(include_str!("../web/index.html")),
    )
}

async fn now(State(app): State<Arc<App>>) -> Json<Snapshot> {
    Json((**app.snap.borrow()).clone())
}

async fn stream(State(app): State<Arc<App>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let s = WatchStream::new(app.snap.clone())
        .map(|snap| Ok(Event::default().data(serde_json::to_string(&*snap).unwrap_or_default())));
    Sse::new(s).keep_alive(KeepAlive::default())
}

async fn history(State(app): State<Arc<App>>) -> Json<Vec<Point>> {
    Json(app.history.read().await.iter().cloned().collect())
}

async fn disk_report(State(app): State<Arc<App>>) -> Json<Option<DiskReport>> {
    Json(app.disk.read().await.clone())
}

//! Disk usage by owner and folder. Walking a whole disk is expensive, so it runs apart from the live sampling, every few
//! hours and at the lowest CPU and I/O priority.

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;

use crate::collect::{docker_containers, docker_get, now_secs, statvfs, GIB};
use crate::config::Config;

#[derive(Serialize, Clone, Default)]
pub struct DirUse {
    pub path: String,
    pub owner: String,
    pub size: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct OwnerDisk {
    pub key: String,
    pub name: String,
    pub files: f64,
    pub volumes: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct DiskReport {
    pub at: u64,
    pub secs: f64,
    pub total: f64,
    pub used: f64,
    pub owners: Vec<OwnerDisk>,
    pub dirs: Vec<DirUse>,
    pub images: f64,
    pub build_cache: f64,
    pub volumes: f64,
    pub containers_rw: f64,
    pub swap: f64,
}

async fn du(path: &Path) -> f64 {
    let out = tokio::process::Command::new("nice")
        .args(["-n", "19", "ionice", "-c3", "du", "-sxk"])
        .arg(path)
        .output()
        .await;
    out.ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
        })
        .map_or(0.0, |k| k * 1024.0 / GIB)
}

pub async fn report(cfg: &Config, host_root: &Path) -> DiskReport {
    let started = std::time::Instant::now();
    let home_host = cfg.home.trim_end_matches('/').to_string();
    let home = host_root.join(home_host.trim_start_matches('/'));
    let (total, used) = statvfs(&home);
    let mut r = DiskReport {
        at: now_secs(),
        total: total / GIB,
        used: used / GIB,
        ..Default::default()
    };

    // Every home, and inside shared accounts every first-level folder
    let mut dirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&home) {
        for e in rd.flatten() {
            let account = e.file_name().to_string_lossy().to_string();
            if e.file_type().map_or(true, |t| !t.is_dir()) || account == "lost+found" {
                continue;
            }
            if cfg.is_shared(&account) {
                let Ok(rd2) = std::fs::read_dir(e.path()) else {
                    continue;
                };
                for e2 in rd2.flatten() {
                    if e2.file_type().map_or(true, |t| t.is_symlink()) {
                        continue;
                    }
                    let folder = e2.file_name().to_string_lossy().to_string();
                    let size = du(&e2.path()).await;
                    let owner = cfg.shared_folder(&account, &folder);
                    dirs.push(DirUse {
                        path: format!("{home_host}/{account}/{folder}"),
                        owner,
                        size,
                    });
                }
            } else {
                let size = du(&e.path()).await;
                dirs.push(DirUse {
                    path: format!("{home_host}/{account}"),
                    owner: account.clone(),
                    size,
                });
            }
        }
    }

    // Docker: volumes with their owner (through the compose project), images, build cache and container layers
    let mut project_owner: HashMap<String, String> = HashMap::new();
    if let Ok(cs) = docker_containers().await {
        for c in cs {
            if let Some(p) = c.labels.get("com.docker.compose.project") {
                project_owner
                    .entry(p.clone())
                    .or_insert_with(|| cfg.container_owner(&c.labels, &c.name));
            }
        }
    }
    let mut vol_owner: HashMap<String, f64> = HashMap::new();
    if let Ok(df) = docker_get("/system/df").await {
        let sum = |key: &str, field: &str| {
            df[key].as_array().map_or(0.0, |a| {
                a.iter()
                    .map(|x| x[field].as_f64().unwrap_or(0.0).max(0.0))
                    .sum::<f64>()
            })
        };
        r.images = df["LayersSize"].as_f64().unwrap_or(0.0) / GIB;
        r.build_cache = sum("BuildCache", "Size") / GIB;
        r.containers_rw = sum("Containers", "SizeRw") / GIB;
        for v in df["Volumes"].as_array().cloned().unwrap_or_default() {
            let size = v["UsageData"]["Size"].as_f64().unwrap_or(0.0).max(0.0) / GIB;
            r.volumes += size;
            let owner = match v["Labels"]["com.docker.compose.project"].as_str() {
                Some(p) => cfg
                    .projects
                    .get(p)
                    .or_else(|| project_owner.get(p))
                    .cloned()
                    .unwrap_or_else(|| "?".into()),
                None => "unlabelled volumes".into(),
            };
            *vol_owner.entry(owner).or_default() += size;
        }
    }
    r.swap = std::fs::read_to_string("/proc/swaps")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(2)?.parse::<f64>().ok())
        .sum::<f64>()
        * 1024.0
        / GIB;

    let mut by: HashMap<String, OwnerDisk> = HashMap::new();
    for d in &dirs {
        by.entry(d.owner.clone())
            .or_insert_with(|| OwnerDisk {
                key: d.owner.clone(),
                ..Default::default()
            })
            .files += d.size;
    }
    for (k, size) in vol_owner {
        by.entry(k.clone())
            .or_insert_with(|| OwnerDisk {
                key: k,
                ..Default::default()
            })
            .volumes += size;
    }
    let mut owners: Vec<OwnerDisk> = by
        .into_values()
        .map(|mut o| {
            o.name = cfg.display(&o.key);
            o
        })
        .collect();
    owners.sort_by(|a, b| (b.files + b.volumes).total_cmp(&(a.files + a.volumes)));
    r.owners = owners;
    dirs.sort_by(|a, b| b.size.total_cmp(&a.size));
    dirs.truncate(60);
    r.dirs = dirs;
    r.secs = started.elapsed().as_secs_f64();
    r
}

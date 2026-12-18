//! One sample of the machine: system totals, containers, processes, GPUs and status files.
//!
//! Everything comes from `/proc`, the cgroup v2 tree and the Docker socket (names and labels only). Process command
//! lines and environments are never read: they may hold secrets.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::Nvml;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::{is_testcontainers, read_users, ConfigFile, SYSTEM, UNKNOWN};

pub const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const TICKS: f64 = 100.0;
const DOCKER_SOCKET: &str = "/var/run/docker.sock";

#[derive(Serialize, Clone, Default)]
pub struct Host {
    pub hostname: String,
    pub ncpu: usize,
    pub cpu_pct: f64,
    pub load: [f64; 3],
    pub mem_total: f64,
    pub mem_avail: f64,
    pub mem_anon: f64,
    pub mem_cache: f64,
    pub swap_total: f64,
    pub swap_used: f64,
    pub psi_some10: f64,
    pub psi_some60: f64,
    pub psi_full10: f64,
    pub net_rx: f64,
    pub net_tx: f64,
    pub disk_total: f64,
    pub disk_used: f64,
    pub disk_read: f64,
    pub disk_write: f64,
    pub uptime: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct GpuProc {
    pub pid: u32,
    pub mem: f64,
    pub owner: String,
    pub what: String,
}

#[derive(Serialize, Clone, Default)]
pub struct Gpu {
    pub index: u32,
    pub name: String,
    pub util: u32,
    pub mem_used: f64,
    pub mem_total: f64,
    pub temp: u32,
    pub power: f64,
    pub fan: u32,
    pub procs: Vec<GpuProc>,
}

#[derive(Serialize, Clone, Default)]
pub struct OwnerUse {
    pub key: String,
    pub name: String,
    pub mem: f64,
    pub swap: f64,
    /// In cores (100 = one full core).
    pub cpu: f64,
    pub gpu_mem: f64,
    pub containers: usize,
    pub procs: usize,
}

#[derive(Serialize, Clone, Default)]
pub struct Ctr {
    pub name: String,
    pub image: String,
    pub mem: f64,
    pub swap: f64,
    pub cpu: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct Env {
    pub name: String,
    pub kind: String,
    pub owner: String,
    pub owner_name: String,
    pub running: usize,
    pub stopped: usize,
    pub mem: f64,
    pub swap: f64,
    pub cpu: f64,
    pub created: i64,
    pub containers: Vec<Ctr>,
}

#[derive(Serialize, Clone, Default)]
pub struct Proc {
    pub pid: i32,
    pub user: String,
    pub owner: String,
    pub comm: String,
    pub state: String,
    pub cpu: f64,
    pub mem: f64,
    pub swap: f64,
    pub ctr: String,
    pub elapsed: f64,
}

#[derive(Serialize, Clone, Default)]
pub struct Status {
    pub title: String,
    pub text: String,
}

#[derive(Serialize, Clone, Default)]
pub struct Snapshot {
    pub ts: u64,
    pub host: Host,
    pub gpus: Vec<Gpu>,
    pub owners: Vec<OwnerUse>,
    pub envs: Vec<Env>,
    pub procs: Vec<Proc>,
    pub status: Vec<Status>,
    pub alerts: Vec<String>,
    pub names: HashMap<String, String>,
}

#[derive(Clone)]
pub struct DockerCtr {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub created: i64,
    pub labels: HashMap<String, String>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// GET on the Docker API through its socket. HTTP/1.0, so the answer is not chunked and the connection closes.
pub async fn docker_get(path: &str) -> Result<Value> {
    let mut s = tokio::net::UnixStream::connect(DOCKER_SOCKET)
        .await
        .context("Docker socket")?;
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: docker\r\n\r\n").as_bytes())
        .await?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await?;
    let start = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("Docker answered without a body"))?;
    Ok(serde_json::from_slice(&buf[start + 4..])?)
}

pub async fn docker_containers() -> Result<Vec<DockerCtr>> {
    let v = docker_get("/containers/json?all=1").await?;
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("Docker did not return a list"))?;
    Ok(arr
        .iter()
        .map(|c| DockerCtr {
            id: c["Id"].as_str().unwrap_or_default().to_string(),
            name: c["Names"][0]
                .as_str()
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_string(),
            image: c["Image"].as_str().unwrap_or_default().to_string(),
            state: c["State"].as_str().unwrap_or_default().to_string(),
            created: c["Created"].as_i64().unwrap_or(0),
            labels: c["Labels"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect())
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// `Key: value kB` lines (meminfo, status) into bytes.
pub fn kv_kb(text: &str) -> HashMap<String, f64> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((
                k.trim().to_string(),
                v.split_whitespace().next()?.parse::<f64>().ok()? * 1024.0,
            ))
        })
        .collect()
}

/// Container id from a process's cgroup file, for both the systemd and the cgroupfs Docker drivers.
pub fn container_id(cgroup: &str) -> Option<String> {
    for marker in ["docker-", "/docker/"] {
        if let Some(i) = cgroup.find(marker) {
            let start = i + marker.len();
            if let Some(id) = cgroup.get(start..start + 64) {
                if id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

/// A field of /proc/pressure/*: `psi(text, "some", "avg10")`.
pub fn psi(text: &str, kind: &str, field: &str) -> f64 {
    text.lines()
        .find(|l| l.starts_with(kind))
        .and_then(|l| {
            l.split_whitespace()
                .find_map(|f| f.strip_prefix(field)?.strip_prefix('=')?.parse().ok())
        })
        .unwrap_or(0.0)
}

/// (total, used) bytes of the filesystem holding `path`.
pub fn statvfs(path: &Path) -> (f64, f64) {
    let Ok(c) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return (0.0, 0.0);
    };
    // SAFETY: statvfs only writes into the zeroed struct we own, and `c` is a valid NUL-terminated string.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return (0.0, 0.0);
    }
    let total = s.f_blocks as f64 * s.f_frsize as f64;
    let free = s.f_bfree as f64 * s.f_frsize as f64;
    (total, total - free)
}

fn cgroup_dir(id: &str) -> PathBuf {
    let systemd = PathBuf::from(format!("/sys/fs/cgroup/system.slice/docker-{id}.scope"));
    if systemd.is_dir() {
        systemd
    } else {
        PathBuf::from(format!("/sys/fs/cgroup/docker/{id}"))
    }
}

fn whole_disks() -> HashSet<String> {
    std::fs::read_dir("/sys/block")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| {
                    !["loop", "ram", "zram", "dm-", "md", "sr"]
                        .iter()
                        .any(|p| n.starts_with(p))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub struct Collector {
    pub cfg: ConfigFile,
    host_root: PathBuf,
    users: HashMap<u32, String>,
    nvml: Option<Nvml>,
    ncpu: usize,
    disks: HashSet<String>,
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(u64, u64, Instant)>,
    prev_io: Option<(u64, u64, Instant)>,
    prev_proc: HashMap<i32, u64>,
    prev_cg: HashMap<String, u64>,
    prev_at: Instant,
    docker: Vec<DockerCtr>,
    docker_at: Option<Instant>,
    docker_failing: bool,
    reload_at: Instant,
}

impl Collector {
    pub fn new(cfg: ConfigFile, host_root: PathBuf) -> Self {
        let users = read_users(&host_root.join("etc/passwd"));
        let nvml = match Nvml::init() {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("sharetop: no GPU data (NVML): {e}");
                None
            }
        };
        let ncpu = read("/proc/stat")
            .lines()
            .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
            .count()
            .max(1);
        Collector {
            cfg,
            host_root,
            users,
            nvml,
            ncpu,
            disks: whole_disks(),
            prev_cpu: None,
            prev_net: None,
            prev_io: None,
            prev_proc: HashMap::new(),
            prev_cg: HashMap::new(),
            prev_at: Instant::now(),
            docker: Vec::new(),
            docker_at: None,
            docker_failing: false,
            reload_at: Instant::now(),
        }
    }

    fn host(&mut self) -> Host {
        let mut h = Host {
            ncpu: self.ncpu,
            ..Default::default()
        };
        h.hostname = read(self.host_root.join("etc/hostname")).trim().to_string();
        if h.hostname.is_empty() {
            h.hostname = read("/proc/sys/kernel/hostname").trim().to_string();
        }
        if let Some(l) = read("/proc/stat").lines().next() {
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .filter_map(|x| x.parse().ok())
                .collect();
            let total: u64 = v.iter().take(8).sum();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            if let Some((pt, pi)) = self.prev_cpu {
                let dt = total.saturating_sub(pt) as f64;
                if dt > 0.0 {
                    h.cpu_pct = 100.0 * (1.0 - idle.saturating_sub(pi) as f64 / dt);
                }
            }
            self.prev_cpu = Some((total, idle));
        }
        let la: Vec<f64> = read("/proc/loadavg")
            .split_whitespace()
            .take(3)
            .filter_map(|x| x.parse().ok())
            .collect();
        if la.len() == 3 {
            h.load = [la[0], la[1], la[2]];
        }
        let m = kv_kb(&read("/proc/meminfo"));
        let g = |k: &str| m.get(k).copied().unwrap_or(0.0) / GIB;
        h.mem_total = g("MemTotal");
        h.mem_avail = g("MemAvailable");
        h.mem_anon = g("AnonPages");
        h.mem_cache = g("Cached") + g("Buffers");
        h.swap_total = g("SwapTotal");
        h.swap_used = g("SwapTotal") - g("SwapFree");
        let p = read("/proc/pressure/memory");
        h.psi_some10 = psi(&p, "some", "avg10");
        h.psi_some60 = psi(&p, "some", "avg60");
        h.psi_full10 = psi(&p, "full", "avg10");
        let (mut rx, mut tx) = (0u64, 0u64);
        for l in read("/proc/net/dev").lines().skip(2) {
            let Some((ifc, rest)) = l.split_once(':') else {
                continue;
            };
            let ifc = ifc.trim();
            if [
                "lo", "docker", "br-", "veth", "virbr", "cni", "flannel", "kube",
            ]
            .iter()
            .any(|p| ifc.starts_with(p))
            {
                continue;
            }
            let f: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            rx += f.first().copied().unwrap_or(0);
            tx += f.get(8).copied().unwrap_or(0);
        }
        let now = Instant::now();
        if let Some((prx, ptx, at)) = self.prev_net {
            let dt = now.duration_since(at).as_secs_f64().max(0.001);
            h.net_rx = rx.saturating_sub(prx) as f64 / dt;
            h.net_tx = tx.saturating_sub(ptx) as f64 / dt;
        }
        self.prev_net = Some((rx, tx, now));
        let (mut rd, mut wr) = (0u64, 0u64);
        for l in read("/proc/diskstats").lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.get(2).is_some_and(|n| self.disks.contains(*n)) {
                rd += f.get(5).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * 512;
                wr += f.get(9).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) * 512;
            }
        }
        if let Some((prd, pwr, at)) = self.prev_io {
            let dt = now.duration_since(at).as_secs_f64().max(0.001);
            h.disk_read = rd.saturating_sub(prd) as f64 / dt;
            h.disk_write = wr.saturating_sub(pwr) as f64 / dt;
        }
        self.prev_io = Some((rd, wr, now));
        let (total, used) = statvfs(&self.host_path(&self.cfg.config.home));
        h.disk_total = total / GIB;
        h.disk_used = used / GIB;
        h.uptime = read("/proc/uptime")
            .split_whitespace()
            .next()
            .and_then(|x| x.parse().ok())
            .unwrap_or(0.0);
        h
    }

    /// A host path as sharetop sees it (under `--host-root`).
    pub fn host_path(&self, p: &str) -> PathBuf {
        self.host_root.join(p.trim_start_matches('/'))
    }

    fn status_files(&self) -> Vec<Status> {
        self.cfg
            .config
            .status_files
            .iter()
            .map(|f| {
                let raw: String = read(self.host_path(&f.path)).chars().take(8000).collect();
                let text = serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|v| serde_json::to_string_pretty(&v).ok())
                    .unwrap_or(raw);
                Status {
                    title: f.title.clone(),
                    text,
                }
            })
            .collect()
    }

    pub async fn sample(&mut self) -> Snapshot {
        let now = Instant::now();
        let dt = now.duration_since(self.prev_at).as_secs_f64().max(0.001);
        self.prev_at = now;
        if now.duration_since(self.reload_at).as_secs() >= 30 {
            self.cfg.reload();
            self.users = read_users(&self.host_root.join("etc/passwd"));
            self.reload_at = now;
        }
        let host = self.host();
        if self
            .docker_at
            .is_none_or(|t| now.duration_since(t).as_secs() >= 10)
        {
            // Without Docker everything else still works: say it once, not every 10 seconds
            match docker_containers().await {
                Ok(d) => {
                    self.docker = d;
                    self.docker_failing = false;
                }
                Err(e) => {
                    if !self.docker_failing {
                        eprintln!("sharetop: no container data (Docker): {e:#}");
                    }
                    self.docker_failing = true;
                    self.docker.clear();
                }
            }
            self.docker_at = Some(now);
        }
        let cfg = self.cfg.config.clone();

        // Containers: memory, swap and CPU from their cgroup
        let mut ctr_owner: HashMap<String, String> = HashMap::new();
        let mut ctr_name: HashMap<String, String> = HashMap::new();
        let mut envs: HashMap<String, Env> = HashMap::new();
        let mut owners: HashMap<String, OwnerUse> = HashMap::new();
        let mut cg_seen = HashSet::new();
        for c in &self.docker {
            let owner = cfg.container_owner(&c.labels, &c.name);
            ctr_owner.insert(c.id.clone(), owner.clone());
            ctr_name.insert(c.id.clone(), c.name.clone());
            let (env_name, kind) = if let Some(p) = c.labels.get("com.docker.compose.project") {
                (p.clone(), "compose")
            } else if is_testcontainers(&c.labels) {
                ("Testcontainers".to_string(), "testcontainers")
            } else if let Some(k) = c.labels.get("io.x-k8s.kind.cluster") {
                (format!("kind {k}"), "kind")
            } else {
                (c.name.clone(), "container")
            };
            let e = envs.entry(env_name.clone()).or_insert_with(|| Env {
                name: env_name.clone(),
                kind: kind.to_string(),
                owner: owner.clone(),
                owner_name: cfg.display(&owner),
                created: c.created,
                ..Default::default()
            });
            e.created = e.created.min(c.created);
            if c.state != "running" {
                e.stopped += 1;
                continue;
            }
            e.running += 1;
            let dir = cgroup_dir(&c.id);
            let stat = read(dir.join("memory.stat"));
            let mem = stat
                .lines()
                .find_map(|l| {
                    l.strip_prefix("anon ")
                        .and_then(|v| v.trim().parse::<f64>().ok())
                })
                .unwrap_or(0.0)
                / GIB;
            let swap = read(dir.join("memory.swap.current"))
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0)
                / GIB;
            let usage = read(dir.join("cpu.stat"))
                .lines()
                .find_map(|l| {
                    l.strip_prefix("usage_usec ")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                })
                .unwrap_or(0);
            let cpu = self
                .prev_cg
                .get(&c.id)
                .map_or(0.0, |p| usage.saturating_sub(*p) as f64 / 1e6 / dt * 100.0);
            self.prev_cg.insert(c.id.clone(), usage);
            cg_seen.insert(c.id.clone());
            e.mem += mem;
            e.swap += swap;
            e.cpu += cpu;
            e.containers.push(Ctr {
                name: c.name.clone(),
                image: c.image.clone(),
                mem,
                swap,
                cpu,
            });
            let o = owners.entry(owner.clone()).or_insert_with(|| OwnerUse {
                key: owner.clone(),
                ..Default::default()
            });
            o.mem += mem;
            o.swap += swap;
            o.cpu += cpu;
            o.containers += 1;
        }
        self.prev_cg.retain(|k, _| cg_seen.contains(k));

        // Processes. Those inside containers are already counted through their cgroup; here they only feed the table.
        let uptime = host.uptime;
        let mut procs = Vec::new();
        let mut pid_owner: HashMap<u32, (String, String)> = HashMap::new();
        let mut seen = HashSet::new();
        if let Ok(rd) = std::fs::read_dir("/proc") {
            for ent in rd.flatten() {
                let Ok(pid) = ent.file_name().to_string_lossy().parse::<i32>() else {
                    continue;
                };
                let stat = read(format!("/proc/{pid}/stat"));
                let (Some(a), Some(b)) = (stat.find('('), stat.rfind(')')) else {
                    continue;
                };
                let comm = stat[a + 1..b].to_string();
                let rest: Vec<&str> = stat[b + 1..].split_whitespace().collect();
                let state = rest.first().copied().unwrap_or("?").to_string();
                let field = |i: usize| rest.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                let ticks = field(11) + field(12);
                let start = field(19) as f64 / TICKS;
                let cpu = self.prev_proc.get(&pid).map_or(0.0, |p| {
                    ticks.saturating_sub(*p) as f64 / TICKS / dt * 100.0
                });
                self.prev_proc.insert(pid, ticks);
                seen.insert(pid);
                let status = read(format!("/proc/{pid}/status"));
                let st = kv_kb(&status);
                let uid: u32 = status
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("Uid:")
                            .and_then(|v| v.split_whitespace().next()?.parse().ok())
                    })
                    .unwrap_or(0);
                let mem = st.get("RssAnon").copied().unwrap_or(0.0) / GIB;
                let swap = st.get("VmSwap").copied().unwrap_or(0.0) / GIB;
                let cid = container_id(&read(format!("/proc/{pid}/cgroup")));
                let user = self
                    .users
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| uid.to_string());
                let (owner, ctr) = if let Some(id) = &cid {
                    (
                        ctr_owner.get(id).cloned().unwrap_or_else(|| UNKNOWN.into()),
                        ctr_name
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| id[..12].to_string()),
                    )
                } else if cfg.is_shared(&user) {
                    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
                    let owner = cwd
                        .and_then(|p| cfg.owner_of_path(&p.to_string_lossy()))
                        .unwrap_or_else(|| user.clone());
                    (owner, String::new())
                } else if uid >= cfg.uid_min && uid != 65534 {
                    (user.clone(), String::new())
                } else {
                    (SYSTEM.to_string(), String::new())
                };
                pid_owner.insert(
                    pid as u32,
                    (
                        owner.clone(),
                        if ctr.is_empty() {
                            comm.clone()
                        } else {
                            ctr.clone()
                        },
                    ),
                );
                if cid.is_none() && (mem > 0.0 || swap > 0.0 || cpu > 0.0) {
                    let o = owners.entry(owner.clone()).or_insert_with(|| OwnerUse {
                        key: owner.clone(),
                        ..Default::default()
                    });
                    o.mem += mem;
                    o.swap += swap;
                    o.cpu += cpu;
                    o.procs += 1;
                }
                if cpu > 0.5 || mem > 0.05 || swap > 0.05 {
                    procs.push(Proc {
                        pid,
                        user,
                        owner,
                        comm,
                        state,
                        cpu,
                        mem,
                        swap,
                        ctr,
                        elapsed: (uptime - start).max(0.0),
                    });
                }
            }
        }
        self.prev_proc.retain(|k, _| seen.contains(k));
        procs.sort_by(|a, b| (b.cpu + b.mem * 10.0).total_cmp(&(a.cpu + a.mem * 10.0)));
        procs.truncate(100);

        let gpus = self.gpus(&pid_owner);
        for p in gpus.iter().flat_map(|g| &g.procs) {
            let o = owners.entry(p.owner.clone()).or_insert_with(|| OwnerUse {
                key: p.owner.clone(),
                ..Default::default()
            });
            o.gpu_mem += p.mem;
        }

        let a = &cfg.alerts;
        let mut alerts = Vec::new();
        if host.psi_some10 > a.memory_pressure_pct {
            alerts.push(format!(
                "Memory pressure: tasks waited for memory {:.0} % of the last 10 s",
                host.psi_some10
            ));
        }
        if host.swap_total > 0.0 && 100.0 * host.swap_used / host.swap_total > a.swap_used_pct {
            alerts.push(format!(
                "Swap almost full: {:.0} of {:.0} GB",
                host.swap_used, host.swap_total
            ));
        }
        if host.mem_total > 0.0 && 100.0 * host.mem_avail / host.mem_total < a.mem_available_pct {
            alerts.push(format!("Low memory: {:.1} GB available", host.mem_avail));
        }
        if host.disk_total > 0.0 && 100.0 * host.disk_used / host.disk_total > a.disk_used_pct {
            alerts.push(format!(
                "Disk at {:.0} %",
                100.0 * host.disk_used / host.disk_total
            ));
        }

        let mut owners: Vec<OwnerUse> = owners
            .into_values()
            .map(|mut o| {
                o.name = cfg.display(&o.key);
                o
            })
            .collect();
        owners.sort_by(|a, b| (b.mem + b.swap).total_cmp(&(a.mem + a.swap)));
        let mut envs: Vec<Env> = envs.into_values().collect();
        for e in &mut envs {
            e.containers.sort_by(|a, b| b.mem.total_cmp(&a.mem));
        }
        envs.sort_by(|a, b| {
            b.running
                .min(1)
                .cmp(&a.running.min(1))
                .then(b.mem.total_cmp(&a.mem))
        });

        Snapshot {
            ts: now_secs(),
            host,
            gpus,
            owners,
            envs,
            procs,
            status: self.status_files(),
            alerts,
            names: cfg.display_names.clone(),
        }
    }

    fn gpus(&self, pid_owner: &HashMap<u32, (String, String)>) -> Vec<Gpu> {
        let Some(nvml) = self.nvml.as_ref() else {
            return Vec::new();
        };
        let count = nvml.device_count().unwrap_or(0);
        let mut out = Vec::new();
        for index in 0..count {
            let Ok(d) = nvml.device_by_index(index) else {
                continue;
            };
            let Ok(mem) = d.memory_info() else { continue };
            let mut list = d.running_compute_processes().unwrap_or_default();
            list.extend(d.running_graphics_processes().unwrap_or_default());
            let mut seen = HashSet::new();
            let mut procs = Vec::new();
            for p in list {
                if !seen.insert(p.pid) {
                    continue;
                }
                let bytes = match p.used_gpu_memory {
                    UsedGpuMemory::Used(b) => b as f64,
                    UsedGpuMemory::Unavailable => 0.0,
                };
                let (owner, what) = pid_owner
                    .get(&p.pid)
                    .cloned()
                    .unwrap_or_else(|| (UNKNOWN.into(), format!("pid {}", p.pid)));
                procs.push(GpuProc {
                    pid: p.pid,
                    mem: bytes / GIB,
                    owner,
                    what,
                });
            }
            procs.sort_by(|a, b| b.mem.total_cmp(&a.mem));
            out.push(Gpu {
                index,
                name: d.name().unwrap_or_default(),
                util: d.utilization_rates().map(|u| u.gpu).unwrap_or(0),
                mem_used: mem.used as f64 / GIB,
                mem_total: mem.total as f64 / GIB,
                temp: d.temperature(TemperatureSensor::Gpu).unwrap_or(0),
                power: d.power_usage().unwrap_or(0) as f64 / 1000.0,
                fan: d.fan_speed(0).unwrap_or(0),
                procs,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_id_from_both_cgroup_drivers() {
        let id = "a".repeat(64);
        assert_eq!(
            container_id(&format!("0::/system.slice/docker-{id}.scope\n")),
            Some(id.clone())
        );
        assert_eq!(container_id(&format!("0::/docker/{id}\n")), Some(id));
        assert_eq!(
            container_id("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(container_id("0::/system.slice/docker.service\n"), None);
    }

    #[test]
    fn pressure_fields() {
        let t = "some avg10=1.50 avg60=0.75 avg300=0.10 total=123\nfull avg10=0.25 avg60=0.00 avg300=0.00 total=4\n";
        assert_eq!(psi(t, "some", "avg10"), 1.5);
        assert_eq!(psi(t, "some", "avg60"), 0.75);
        assert_eq!(psi(t, "full", "avg10"), 0.25);
        assert_eq!(psi("", "some", "avg10"), 0.0);
    }

    #[test]
    fn kilobyte_fields_become_bytes() {
        let m = kv_kb("MemTotal:       1024 kB\nRssAnon:\t  2 kB\nName:\tbash\n");
        assert_eq!(m["MemTotal"], 1024.0 * 1024.0);
        assert_eq!(m["RssAnon"], 2048.0);
        assert!(!m.contains_key("Name"));
    }
}

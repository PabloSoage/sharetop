//! Configuration and ownership rules.
//!
//! Everything is attributed to an *owner*. In order of precedence:
//!
//! 1. a container label (`owner_label`, `owner` by default);
//! 2. a mapping by compose project, container name prefix or kind cluster;
//! 3. the home directory a compose project was started from (`/home/<account>/…`);
//! 4. for host processes, the Linux account that runs them.
//!
//! Accounts listed in `shared_accounts` are used by several people at once. Inside them, ownership goes by the
//! first-level folder (`/home/<shared>/<folder>/…`), which `folders` can map to a person.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;

use crate::access::AccessConfig;

pub const SYSTEM: &str = "system";
pub const UNKNOWN: &str = "?";

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Alerts {
    /// Share of time (last 10 s) some task waited for memory, in %.
    pub memory_pressure_pct: f64,
    pub swap_used_pct: f64,
    /// Alert when available memory drops below this share of the total, in %.
    pub mem_available_pct: f64,
    pub disk_used_pct: f64,
}

impl Default for Alerts {
    fn default() -> Self {
        Alerts {
            memory_pressure_pct: 20.0,
            swap_used_pct: 80.0,
            mem_available_pct: 10.0,
            disk_used_pct: 90.0,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct StatusFile {
    pub title: String,
    /// Path on the host (sharetop reads it under `--host-root`).
    pub path: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Where the users' homes live on the host.
    pub home: String,
    /// Accounts with a uid at or above this are people; below it, the system.
    pub uid_min: u32,
    pub owner_label: String,
    pub shared_accounts: Vec<String>,
    pub alerts: Alerts,
    pub display_names: HashMap<String, String>,
    /// `"<shared account>/<folder>" = "<owner>"`
    pub folders: HashMap<String, String>,
    /// `"<container name prefix>" = "<owner>"`, or `"kind:<cluster>" = "<owner>"`
    pub containers: HashMap<String, String>,
    /// `"<compose project>" = "<owner>"`
    pub projects: HashMap<String, String>,
    pub status_files: Vec<StatusFile>,
    /// Who may connect from other machines. Read once at start.
    pub access: AccessConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            home: "/home".into(),
            uid_min: 1000,
            owner_label: "owner".into(),
            shared_accounts: Vec::new(),
            alerts: Alerts::default(),
            display_names: HashMap::new(),
            folders: HashMap::new(),
            containers: HashMap::new(),
            projects: HashMap::new(),
            status_files: Vec::new(),
            access: AccessConfig::default(),
        }
    }
}

impl Config {
    pub fn display(&self, key: &str) -> String {
        self.display_names
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_string())
    }

    pub fn is_shared(&self, account: &str) -> bool {
        self.shared_accounts.iter().any(|a| a == account)
    }

    /// Owner of a path: `/home/<account>/…`, or `/home/<shared>/<folder>/…` for a shared account.
    pub fn owner_of_path(&self, path: &str) -> Option<String> {
        let home = self.home.trim_end_matches('/');
        let rest = path.strip_prefix(home)?.strip_prefix('/')?;
        let mut parts = rest.split('/');
        let account = parts.next().filter(|s| !s.is_empty())?;
        if !self.is_shared(account) {
            return Some(account.to_string());
        }
        match parts.next().filter(|s| !s.is_empty()) {
            Some(folder) => Some(self.shared_folder(account, folder)),
            None => Some(account.to_string()),
        }
    }

    pub fn shared_folder(&self, account: &str, folder: &str) -> String {
        let key = format!("{account}/{folder}");
        self.folders.get(&key).cloned().unwrap_or(key)
    }

    pub fn container_owner(&self, labels: &HashMap<String, String>, name: &str) -> String {
        if let Some(o) = labels.get(&self.owner_label).filter(|s| !s.is_empty()) {
            return o.clone();
        }
        if let Some(o) = labels
            .get("com.docker.compose.project")
            .and_then(|p| self.projects.get(p))
        {
            return o.clone();
        }
        if let Some(o) = labels
            .get("io.x-k8s.kind.cluster")
            .and_then(|c| self.containers.get(&format!("kind:{c}")))
        {
            return o.clone();
        }
        if let Some(o) = self.prefix_owner(name) {
            return o;
        }
        if let Some(o) = labels
            .get("com.docker.compose.project.working_dir")
            .and_then(|wd| self.owner_of_path(wd))
        {
            return o;
        }
        if is_testcontainers(labels) {
            return "testcontainers".into();
        }
        UNKNOWN.into()
    }

    fn prefix_owner(&self, name: &str) -> Option<String> {
        self.containers
            .iter()
            .filter(|(prefix, _)| !prefix.starts_with("kind:") && name.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, o)| o.clone())
    }
}

pub fn is_testcontainers(labels: &HashMap<String, String>) -> bool {
    labels
        .keys()
        .any(|k| k == "org.testcontainers" || k == "org.testcontainers.sessionId")
}

/// Reloads the configuration when its file changes, so editing it needs no restart.
pub struct ConfigFile {
    path: PathBuf,
    mtime: Option<SystemTime>,
    pub config: Config,
}

impl ConfigFile {
    pub fn new(path: PathBuf) -> Self {
        let mut c = ConfigFile {
            path,
            mtime: None,
            config: Config::default(),
        };
        c.reload();
        c
    }

    pub fn reload(&mut self) {
        let mtime = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        if mtime.is_none() || mtime == self.mtime {
            return;
        }
        match std::fs::read_to_string(&self.path).map(|s| toml::from_str::<Config>(&s)) {
            Ok(Ok(c)) => {
                self.config = c;
                self.mtime = mtime;
            }
            Ok(Err(e)) => eprintln!(
                "sharetop: {} is not valid, keeping the previous one: {e}",
                self.path.display()
            ),
            Err(e) => eprintln!("sharetop: cannot read {}: {e}", self.path.display()),
        }
    }
}

/// uid → account name, from the host's /etc/passwd.
pub fn read_users(passwd: &Path) -> HashMap<u32, String> {
    std::fs::read_to_string(passwd)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.get(2)?.parse().ok()?, f.first()?.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let mut c: Config = toml::from_str(
            r#"
            shared_accounts = ["lab"]
            [folders]
            "lab/proj" = "alice"
            [containers]
            "demo-" = "bob"
            "demo-gpu-" = "carol"
            "kind:k1" = "dave"
            [projects]
            "stack-b" = "erin"
            "#,
        )
        .unwrap();
        c.display_names.insert("alice".into(), "Alice".into());
        c
    }

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn path_owner_by_account_and_shared_folder() {
        let c = cfg();
        assert_eq!(
            c.owner_of_path("/home/alice/work").as_deref(),
            Some("alice")
        );
        assert_eq!(
            c.owner_of_path("/home/lab/proj/x").as_deref(),
            Some("alice")
        );
        assert_eq!(
            c.owner_of_path("/home/lab/other").as_deref(),
            Some("lab/other")
        );
        assert_eq!(c.owner_of_path("/home/lab").as_deref(), Some("lab"));
        assert_eq!(c.owner_of_path("/opt/thing"), None);
        assert_eq!(c.owner_of_path("/homeless/x"), None);
    }

    #[test]
    fn container_owner_precedence() {
        let c = cfg();
        let wd = (
            "com.docker.compose.project.working_dir",
            "/home/frank/stack",
        );
        assert_eq!(
            c.container_owner(&labels(&[("owner", "zoe"), wd]), "x"),
            "zoe"
        );
        assert_eq!(
            c.container_owner(
                &labels(&[("com.docker.compose.project", "stack-b"), wd]),
                "x"
            ),
            "erin"
        );
        assert_eq!(c.container_owner(&labels(&[wd]), "x"), "frank");
        assert_eq!(c.container_owner(&labels(&[]), "demo-gpu-1"), "carol");
        assert_eq!(c.container_owner(&labels(&[]), "demo-1"), "bob");
        assert_eq!(
            c.container_owner(
                &labels(&[("io.x-k8s.kind.cluster", "k1")]),
                "k1-control-plane"
            ),
            "dave"
        );
        assert_eq!(
            c.container_owner(&labels(&[("org.testcontainers", "true")]), "ryuk"),
            "testcontainers"
        );
        assert_eq!(c.container_owner(&labels(&[]), "loose"), UNKNOWN);
    }

    #[test]
    fn display_names_fall_back_to_the_key() {
        let c = cfg();
        assert_eq!(c.display("alice"), "Alice");
        assert_eq!(c.display("bob"), "bob");
    }
}

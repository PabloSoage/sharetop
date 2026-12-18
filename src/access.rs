//! Who may connect. From the host itself (and so through an SSH tunnel) anyone gets in. From elsewhere, only from the
//! networks in `[access] allow` and, when a password hash is set, with that user and password (HTTP Basic: the browser
//! remembers it). Only an argon2 hash of the password is stored; `sharetop hash` computes it from standard input.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde::Deserialize;

/// `[access]` in the configuration file. Read once at start.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct AccessConfig {
    /// Networks allowed besides the host itself, e.g. `["10.0.0.0/8", "192.168.1.0/24"]`. Empty: the host only.
    pub allow: Vec<String>,
    pub user: Option<String>,
    /// argon2 hash from `sharetop hash`. Without it, the allowed networks get in with no password.
    pub password_hash: Option<String>,
}

pub struct Access {
    nets: Vec<(IpAddr, u8)>,
    user: String,
    hash: Option<String>,
    /// Headers already verified: argon2 is slow on purpose and the browser repeats the same one on every request
    ok: Mutex<HashSet<String>>,
}

impl Access {
    pub fn new(c: &AccessConfig) -> Result<Access> {
        let mut nets = Vec::new();
        for n in &c.allow {
            nets.push(parse_net(n).ok_or_else(|| anyhow!("[access] allow: not a network: {n}"))?);
        }
        if let Some(h) = &c.password_hash {
            PasswordHash::new(h)
                .map_err(|e| anyhow!("[access] password_hash is not valid: {e}"))?;
        }
        let user = c.user.clone().unwrap_or_else(|| "sharetop".into());
        Ok(Access {
            nets,
            user,
            hash: c.password_hash.clone(),
            ok: Mutex::new(HashSet::new()),
        })
    }

    pub fn describe(&self) -> String {
        if self.nets.is_empty() {
            return "from this host only".into();
        }
        let nets: Vec<String> = self
            .nets
            .iter()
            .map(|(ip, l)| format!("{ip}/{l}"))
            .collect();
        let auth = if self.hash.is_some() {
            "with a password"
        } else {
            "without a password"
        };
        format!("from this host, and from {} {auth}", nets.join(", "))
    }

    fn ip_allowed(&self, ip: IpAddr) -> bool {
        self.nets.iter().any(|(net, len)| in_net(ip, *net, *len))
    }

    fn password_ok(&self, headers: &HeaderMap) -> bool {
        let Some(hash) = &self.hash else { return true };
        let Some(value) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        if self.ok.lock().map(|s| s.contains(value)).unwrap_or(false) {
            return true;
        }
        let Some(b64) = value.strip_prefix("Basic ") else {
            return false;
        };
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return false;
        };
        let Ok(text) = String::from_utf8(raw) else {
            return false;
        };
        let Some((user, pass)) = text.split_once(':') else {
            return false;
        };
        let Ok(parsed) = PasswordHash::new(hash) else {
            return false;
        };
        let good = user == self.user
            && Argon2::default()
                .verify_password(pass.as_bytes(), &parsed)
                .is_ok();
        if good {
            if let Ok(mut s) = self.ok.lock() {
                if s.len() > 200 {
                    s.clear();
                }
                s.insert(value.to_string());
            }
        }
        good
    }
}

/// IPv4 peers seen through an IPv6 socket (::ffff:a.b.c.d) are treated as IPv4.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

pub fn parse_net(s: &str) -> Option<(IpAddr, u8)> {
    let s = s.trim();
    let (addr, len) = match s.split_once('/') {
        Some((a, l)) => (a, Some(l)),
        None => (s, None),
    };
    let ip: IpAddr = addr.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let len = match len {
        Some(l) => l.parse::<u8>().ok()?,
        None => max,
    };
    (len <= max).then_some((ip, len))
}

pub fn in_net(ip: IpAddr, net: IpAddr, len: u8) -> bool {
    match (canonical(ip), net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = if len == 0 {
                0
            } else {
                u32::MAX << (32 - len as u32)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len as u32)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

pub async fn guard(
    State(acc): State<Arc<Access>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let ip = canonical(addr.ip());
    if ip.is_loopback() {
        return next.run(req).await;
    }
    if !acc.ip_allowed(ip) {
        return (StatusCode::FORBIDDEN, "Not from an allowed network\n").into_response();
    }
    if acc.password_ok(req.headers()) {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"sharetop\", charset=\"UTF-8\"",
        )],
        "User and password required\n",
    )
        .into_response()
}

/// argon2 hash of the password read from standard input (without the trailing newline).
pub fn hash_from_stdin() -> Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let pass = line.trim_end_matches(['\n', '\r']);
    if pass.is_empty() {
        return Err(anyhow!("empty password"));
    }
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(pass.as_bytes(), &salt)
        .map_err(|e| anyhow!("{e}"))?
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        let (n, l) = parse_net("192.168.1.0/24").unwrap();
        assert!(in_net("192.168.1.42".parse().unwrap(), n, l));
        assert!(!in_net("192.168.5.1".parse().unwrap(), n, l));
        assert!(in_net("::ffff:192.168.1.9".parse().unwrap(), n, l));
        assert_eq!(
            parse_net("10.0.0.1"),
            Some(("10.0.0.1".parse().unwrap(), 32))
        );
        assert_eq!(parse_net("10.0.0.0/33"), None);
        let (n, l) = parse_net("0.0.0.0/0").unwrap();
        assert!(in_net("8.8.8.8".parse().unwrap(), n, l));
    }
}

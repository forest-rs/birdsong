// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Optional endpoint hints. Pairing material always comes from the client.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

#[cfg(unix)]
use mdns_sd::{IfKind, ServiceInfo};
use mdns_sd::{ServiceDaemon, ServiceEvent};

use crate::{Code, Error, Result};

const SERVICE: &str = "_birdsong._udp.local.";
const TXT: [(&str, &str); 2] = [("v", "1"), ("transport", "webtransport")];

fn name(label: &str) -> Result<String> {
    if !(1..=32).contains(&label.len())
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || label.starts_with('-')
        || label.ends_with('-')
    {
        return Err(Error::invalid(
            "Use 1–32 ASCII letters or digits with optional internal hyphens for a service name",
        ));
    }
    Ok(label.to_ascii_lowercase())
}

fn unavailable(_: mdns_sd::Error) -> Error {
    Error::new(
        Code::Unavailable,
        "mDNS unavailable. Use an explicit IP:PORT.",
    )
}

#[cfg(unix)]
fn service(label: &str, bind: SocketAddr) -> Result<ServiceInfo> {
    let label = name(label)?;
    let ip = bind.ip();
    let interface = match ip {
        IpAddr::V4(_) if ip.is_unspecified() => IfKind::IPv4,
        IpAddr::V6(_) if ip.is_unspecified() => IfKind::IPv6,
        IpAddr::V4(_) if ip.is_loopback() => IfKind::LoopbackV4,
        IpAddr::V6(_) if ip.is_loopback() => IfKind::LoopbackV6,
        _ => IfKind::Addr(ip),
    };
    let addresses = if ip.is_unspecified() {
        String::new()
    } else {
        ip.to_string()
    };
    let mut info = ServiceInfo::new(
        SERVICE,
        &label,
        &format!("birdsong-{label}.local."),
        addresses.as_str(),
        bind.port(),
        TXT.as_slice(),
    )
    .map_err(unavailable)?;
    info.set_interfaces(vec![interface]);
    if ip.is_unspecified() {
        info = info.enable_addr_auto();
    }
    Ok(info)
}

#[cfg(unix)]
pub(crate) struct Advertisement {
    daemon: ServiceDaemon,
    fullname: String,
}

#[cfg(unix)]
impl Advertisement {
    pub(crate) fn start(label: &str, bind: SocketAddr) -> Result<Self> {
        let info = service(label, bind)?;
        let fullname = info.get_fullname().to_owned();
        let daemon = ServiceDaemon::new().map_err(unavailable)?;
        daemon.register(info).map_err(unavailable)?;
        Ok(Self { daemon, fullname })
    }
}

#[cfg(unix)]
impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

fn label(full: &str) -> Option<String> {
    let (instance, ty) = full.split_once('.')?;
    ty.eq_ignore_ascii_case(SERVICE)
        .then(|| name(instance).ok())
        .flatten()
}

fn endpoints(port: u16, addresses: impl Iterator<Item = IpAddr>) -> Vec<SocketAddr> {
    if port == 0 {
        return Vec::new();
    }
    let mut result: Vec<_> = addresses
        .filter(|ip| {
            !ip.is_unspecified()
                && !ip.is_multicast()
                && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
        })
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    result.sort_unstable();
    result.dedup();
    result
}

struct Browser {
    daemon: ServiceDaemon,
    events: mdns_sd::Receiver<ServiceEvent>,
}

impl Browser {
    fn start() -> Result<Self> {
        let daemon = ServiceDaemon::new().map_err(unavailable)?;
        let events = daemon.browse(SERVICE).map_err(unavailable)?;
        Ok(Self { daemon, events })
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE);
        let _ = self.daemon.shutdown();
    }
}

fn candidates(event: ServiceEvent) -> Option<(String, Vec<SocketAddr>)> {
    match event {
        ServiceEvent::ServiceResolved(info) => {
            let key = label(info.get_fullname())?;
            if !TXT
                .iter()
                .all(|(k, v)| info.get_property_val_str(k) == Some(*v))
            {
                return None;
            }
            let addrs = endpoints(
                info.get_port(),
                info.get_addresses()
                    .iter()
                    .map(mdns_sd::ScopedIp::to_ip_addr),
            );
            Some((key, addrs))
        }
        ServiceEvent::ServiceRemoved(_, full) => Some((label(&full)?, Vec::new())),
        _ => None,
    }
}

fn browse(wait: Duration) -> Result<BTreeMap<String, Vec<SocketAddr>>> {
    let mut result = BTreeMap::new();
    let browser = Browser::start()?;
    let deadline = Instant::now() + wait;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Ok(event) = browser.events.recv_timeout(remaining) else {
            break;
        };
        if let Some((key, addrs)) = candidates(event) {
            if addrs.is_empty() {
                result.remove(&key);
            } else {
                result.insert(key, addrs);
            }
        }
    }
    Ok(result)
}

pub(crate) enum Target {
    Address(SocketAddr),
    Service(String),
}

impl Target {
    pub(crate) fn parse(remote: &str) -> Result<Self> {
        if let Some(instance) = remote.strip_prefix('@') {
            return name(instance).map(Self::Service);
        }
        remote
            .parse()
            .map(Self::Address)
            .map_err(|_| Error::invalid("Use IP:PORT or @NAME for --remote"))
    }

    pub(crate) async fn connect<T, F>(&self, dial: impl Fn(SocketAddr) -> F) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let wanted = match self {
            Self::Address(addr) => return dial(*addr).await,
            Self::Service(wanted) => wanted,
        };
        let browser = Browser::start()?;
        race(
            async || {
                let event = browser.events.recv_async().await.map_err(|_| {
                    Error::new(
                        Code::Unavailable,
                        "Discovery stopped. Use an explicit IP:PORT.",
                    )
                })?;
                Ok(candidates(event)
                    .filter(|(key, _)| key == wanted)
                    .map(|(_, addrs)| addrs)
                    .unwrap_or_default())
            },
            dial,
        )
        .await
    }
}

// The caller bounds discovery and all handshakes with one setup deadline.
// Only establish pinned connections here. Dropping the set cancels all other
// attempts before the caller sends the pairing token and the request.
async fn race<T, F>(
    mut next: impl AsyncFnMut() -> Result<Vec<SocketAddr>>,
    mut dial: impl FnMut(SocketAddr) -> F,
) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    const MAX_CANDIDATES: usize = 8;
    let mut seen = BTreeSet::new();
    let mut attempts = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = attempts.join_next(), if !attempts.is_empty() => {
                if let Some(Ok(Ok(connection))) = result {
                    return Ok(connection);
                }
            }
            addresses = next(), if seen.len() < MAX_CANDIDATES => {
                for addr in addresses? {
                    if seen.insert(addr) {
                        attempts.spawn(dial(addr));
                    }
                    if seen.len() == MAX_CANDIDATES {
                        break;
                    }
                }
            }
            else => return Err(Error::new(
                Code::Unavailable,
                "No matching collector. Check the address and BIRDSONG_PIN.",
            )),
        }
    }
}

pub(crate) fn list(ms: u64, json: bool) -> Result<()> {
    let entries = browse(Duration::from_millis(ms))?;
    if json {
        return crate::emit(&entries);
    }
    if entries.is_empty() {
        println!("No Birdsong collectors discovered.");
    }
    for (key, addresses) in entries {
        for address in addresses {
            println!("@{key:<32}  {address}  (unverified)");
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn later_announcements_can_win_while_an_earlier_address_is_pending() {
        let slow = "192.0.2.1:4433".parse().unwrap();
        let other = "192.0.2.2:4433".parse().unwrap();
        let mut announcements = [vec![slow], vec![slow, other]].into_iter();
        let mut attempted = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            race(
                async || match announcements.next() {
                    Some(addresses) => Ok(addresses),
                    None => std::future::pending().await,
                },
                |addr| {
                    attempted.push(addr);
                    async move {
                        if addr == slow {
                            std::future::pending::<()>().await;
                        }
                        Ok(addr)
                    }
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, other);
        assert_eq!(attempted, [slow, other]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_earlier_attempt_can_win_after_a_later_one_fails() {
        let first = "192.0.2.1:4433".parse().unwrap();
        let second = "192.0.2.2:4433".parse().unwrap();
        let mut announcement = Some(vec![first, second]);
        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            race(
                async || match announcement.take() {
                    Some(addresses) => Ok(addresses),
                    None => std::future::pending().await,
                },
                |addr| {
                    let ready = ready.clone();
                    async move {
                        if addr == second {
                            ready.notify_one();
                            return Err(Error::invalid("unreachable candidate"));
                        }
                        ready.notified().await;
                        Ok(addr)
                    }
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, first);
    }

    #[test]
    fn announcements_follow_bind_and_include_only_protocol_metadata() {
        let listener = "192.0.2.10:4444".parse::<SocketAddr>().unwrap();
        let info = service("Studio", listener).unwrap();
        assert_eq!(label(info.get_fullname()).as_deref(), Some("studio"));
        assert!(!info.is_addr_auto());
        assert_eq!(info.get_addresses().len(), 1);
        assert!(info.get_addresses().contains(&listener.ip()));
        assert_eq!(info.get_properties().iter().count(), 2);
        for (key, value) in TXT {
            assert_eq!(info.get_property_val_str(key), Some(value));
        }
        let wildcard = service("studio", "[::]:1234".parse().unwrap()).unwrap();
        assert!(wildcard.is_addr_auto());
        assert!(wildcard.get_addresses().is_empty());
    }

    #[test]
    fn filters_unusable_addresses_and_untrusted_labels() {
        for invalid in ["", "a.b", "-bad", "bad-", "a\u{1b}[34m", "my machine"] {
            assert!(label(&format!("{invalid}.{SERVICE}")).is_none());
        }
        let ips = ["::", "fe80::1", "ff02::fb", "192.0.2.1", "::1", "192.0.2.1"];
        let candidates = endpoints(4433, ips.iter().map(|ip| ip.parse().unwrap()));
        assert_eq!(
            candidates,
            [
                "192.0.2.1:4433".parse().unwrap(),
                "[::1]:4433".parse().unwrap()
            ]
        );
        assert!(
            matches!(Target::parse("192.0.2.1:4433"), Ok(Target::Address(addr)) if addr == candidates[0])
        );
    }
}

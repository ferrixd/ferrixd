//! Host names of clients (`[dns]`, off by default).
//!
//! The name an address resolves to counts only if it resolves back to that
//! address: whoever controls the reverse zone could otherwise claim any
//! name. Lookups are bounded like the blocklist ones (a timeout, a cap on
//! lookups in flight, a cache) and never keep a client out: without an
//! answer it is shown with its address.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::RwLock;
use tokio::sync::Semaphore;

use crate::config::DnsConfig;
use crate::dnsbl::{Resolver, system_resolver};

/// A reverse lookup in progress.
pub type ReverseFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;
/// The name an address claims (injectable for tests).
pub type ReverseResolver = Arc<dyn Fn(IpAddr) -> ReverseFuture + Send + Sync>;

/// Lookups in flight at once. Each holds a thread until the system's
/// resolver gives up, also after our timeout.
const MAX_INFLIGHT: usize = 64;
/// Addresses whose answer is remembered.
const MAX_CACHED: usize = 50_000;
/// Longest name taken (the host part of a mask).
const MAX_NAME: usize = 63;

/// The system's resolver (`getnameinfo` on a blocking thread).
fn system_reverse() -> ReverseResolver {
    Arc::new(|ip| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || dns_lookup::lookup_addr(&ip).ok())
                .await
                .ok()
                .flatten()
        })
    })
}

/// Looks up and remembers the names of clients.
pub struct HostNames {
    config: RwLock<DnsConfig>,
    cache: DashMap<IpAddr, (Option<String>, Instant)>,
    inflight: Arc<Semaphore>,
    reverse: RwLock<ReverseResolver>,
    forward: RwLock<Resolver>,
}

impl std::fmt::Debug for HostNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostNames")
            .field("config", &*self.config.read())
            .field("cached", &self.cache.len())
            .finish_non_exhaustive()
    }
}

impl Default for HostNames {
    fn default() -> Self {
        Self {
            config: RwLock::new(DnsConfig::default()),
            cache: DashMap::new(),
            inflight: Arc::new(Semaphore::new(MAX_INFLIGHT)),
            reverse: RwLock::new(system_reverse()),
            forward: RwLock::new(system_resolver()),
        }
    }
}

impl HostNames {
    /// Replace the configuration (start, `REHASH`).
    pub fn set_config(&self, config: DnsConfig) {
        *self.config.write() = config;
    }

    /// Replace the resolvers (tests).
    pub fn set_resolvers(&self, reverse: ReverseResolver, forward: Resolver) {
        *self.reverse.write() = reverse;
        *self.forward.write() = forward;
    }

    /// The confirmed host name of `ip`, if lookups are on and there is one.
    pub async fn lookup(&self, ip: IpAddr) -> Option<String> {
        let config = self.config.read().clone();
        if !config.resolve_clients || ip.is_loopback() {
            return None;
        }
        if let Some((name, until)) = self.cache.get(&ip).map(|c| c.clone())
            && until > Instant::now()
        {
            return name;
        }
        // Never queue connections behind DNS.
        let permit = self.inflight.clone().try_acquire_owned().ok()?;
        let (reverse, forward) = (self.reverse.read().clone(), self.forward.read().clone());
        // On its own: a lookup that takes longer than this client waits
        // keeps its place until it is over.
        let found = tokio::spawn(async move {
            let _permit = permit;
            let name = reverse(ip).await?;
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if name.len() > MAX_NAME
                || !name.contains('.')
                || name.parse::<IpAddr>().is_ok()
                || !crate::command::is_valid_host(&name)
            {
                return None;
            }
            let addresses = forward(name.clone()).await.ok()?;
            addresses
                .iter()
                .any(|a| a.to_canonical() == ip)
                .then_some(name)
        });
        let name = tokio::time::timeout(Duration::from_millis(config.timeout_ms), found)
            .await
            .ok()?
            .ok()?;
        self.remember(ip, name.clone(), Duration::from_secs(config.cache_secs));
        name
    }

    fn remember(&self, ip: IpAddr, name: Option<String>, ttl: Duration) {
        let now = Instant::now();
        if self.cache.len() >= MAX_CACHED {
            self.cache.retain(|_, (_, until)| *until > now);
            if self.cache.len() >= MAX_CACHED {
                return;
            }
        }
        self.cache.insert(ip, (name, now + ttl));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Every address claims `claimed`, which resolves to `address`. Counts
    /// the lookups.
    fn names(claimed: &str, address: &str) -> (HostNames, Arc<AtomicUsize>) {
        let names = HostNames::default();
        names.set_config(DnsConfig {
            resolve_clients: true,
            ..DnsConfig::default()
        });
        let count = Arc::new(AtomicUsize::new(0));
        let (claimed, asked) = (claimed.to_owned(), count.clone());
        let address: IpAddr = address.parse().unwrap();
        names.set_resolvers(
            Arc::new(move |_| {
                asked.fetch_add(1, Ordering::SeqCst);
                let claimed = claimed.clone();
                Box::pin(async move { Some(claimed) })
            }),
            Arc::new(move |_| Box::pin(async move { Ok(vec![address]) })),
        );
        (names, count)
    }

    #[tokio::test]
    async fn a_name_counts_if_it_resolves_back() {
        let ip = "192.0.2.7".parse().unwrap();
        let (names, asked) = names("Host7.Office.Example.", "192.0.2.7");
        for _ in 0..3 {
            assert_eq!(
                names.lookup(ip).await.as_deref(),
                Some("host7.office.example")
            );
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1, "not remembered");
        names.set_config(DnsConfig::default());
        assert_eq!(names.lookup(ip).await, None, "off by default");
    }

    #[tokio::test]
    async fn a_claimed_name_is_not_taken() {
        let ip = "192.0.2.7".parse().unwrap();
        for (claimed, address) in [
            // Somebody else's.
            ("irc.example.org", "198.51.100.1"),
            // Not a name for a mask.
            ("198.51.100.1", "192.0.2.7"),
            ("a!b@c.example", "192.0.2.7"),
            ("*.example", "192.0.2.7"),
            ("localhost", "192.0.2.7"),
        ] {
            assert_eq!(
                names(claimed, address).0.lookup(ip).await,
                None,
                "{claimed}"
            );
        }
        let long = format!("{}.example", "a.".repeat(40));
        assert_eq!(names(&long, "192.0.2.7").0.lookup(ip).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_lookup_is_not_waited_for() {
        let (names, _) = names("a.example", "192.0.2.7");
        names.set_resolvers(
            Arc::new(|_| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    None
                })
            }),
            system_resolver(),
        );
        let started = tokio::time::Instant::now();
        assert_eq!(names.lookup("192.0.2.7".parse().unwrap()).await, None);
        assert!(started.elapsed() <= Duration::from_millis(DnsConfig::default().timeout_ms + 50));
    }
}

//! Exit when name resolution stays broken while the network itself works.
//!
//! Docker fixes a container's upstream DNS servers when the container starts.
//! If the host had none yet — the container came up at boot before the network
//! manager wrote `/etc/resolv.conf` — every lookup inside the container fails
//! for as long as it runs, although the host resolves fine and a restart would
//! pick the servers up. Every Telegram call then fails with "Temporary failure
//! in name resolution": nothing downloads, nothing uploads.
//!
//! `docker/sarca-entrypoint.sh` catches that at start. This loop catches it
//! later in the process's life. It keeps the addresses the Telegram API host
//! last resolved to; when a lookup fails but a TCP connect to one of those
//! addresses still succeeds, the network is up and only DNS is broken. Once
//! that has lasted [`ENV_VAR`] seconds without a break, the process exits with
//! [`EXIT_CODE`] so the container's restart policy starts it again with fresh
//! resolvers. A real outage — DNS and TCP both failing — never counts.

use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use reqwest::Url;
use tokio::net::TcpStream;

/// Seconds of "network up, DNS broken" before the process exits; `0` disables.
pub const ENV_VAR: &str = "DNS_WATCHDOG_SECS";
/// Default threshold inside a container. Long enough that a resolver restart or
/// a short upstream hiccup never costs a restart.
const DEFAULT_THRESHOLD: Duration = Duration::from_mins(15);
const CHECK_EVERY: Duration = Duration::from_mins(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// `EX_TEMPFAIL`: a temporary failure that a restart is expected to clear.
pub const EXIT_CODE: i32 = 75;

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The host resolved to these addresses.
    Resolved(Vec<SocketAddr>),
    /// The lookup failed, but a TCP connect to a known address succeeded.
    DnsBrokenNetworkUp,
    /// The lookup failed and nothing shows the network is up: a real outage,
    /// or no known address to test against.
    DnsBrokenNetworkUnknown,
}

/// What the watchdog should do after a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Healthy,
    /// DNS has been broken with the network up for this long.
    Degraded(Duration),
    /// The threshold is reached: exit so the container is restarted.
    Exit(Duration),
}

/// The decision part of the watchdog, kept free of I/O so it can be tested.
#[derive(Debug)]
pub struct Tracker {
    threshold: Duration,
    known: Vec<SocketAddr>,
    broken_since: Option<Instant>,
}

impl Tracker {
    pub const fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            known: Vec::new(),
            broken_since: None,
        }
    }

    /// Addresses the host last resolved to, used to tell an outage from a DNS fault.
    pub fn known(&self) -> &[SocketAddr] {
        &self.known
    }

    pub fn observe(&mut self, probe: Probe, now: Instant) -> Verdict {
        match probe {
            Probe::Resolved(addrs) => {
                if !addrs.is_empty() {
                    self.known = addrs;
                }
                self.broken_since = None;
                Verdict::Healthy
            },
            // Only an unbroken run of "network up, DNS broken" counts: an
            // outage in between starts the count again.
            Probe::DnsBrokenNetworkUnknown => {
                self.broken_since = None;
                Verdict::Healthy
            },
            Probe::DnsBrokenNetworkUp => {
                let since = *self.broken_since.get_or_insert(now);
                let broken_for = now.saturating_duration_since(since);
                if broken_for >= self.threshold {
                    Verdict::Exit(broken_for)
                } else {
                    Verdict::Degraded(broken_for)
                }
            },
        }
    }
}

/// The host and port the watchdog resolves, or `None` when a check would prove
/// nothing: Telegram traffic goes through a proxy, or the base URL is an IP.
pub fn target(base_url: &str, proxy: Option<&str>) -> Option<(String, u16)> {
    if proxy.is_some() {
        return None;
    }
    let url = Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    if host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().is_ok() {
        return None;
    }
    Some((host.to_owned(), url.port_or_known_default()?))
}

/// The threshold from [`ENV_VAR`]; unset means [`DEFAULT_THRESHOLD`] inside a
/// container and off elsewhere, because only a container keeps stale resolvers.
pub fn threshold_from_env(in_container: bool) -> Option<Duration> {
    match std::env::var(ENV_VAR).ok().map(|v| v.trim().parse::<u64>()) {
        Some(Ok(0)) => None,
        Some(Ok(secs)) => Some(Duration::from_secs(secs)),
        Some(Err(_)) => {
            tracing::warn!(
                "[DNS WATCHDOG] {ENV_VAR} is not a number of seconds; using the default"
            );
            in_container.then_some(DEFAULT_THRESHOLD)
        },
        None => in_container.then_some(DEFAULT_THRESHOLD),
    }
}

/// Whether this process runs in a container (same test as `uplink::HostFacts`).
pub fn in_container() -> bool {
    std::env::var_os("SARCA_IN_DOCKER").is_some()
        || std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
}

/// Resolve `host`, and on failure test whether any known address still accepts TCP.
pub async fn probe(host: &str, port: u16, known: &[SocketAddr]) -> Probe {
    if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
        let addrs: Vec<SocketAddr> = addrs.collect();
        if !addrs.is_empty() {
            return Probe::Resolved(addrs);
        }
    }
    for addr in known {
        if matches!(
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await,
            Ok(Ok(_))
        ) {
            return Probe::DnsBrokenNetworkUp;
        }
    }
    Probe::DnsBrokenNetworkUnknown
}

/// Start the watchdog loop if it is enabled and a check would mean something.
pub fn spawn(base_url: &str, proxy: Option<&str>) {
    let Some(threshold) = threshold_from_env(in_container()) else {
        return;
    };
    let Some((host, port)) = target(base_url, proxy) else {
        tracing::info!("[DNS WATCHDOG] off: Telegram is reached through a proxy or by IP");
        return;
    };
    tracing::info!(
        "[DNS WATCHDOG] watching lookups of {host}; restart after {threshold:?} of DNS failure"
    );
    tokio::spawn(async move {
        let mut tracker = Tracker::new(threshold);
        let mut ticker = tokio::time::interval(CHECK_EVERY);
        loop {
            ticker.tick().await;
            let found = probe(&host, port, tracker.known()).await;
            match tracker.observe(found, Instant::now()) {
                Verdict::Healthy => {},
                Verdict::Degraded(for_) => {
                    tracing::warn!(
                        "[DNS WATCHDOG] {host} does not resolve, but the network is up ({for_:?} so far)"
                    );
                },
                Verdict::Exit(for_) => {
                    tracing::error!(
                        "[DNS WATCHDOG] {host} has not resolved for {for_:?} while the network is up; exiting so the container restarts with fresh DNS servers"
                    );
                    eprintln!(
                        "DNS watchdog: exiting with code {EXIT_CODE} to get fresh DNS servers"
                    );
                    std::process::exit(EXIT_CODE);
                },
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use super::*;

    fn addr() -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(149, 154, 166, 110), 443))
    }

    #[test]
    fn exits_only_after_an_unbroken_run_of_dns_failure_with_the_network_up() {
        let start = Instant::now();
        let mut t = Tracker::new(Duration::from_mins(15));
        assert_eq!(t.observe(Probe::Resolved(vec![addr()]), start), Verdict::Healthy);
        assert_eq!(t.known(), &[addr()]);
        let at = |m| start + Duration::from_mins(m);
        assert_eq!(t.observe(Probe::DnsBrokenNetworkUp, at(1)), Verdict::Degraded(Duration::ZERO));
        assert_eq!(
            t.observe(Probe::DnsBrokenNetworkUp, at(10)),
            Verdict::Degraded(Duration::from_mins(9))
        );
        assert_eq!(
            t.observe(Probe::DnsBrokenNetworkUp, at(16)),
            Verdict::Exit(Duration::from_mins(15))
        );
    }

    #[test]
    fn a_real_outage_or_a_good_lookup_restarts_the_count() {
        let start = Instant::now();
        let at = |m| start + Duration::from_mins(m);
        let mut t = Tracker::new(Duration::from_mins(15));
        t.observe(Probe::DnsBrokenNetworkUp, at(0));
        assert_eq!(t.observe(Probe::DnsBrokenNetworkUnknown, at(10)), Verdict::Healthy);
        assert_eq!(t.observe(Probe::DnsBrokenNetworkUp, at(20)), Verdict::Degraded(Duration::ZERO));
        assert_eq!(t.observe(Probe::Resolved(vec![addr()]), at(30)), Verdict::Healthy);
        assert_eq!(t.observe(Probe::DnsBrokenNetworkUp, at(40)), Verdict::Degraded(Duration::ZERO));
    }

    #[test]
    fn an_empty_lookup_keeps_the_known_addresses() {
        let mut t = Tracker::new(Duration::from_mins(15));
        t.observe(Probe::Resolved(vec![addr()]), Instant::now());
        t.observe(Probe::Resolved(Vec::new()), Instant::now());
        assert_eq!(t.known(), &[addr()]);
    }

    #[test]
    fn target_skips_proxies_and_ip_literals() {
        assert_eq!(
            target("https://api.telegram.org", None),
            Some(("api.telegram.org".to_owned(), 443))
        );
        assert_eq!(target("http://mock.local:8081/x", None), Some(("mock.local".to_owned(), 8081)));
        assert_eq!(target("https://api.telegram.org", Some("socks5h://p:1080")), None);
        assert_eq!(target("http://127.0.0.1:8081", None), None);
        assert_eq!(target("http://[::1]:8081", None), None);
        assert_eq!(target("not a url", None), None);
    }

    #[tokio::test]
    async fn probe_reports_network_up_when_dns_fails_but_a_known_address_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let known = [listener.local_addr().unwrap()];
        assert_eq!(probe("name.invalid", 443, &known).await, Probe::DnsBrokenNetworkUp);
        drop(listener);
        assert_eq!(probe("name.invalid", 443, &known).await, Probe::DnsBrokenNetworkUnknown);
        assert_eq!(probe("name.invalid", 443, &[]).await, Probe::DnsBrokenNetworkUnknown);
    }

    #[tokio::test]
    async fn probe_resolves_localhost() {
        assert!(matches!(probe("localhost", 443, &[]).await, Probe::Resolved(a) if !a.is_empty()));
    }
}

//! Geo-aware relay selection (rustdesk-relay-geo patch).
//!
//! hbbs already passes both session peers' IPs into `get_relay_server(pa, pb)`
//! but upstream ignores them and rotates. This module classifies each IP into a
//! region via operator-supplied CIDRs (longest prefix wins) and picks a relay
//! tagged with the matching region.
//!
//! Configuration (environment variables, all optional):
//! - `RELAY_SELECT_MODE`: `rotation` (default, upstream behaviour) | `geo`
//! - `RELAY_GEO_RELAYS`: `host:port=REGION,...` e.g. `relay-cn.example.com:21117=CN,relay-global.example.com:21117=INTL`
//! - `RELAY_GEO_CIDRS`: `REGION=cidr,...` e.g. `CN=203.0.113.10/16,INTL=0.0.0.0/0`
//! - `RELAY_GEO_CROSS`: region used when the two peers are in different regions (default `INTL`)
//!
//! Rules: same region -> that region's relay; different regions -> `RELAY_GEO_CROSS`
//! region's relay; any peer unclassified, or no live relay for the chosen region
//! -> `None` (caller falls back to upstream rotation).

use hbb_common::{config::RELAY_PORT, log};
use ipnetwork::IpNetwork;
use std::net::IpAddr;

pub const ENV_MODE: &str = "RELAY_SELECT_MODE";
pub const ENV_RELAYS: &str = "RELAY_GEO_RELAYS";
pub const ENV_CIDRS: &str = "RELAY_GEO_CIDRS";
pub const ENV_CROSS: &str = "RELAY_GEO_CROSS";
const DEFAULT_CROSS: &str = "INTL";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub relay: String,
    pub region_a: String,
    pub region_b: String,
}

#[derive(Debug, Clone, Default)]
pub struct RelayGeo {
    /// (normalized relay "host:port", region)
    relays: Vec<(String, String)>,
    /// sorted by prefix length descending => first match is the longest prefix
    cidrs: Vec<(IpNetwork, String)>,
    cross: String,
}

fn normalize_relay(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    if s.contains(':') {
        s
    } else {
        format!("{}:{}", s, RELAY_PORT)
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

impl RelayGeo {
    /// Build from the process environment. Returns `None` when geo mode is not
    /// enabled or the configuration is unusable (upstream rotation stays in effect).
    pub fn from_env() -> Option<Self> {
        let get = |k: &str| std::env::var(k).unwrap_or_default();
        Self::from_parts(&get(ENV_MODE), &get(ENV_RELAYS), &get(ENV_CIDRS), &get(ENV_CROSS))
    }

    pub fn from_parts(mode: &str, relays: &str, cidrs: &str, cross: &str) -> Option<Self> {
        let mode = mode.trim().to_ascii_lowercase();
        if mode != "geo" {
            if !mode.is_empty() && mode != "rotation" {
                log::warn!("relay-select: unknown {}={:?}, using rotation", ENV_MODE, mode);
            }
            log::info!("relay-select: mode=rotation");
            return None;
        }
        let mut geo = RelayGeo {
            cross: if cross.trim().is_empty() {
                DEFAULT_CROSS.to_owned()
            } else {
                cross.trim().to_ascii_uppercase()
            },
            ..Default::default()
        };
        for item in relays.split(',').map(str::trim).filter(|x| !x.is_empty()) {
            match item.rsplit_once('=') {
                Some((relay, region)) if !relay.trim().is_empty() && !region.trim().is_empty() => {
                    geo.relays
                        .push((normalize_relay(relay), region.trim().to_ascii_uppercase()));
                }
                _ => log::warn!("relay-select: ignoring bad {} item {:?}", ENV_RELAYS, item),
            }
        }
        for item in cidrs.split(',').map(str::trim).filter(|x| !x.is_empty()) {
            let parsed = item.split_once('=').and_then(|(region, net)| {
                let region = region.trim().to_ascii_uppercase();
                let net = net.trim().parse::<IpNetwork>().ok()?;
                (!region.is_empty()).then_some((net, region))
            });
            match parsed {
                Some(x) => geo.cidrs.push(x),
                None => log::warn!("relay-select: ignoring bad {} item {:?}", ENV_CIDRS, item),
            }
        }
        // stable sort keeps config order among equal prefixes
        geo.cidrs.sort_by(|a, b| b.0.prefix().cmp(&a.0.prefix()));
        if geo.relays.is_empty() || geo.cidrs.is_empty() {
            log::warn!(
                "relay-select: mode=geo but {} or {} empty/invalid, using rotation",
                ENV_RELAYS,
                ENV_CIDRS
            );
            return None;
        }
        log::info!(
            "relay-select: mode=geo relays={:?} cidrs={:?} cross={}",
            geo.relays,
            geo.cidrs
                .iter()
                .map(|(n, r)| format!("{}={}", r, n))
                .collect::<Vec<_>>(),
            geo.cross
        );
        Some(geo)
    }

    pub fn classify(&self, ip: IpAddr) -> Option<&str> {
        let ip = normalize_ip(ip);
        self.cidrs
            .iter()
            .find(|(net, _)| net.contains(ip))
            .map(|(_, r)| r.as_str())
    }

    /// Pick a relay among `alive` (hbbs's currently reachable relay list).
    /// `rot` is used to spread load when one region has several live relays.
    pub fn select(&self, pa: IpAddr, pb: IpAddr, alive: &[String], rot: usize) -> Option<Selection> {
        let ra = self.classify(pa)?;
        let rb = self.classify(pb)?;
        let target = if ra == rb { ra } else { self.cross.as_str() };
        let candidates: Vec<&String> = alive
            .iter()
            .filter(|x| {
                let n = normalize_relay(x);
                self.relays.iter().any(|(r, reg)| *r == n && reg == target)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        Some(Selection {
            relay: candidates[rot % candidates.len()].clone(),
            region_a: ra.to_owned(),
            region_b: rb.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAYS: &str = "relay-cn.example.com:21117=CN,relay-global.example.com:21117=INTL";
    const CIDRS: &str = "CN=203.0.113.10/16,CN=10.0.0.0/8,CN=100.64.0.0/10,INTL=0.0.0.0/0";
    const CN_RELAY: &str = "relay-cn.example.com:21117";
    const INTL_RELAY: &str = "relay-global.example.com:21117";

    fn geo() -> RelayGeo {
        RelayGeo::from_parts("geo", RELAYS, CIDRS, "").unwrap()
    }
    fn alive() -> Vec<String> {
        vec![CN_RELAY.to_owned(), INTL_RELAY.to_owned()]
    }
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn cn_cn_picks_cn_relay() {
        let s = geo().select(ip("203.0.113.10"), ip("198.51.100.5"), &alive(), 0).unwrap();
        assert_eq!(s.relay, CN_RELAY);
        assert_eq!((s.region_a.as_str(), s.region_b.as_str()), ("CN", "CN"));
        // independent of rotation counter
        for rot in 0..5 {
            assert_eq!(geo().select(ip("203.0.113.10"), ip("100.64.3.3"), &alive(), rot).unwrap().relay, CN_RELAY);
        }
    }

    #[test]
    fn cn_intl_picks_intl_relay_both_directions() {
        let g = geo();
        for rot in 0..5 {
            let s = g.select(ip("203.0.113.10"), ip("203.0.113.78"), &alive(), rot).unwrap();
            assert_eq!(s.relay, INTL_RELAY);
            assert_eq!((s.region_a.as_str(), s.region_b.as_str()), ("CN", "INTL"));
            let s = g.select(ip("203.0.113.78"), ip("203.0.113.10"), &alive(), rot).unwrap();
            assert_eq!(s.relay, INTL_RELAY);
        }
    }

    #[test]
    fn intl_intl_picks_intl_relay() {
        assert_eq!(geo().select(ip("8.8.8.8"), ip("1.1.1.1"), &alive(), 0).unwrap().relay, INTL_RELAY);
    }

    #[test]
    fn unknown_ip_falls_back_to_rotation() {
        // no catch-all: 8.8.8.8 is unclassified
        let g = RelayGeo::from_parts("geo", RELAYS, "CN=203.0.113.10/16", "").unwrap();
        assert!(g.select(ip("203.0.113.10"), ip("8.8.8.8"), &alive(), 0).is_none());
        assert!(g.select(ip("8.8.8.8"), ip("203.0.113.10"), &alive(), 0).is_none());
        // IPv6 with only IPv4 cidrs is unclassified
        assert!(geo().select(ip("2001:db8::1"), ip("203.0.113.10"), &alive(), 0).is_none());
    }

    #[test]
    fn target_relay_dead_falls_back() {
        // INTL relay not in live list -> None -> caller rotates over live ones
        assert!(geo().select(ip("203.0.113.10"), ip("8.8.8.8"), &[CN_RELAY.to_owned()], 0).is_none());
        // relay not mentioned in RELAY_GEO_RELAYS is never chosen by geo
        assert!(geo().select(ip("8.8.8.8"), ip("1.1.1.1"), &["other:21117".to_owned()], 0).is_none());
    }

    #[test]
    fn longest_prefix_wins_regardless_of_order() {
        let g = RelayGeo::from_parts("geo", RELAYS, "INTL=0.0.0.0/0,INTL=159.0.0.0/8,CN=203.0.113.10/16", "").unwrap();
        assert_eq!(g.classify(ip("203.0.113.10")), Some("CN"));
        assert_eq!(g.classify(ip("159.1.1.1")), Some("INTL"));
        assert_eq!(g.classify(ip("4.4.4.4")), Some("INTL"));
    }

    #[test]
    fn ipv4_mapped_ipv6_is_classified_as_v4() {
        assert_eq!(geo().classify(ip("::ffff:203.0.113.10")), Some("CN"));
    }

    #[test]
    fn relay_names_normalized() {
        // relay configured without port / different case still matches
        let g = RelayGeo::from_parts("geo", "relay-cn.example.com=CN,relay-global.example.com:21117=intl", CIDRS, "").unwrap();
        let s = g.select(ip("10.1.1.1"), ip("10.2.2.2"), &["relay-cn.example.com".to_owned(), INTL_RELAY.to_owned()], 0).unwrap();
        assert_eq!(s.relay, "relay-cn.example.com");
        let s = g.select(ip("10.1.1.1"), ip("9.9.9.9"), &alive(), 0).unwrap();
        assert_eq!(s.relay, INTL_RELAY);
    }

    #[test]
    fn multiple_relays_same_region_rotate() {
        let g = RelayGeo::from_parts("geo", "a:21117=CN,b:21117=CN,c:21117=INTL", CIDRS, "").unwrap();
        let alive = vec!["a:21117".to_owned(), "b:21117".to_owned(), "c:21117".to_owned()];
        let picks: Vec<String> = (0..4).map(|r| g.select(ip("10.0.0.1"), ip("10.0.0.2"), &alive, r).unwrap().relay).collect();
        assert_eq!(picks, vec!["a:21117", "b:21117", "a:21117", "b:21117"]);
    }

    #[test]
    fn cross_region_configurable() {
        let g = RelayGeo::from_parts("geo", RELAYS, CIDRS, "cn").unwrap();
        assert_eq!(g.select(ip("10.0.0.1"), ip("8.8.8.8"), &alive(), 0).unwrap().relay, CN_RELAY);
    }

    #[test]
    fn rotation_mode_or_bad_config_disables_geo() {
        assert!(RelayGeo::from_parts("", RELAYS, CIDRS, "").is_none());
        assert!(RelayGeo::from_parts("rotation", RELAYS, CIDRS, "").is_none());
        assert!(RelayGeo::from_parts("bogus", RELAYS, CIDRS, "").is_none());
        assert!(RelayGeo::from_parts("geo", "", CIDRS, "").is_none());
        assert!(RelayGeo::from_parts("geo", RELAYS, "", "").is_none());
        assert!(RelayGeo::from_parts("geo", RELAYS, "CN=notacidr", "").is_none());
        assert!(RelayGeo::from_parts("GEO", RELAYS, CIDRS, "").is_some());
    }
}

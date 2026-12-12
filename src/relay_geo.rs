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
//! - `RELAY_GEO_CIDRS`: `REGION=cidr,...` e.g. `CN=203.0.113.0/24,INTL=0.0.0.0/0`
//! - `RELAY_GEO_CIDRS_FILE`: path to a CIDR list file (e.g. chnroute.txt), one CIDR per line,
//!   `#` comments / blank lines skipped, bad lines warned and skipped. Bare lines get region
//!   `RELAY_GEO_CIDRS_FILE_REGION` (default `CN`); `REGION=cidr` lines are also accepted.
//!   Merged with `RELAY_GEO_CIDRS` into one longest-prefix table. Missing/empty file -> warn,
//!   inline entries only (startup is never blocked).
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
pub const ENV_CIDRS_FILE: &str = "RELAY_GEO_CIDRS_FILE";
pub const ENV_CIDRS_FILE_REGION: &str = "RELAY_GEO_CIDRS_FILE_REGION";
const DEFAULT_CROSS: &str = "INTL";
const DEFAULT_FILE_REGION: &str = "CN";
/// above this many CIDRs the startup log prints counts instead of the full table
const LOG_CIDRS_MAX: usize = 32;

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

fn parse_region_cidr(item: &str) -> Option<(IpNetwork, String)> {
    let (region, net) = item.split_once('=')?;
    let region = region.trim().to_ascii_uppercase();
    let net = net.trim().parse::<IpNetwork>().ok()?;
    (!region.is_empty()).then_some((net, region))
}

/// Parse CIDR-list file content. Returns (entries, skipped_bad_lines).
pub fn parse_cidrs_file(content: &str, default_region: &str) -> (Vec<(IpNetwork, String)>, usize) {
    let mut out = Vec::new();
    let mut bad = 0;
    for (no, raw) in content.lines().enumerate() {
        // allow trailing comments: "1.0.1.0/24 # foo"
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let parsed = if line.contains('=') {
            parse_region_cidr(line)
        } else {
            line.parse::<IpNetwork>().ok().map(|n| (n, default_region.to_owned()))
        };
        match parsed {
            Some(x) => out.push(x),
            None => {
                bad += 1;
                log::warn!("relay-select: {} line {}: ignoring bad entry {:?}", ENV_CIDRS_FILE, no + 1, line);
            }
        }
    }
    (out, bad)
}

fn load_cidrs_file(path: &str, default_region: &str) -> Vec<(IpNetwork, String)> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let (v, bad) = parse_cidrs_file(&content, default_region);
            if v.is_empty() {
                log::warn!("relay-select: {}={:?} has no usable entries, using inline {} only", ENV_CIDRS_FILE, path, ENV_CIDRS);
            } else {
                log::info!("relay-select: loaded {} cidrs ({}) from {:?}, {} bad lines skipped", v.len(), default_region, path, bad);
            }
            v
        }
        Err(e) => {
            log::warn!("relay-select: cannot read {}={:?}: {}, using inline {} only", ENV_CIDRS_FILE, path, e, ENV_CIDRS);
            Vec::new()
        }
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
        Self::from_parts_with_file(
            &get(ENV_MODE),
            &get(ENV_RELAYS),
            &get(ENV_CIDRS),
            &get(ENV_CROSS),
            &get(ENV_CIDRS_FILE),
            &get(ENV_CIDRS_FILE_REGION),
        )
    }

    #[cfg(test)]
    pub fn from_parts(mode: &str, relays: &str, cidrs: &str, cross: &str) -> Option<Self> {
        Self::from_parts_with_file(mode, relays, cidrs, cross, "", "")
    }

    pub fn from_parts_with_file(
        mode: &str,
        relays: &str,
        cidrs: &str,
        cross: &str,
        cidrs_file: &str,
        file_region: &str,
    ) -> Option<Self> {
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
            match parse_region_cidr(item) {
                Some(x) => geo.cidrs.push(x),
                None => log::warn!("relay-select: ignoring bad {} item {:?}", ENV_CIDRS, item),
            }
        }
        let n_inline = geo.cidrs.len();
        let cidrs_file = cidrs_file.trim();
        if !cidrs_file.is_empty() {
            let region = if file_region.trim().is_empty() {
                DEFAULT_FILE_REGION.to_owned()
            } else {
                file_region.trim().to_ascii_uppercase()
            };
            geo.cidrs.extend(load_cidrs_file(cidrs_file, &region));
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
        let table = if geo.cidrs.len() <= LOG_CIDRS_MAX {
            format!(
                "{:?}",
                geo.cidrs.iter().map(|(n, r)| format!("{}={}", r, n)).collect::<Vec<_>>()
            )
        } else {
            let mut per: Vec<(String, usize)> = Vec::new();
            for (_, r) in geo.cidrs.iter() {
                match per.iter_mut().find(|(x, _)| x == r) {
                    Some((_, c)) => *c += 1,
                    None => per.push((r.clone(), 1)),
                }
            }
            format!("{} entries (inline {}, file {}) per-region {:?}", geo.cidrs.len(), n_inline, geo.cidrs.len() - n_inline, per)
        };
        log::info!(
            "relay-select: mode=geo relays={:?} cidrs={} cross={}",
            geo.relays,
            table,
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
    const CIDRS: &str = "CN=203.0.113.0/24,CN=10.0.0.0/8,CN=100.64.0.0/10,INTL=0.0.0.0/0";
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
        let g = RelayGeo::from_parts("geo", RELAYS, "CN=203.0.113.0/24", "").unwrap();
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
        let g = RelayGeo::from_parts("geo", RELAYS, "INTL=0.0.0.0/0,INTL=159.0.0.0/8,CN=203.0.113.0/24", "").unwrap();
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
        let s = g.select(ip("198.51.100.1"), ip("198.51.100.2"), &["relay-cn.example.com".to_owned(), INTL_RELAY.to_owned()], 0).unwrap();
        assert_eq!(s.relay, "relay-cn.example.com");
        let s = g.select(ip("198.51.100.1"), ip("9.9.9.9"), &alive(), 0).unwrap();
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

    fn tmpfile(name: &str, content: &str) -> String {
        let p = std::env::temp_dir().join(format!("relay_geo_test_{}_{}", std::process::id(), name));
        std::fs::write(&p, content).unwrap();
        p.to_string_lossy().into_owned()
    }

    const CHNROUTE: &str = "# chnroute test\n\n1.0.1.0/24\n58.14.0.0/16  # sample cn range\n203.0.113.0/24\n   \n# 2001:db8::/32 commented\n240e::/20\n";

    #[test]
    fn cidrs_file_loads_and_skips_comments() {
        let (v, bad) = parse_cidrs_file(CHNROUTE, "CN");
        assert_eq!(bad, 0);
        let nets: Vec<String> = v.iter().map(|(n, r)| format!("{}={}", r, n)).collect();
        assert_eq!(nets, vec!["CN=1.0.1.0/24", "CN=58.14.0.0/16", "CN=203.0.113.0/24", "CN=240e::/20"]);
    }

    #[test]
    fn cidrs_file_bad_lines_skipped() {
        let (v, bad) = parse_cidrs_file("1.0.1.0/24\nnot-a-cidr\n300.1.1.1/8\n1.2.3.0/33\nINTL=8.8.8.0/24\n=1.1.1.0/24\n", "CN");
        assert_eq!(bad, 4);
        let nets: Vec<String> = v.iter().map(|(n, r)| format!("{}={}", r, n)).collect();
        assert_eq!(nets, vec!["CN=1.0.1.0/24", "INTL=8.8.8.0/24"]);
    }

    #[test]
    fn cidrs_file_merged_with_inline_longest_prefix() {
        let f = tmpfile("merge", CHNROUTE);
        let g = RelayGeo::from_parts_with_file("geo", RELAYS, "INTL=0.0.0.0/0,INTL=203.0.113.0/24", "INTL", &f, "").unwrap();
        // file CN /16 beats inline INTL /0
        assert_eq!(g.classify(ip("203.0.113.10")), Some("CN"));
        assert_eq!(g.classify(ip("203.0.113.10")), Some("CN"));
        // inline INTL /24 beats file CN /16
        assert_eq!(g.classify(ip("203.0.113.10")), Some("INTL"));
        // not in file -> inline catch-all
        assert_eq!(g.classify(ip("198.51.100.31")), Some("INTL"));
        // IPv6 file entry works; v6 without a v6 catch-all is unclassified
        assert_eq!(g.classify(ip("240e:1::1")), Some("CN"));
        assert_eq!(g.classify(ip("2001:db8::1")), None);
        let s = g.select(ip("203.0.113.10"), ip("198.51.100.31"), &alive(), 0).unwrap();
        assert_eq!(s.relay, INTL_RELAY);
        assert_eq!(g.select(ip("203.0.113.10"), ip("203.0.113.10"), &alive(), 0).unwrap().relay, CN_RELAY);
        std::fs::remove_file(f).ok();
    }

    #[test]
    fn cidrs_file_region_override() {
        let f = tmpfile("region", "8.8.8.0/24\n");
        let g = RelayGeo::from_parts_with_file("geo", RELAYS, "CN=0.0.0.0/0", "", &f, "intl").unwrap();
        assert_eq!(g.classify(ip("8.8.8.8")), Some("INTL"));
        assert_eq!(g.classify(ip("9.9.9.9")), Some("CN"));
        std::fs::remove_file(f).ok();
    }

    #[test]
    fn cidrs_file_missing_or_empty_uses_inline_only() {
        let g = RelayGeo::from_parts_with_file("geo", RELAYS, "INTL=0.0.0.0/0", "", "/nonexistent/chnroute.txt", "").unwrap();
        assert_eq!(g.classify(ip("203.0.113.10")), Some("INTL"));
        let f = tmpfile("empty", "# only comments\n\n");
        let g = RelayGeo::from_parts_with_file("geo", RELAYS, "INTL=0.0.0.0/0", "", &f, "").unwrap();
        assert_eq!(g.classify(ip("203.0.113.10")), Some("INTL"));
        // file only (no inline) is a valid config
        let f2 = tmpfile("only", CHNROUTE);
        let g = RelayGeo::from_parts_with_file("geo", RELAYS, "", "", &f2, "").unwrap();
        assert_eq!(g.classify(ip("1.0.1.9")), Some("CN"));
        assert_eq!(g.classify(ip("8.8.8.8")), None);
        // nothing usable anywhere -> geo disabled (rotation)
        assert!(RelayGeo::from_parts_with_file("geo", RELAYS, "", "", &f, "").is_none());
        std::fs::remove_file(f).ok();
        std::fs::remove_file(f2).ok();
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

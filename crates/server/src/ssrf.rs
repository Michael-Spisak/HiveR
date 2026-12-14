//! Outbound URL policy for webhooks (OWASP API7). Only public https hosts. The address that was
//! checked is the address that is used, so DNS cannot change between check and connect.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use reqwest::Url;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SsrfError {
    #[error("blocked: bad url ({0})")]
    BadUrl(&'static str),
    #[error("blocked: {0} is not a public address")]
    NonPublic(IpAddr),
    #[error("blocked: cannot resolve host")]
    Resolve,
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()          // 169.254/16, includes cloud metadata 169.254.169.254
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || (o[0] == 100 && (o[1] & 0xc0) == 64)            // 100.64/10 CGNAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)         // 192.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18)            // 198.18/15 benchmarking
        || o[0] >= 240                                     // 240/4 reserved
        || o[0] == 0
}

pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_v4(v4);
            }
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00                // fc00::/7 unique local
                || (s[0] & 0xffc0) == 0xfe80                // fe80::/10 link-local
                || (s[0] == 0x2001 && s[1] == 0x0db8)       // documentation
                || (s[0] == 0x0064 && s[1] == 0xff9b)       // 64:ff9b::/96 NAT64
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0]) // discard-only
        }
    }
}

pub trait Resolver: Send + Sync {
    fn resolve(
        &self,
        host: &str,
        port: u16,
    ) -> impl Future<Output = std::io::Result<Vec<IpAddr>>> + Send;
}

pub struct SystemResolver;

impl Resolver for SystemResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, port))
            .await?
            .map(|a| a.ip())
            .collect())
    }
}

/// A URL that passed the policy, with the address to connect to.
#[derive(Debug)]
pub struct Target {
    pub url: Url,
    pub host: String,
    pub addr: SocketAddr,
}

/// Syntax rules only (no DNS). Used when an admin saves a webhook URL.
pub fn parse_url(raw: &str) -> Result<Url, SsrfError> {
    let url = Url::parse(raw).map_err(|_| SsrfError::BadUrl("unparsable"))?;
    if url.scheme() != "https" {
        return Err(SsrfError::BadUrl("https only"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SsrfError::BadUrl("credentials in url"));
    }
    if url.port().is_some_and(|p| p != 443) {
        return Err(SsrfError::BadUrl("port must be 443"));
    }
    if url.host_str().is_none() {
        return Err(SsrfError::BadUrl("no host"));
    }
    Ok(url)
}

/// Full check at send time. Every resolved address must be public: one private answer blocks the
/// host (DNS rebinding tricks often mix public and private records).
pub async fn check_url<R: Resolver>(raw: &str, resolver: &R) -> Result<Target, SsrfError> {
    let url = parse_url(raw)?;
    let host = url
        .host_str()
        .ok_or(SsrfError::BadUrl("no host"))?
        .trim_matches(['[', ']'])
        .to_owned();

    let ips: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => resolver
            .resolve(&host, 443)
            .await
            .map_err(|_| SsrfError::Resolve)?,
    };
    if ips.is_empty() {
        return Err(SsrfError::Resolve);
    }
    if let Some(bad) = ips.iter().find(|ip| is_blocked_ip(**ip)) {
        return Err(SsrfError::NonPublic(*bad));
    }
    Ok(Target {
        url,
        host,
        addr: SocketAddr::new(ips[0], 443),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fixed(HashMap<&'static str, Vec<IpAddr>>);
    impl Resolver for Fixed {
        async fn resolve(&self, host: &str, _: u16) -> std::io::Result<Vec<IpAddr>> {
            self.0
                .get(host)
                .cloned()
                .ok_or_else(|| std::io::Error::other("nxdomain"))
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn blocks_private_and_special_ranges() {
        for s in [
            "127.0.0.1",
            "127.8.8.8",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "240.0.0.1",
            "192.0.2.1",
            "203.0.113.5",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            "64:ff9b::7f00:1",
        ] {
            assert!(is_blocked_ip(ip(s)), "{s} should be blocked");
        }
    }

    #[test]
    fn allows_public_addresses() {
        for s in [
            "1.1.1.1",
            "8.8.8.8",
            "104.16.0.1",
            "172.32.0.1",
            "100.128.0.1",
            "198.20.0.1",
            "2606:4700::1111",
        ] {
            assert!(!is_blocked_ip(ip(s)), "{s} should be allowed");
        }
    }

    #[test]
    fn url_syntax_rules() {
        for bad in [
            "http://example.com/x",
            "ftp://example.com",
            "https://user:pw@example.com/",
            "https://example.com:8443/x",
            "https://",
            "not a url",
            "file:///etc/passwd",
            "https://example.com:80/",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
        assert!(parse_url("https://example.com/hook").is_ok());
        assert!(parse_url("https://example.com:443/hook").is_ok());
    }

    #[tokio::test]
    async fn refuses_ip_literals_that_are_private() {
        let r = Fixed(HashMap::new());
        for u in [
            "https://127.0.0.1/",
            "https://10.0.0.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/",
            "https://[::ffff:192.168.0.1]/",
        ] {
            assert!(
                matches!(check_url(u, &r).await, Err(SsrfError::NonPublic(_))),
                "{u}"
            );
        }
    }

    #[tokio::test]
    async fn refuses_hosts_that_resolve_to_private_addresses() {
        let r = Fixed(HashMap::from([
            ("evil.example.com", vec![ip("10.0.0.5")]),
            (
                "mixed.example.com",
                vec![ip("93.184.216.34"), ip("127.0.0.1")],
            ),
            ("good.example.com", vec![ip("93.184.216.34")]),
        ]));
        assert_eq!(
            check_url("https://evil.example.com/h", &r)
                .await
                .unwrap_err(),
            SsrfError::NonPublic(ip("10.0.0.5"))
        );
        assert!(
            check_url("https://mixed.example.com/h", &r).await.is_err(),
            "one bad record blocks"
        );
        assert_eq!(
            check_url("https://nope.example.com/h", &r)
                .await
                .unwrap_err(),
            SsrfError::Resolve
        );
        let t = check_url("https://good.example.com/h", &r).await.unwrap();
        assert_eq!(t.addr, SocketAddr::new(ip("93.184.216.34"), 443));
        assert_eq!(t.host, "good.example.com");
    }
}

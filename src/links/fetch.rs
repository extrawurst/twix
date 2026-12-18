//! The only place twix fetches URLs that users chose: submitted links, for their final URL and
//! title. The SSRF guard keeps it to public addresses on web ports, on every redirect hop too.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use url::Url;

use crate::links;

#[derive(Debug, Default)]
pub struct Fetched {
    /// Where redirects (short links etc.) ended up, if the fetch worked.
    pub final_url: Option<String>,
    pub title: Option<String>,
    pub error: Option<String>,
}

/// Editors choose what this client fetches: names resolve through `PublicOnly`, IP literals and
/// ports are checked on every hop.
#[allow(
    clippy::expect_used,
    reason = "fails only if the TLS backend can't initialize"
)]
pub fn fetch_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (compatible; twix/0.1; +https://twix.rustunit.com)")
        .timeout(Duration::from_secs(10))
        .no_proxy()
        .dns_resolver(PublicOnly)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if let Err(e) = fetchable(attempt.url()) {
                attempt.error(e)
            } else {
                attempt.follow()
            }
        }))
        .build()
        .expect("static client config")
}

/// Scheme, port and (for IP literals) address checks; DNS names are checked by `PublicOnly`.
fn fetchable(url: &Url) -> Result<(), &'static str> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http(s) links can be fetched");
    }
    if !matches!(url.port(), None | Some(80 | 443)) {
        return Err("only the standard web ports can be fetched");
    }
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(url::Host::Domain(_)) => return Ok(()),
        None => return Err("link has no host"),
    };
    if public_ip(ip) {
        Ok(())
    } else {
        Err("refusing to fetch a private address")
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || a >= 240 // reserved
                || (a == 100 && (64..128).contains(&b)) // CGNAT, also used inside clusters
                || (a == 192 && b == 0 && v4.octets()[2] == 0) // IETF protocol assignments
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            let v4_at = |i: usize| Ipv4Addr::new(o[i], o[i + 1], o[i + 2], o[i + 3]);
            // These forms reach the IPv4 address they embed.
            #[allow(clippy::match_same_arms, reason = "one arm per address form")]
            let embedded = match v6.segments() {
                [0x64, 0xff9b, 0, 0, 0, 0, ..] => Some(v4_at(12)), // NAT64
                [0x64, 0xff9b, 1, ..] => Some(Ipv4Addr::UNSPECIFIED), // local NAT64
                [0x2002, ..] => Some(v4_at(2)),                    // 6to4
                [0x2001, 0, ..] => Some(Ipv4Addr::UNSPECIFIED),    // Teredo
                [0, 0, 0, 0, 0, 0, ..] => Some(v4_at(12)),         // IPv4-compatible, ::1 and ::
                _ => v6.to_ipv4_mapped(),
            };
            if let Some(v4) = embedded {
                return public_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfec0 // site local
                || (first & 0xffc0) == 0xfe80) // link local
        }
    }
}

/// Resolves like the system does, then drops non-public addresses, so neither a name nor a
/// redirect can point the fetch at the cluster or the host.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| public_ip(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("refusing to fetch a private address".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Follows redirects and reads the page title. Reads into the body (at most 1.5 MiB) for the
/// post's own headline/`<h1>`; YouTube's `<title>` alone sits ~870 KB in.
pub async fn fetch(client: &reqwest::Client, url: &str) -> Fetched {
    // The redirect policy only sees later hops; the first one is checked here.
    if let Err(e) = Url::parse(url)
        .map_err(|_| "invalid link")
        .and_then(|u| fetchable(&u))
    {
        return Fetched {
            error: Some(e.into()),
            ..Default::default()
        };
    }
    let mut resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            // reqwest only says "error sending request"; the cause (e.g. our resolver) is deeper.
            let e = e.without_url();
            let root = std::iter::successors(Some(&e as &dyn std::error::Error), |e| e.source());
            return Fetched {
                error: root.last().map(ToString::to_string),
                ..Default::default()
            };
        }
    };
    let final_url = Some(resp.url().to_string());
    if !resp.status().is_success() {
        return Fetched {
            final_url,
            error: Some(format!("HTTP {}", resp.status())),
            ..Default::default()
        };
    }

    let mut body = Vec::new();
    while body.len() < 1536 * 1024 {
        match resp.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    let domain = resp.url().host_str().unwrap_or_default();
    Fetched {
        final_url,
        title: links::title(
            &String::from_utf8_lossy(&body),
            domain.trim_start_matches("www."),
        ),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_private_targets() {
        let ok = |u: &str| fetchable(&Url::parse(u).unwrap()).is_ok();
        assert!(ok("https://blog.rust-lang.org/"));
        assert!(ok("http://93.184.215.14/"));
        assert!(ok("http://[64:ff9b::5db8:d70e]/"));
        for bad in [
            "http://127.0.0.1/",
            "http://10.43.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[64:ff9b::a00:1]/",
            "http://[2002:7f00:1::1]/",
            "http://[64:ff9b:1::a00:1]/",
            "http://[::10.0.0.1]/",
            "http://[fec0::1]/",
            "http://[2001:0:4136:e378::1]/",
            "http://192.0.0.8/",
            "http://240.0.0.1/",
            "https://example.com:6443/",
            "ftp://example.com/",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }
}

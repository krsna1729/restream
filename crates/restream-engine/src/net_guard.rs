//! Address guards for HTTP clients that must not reach internal networks.
//!
//! Both HLS pull origins and browser push endpoints may be named by parties
//! that are not the server operator, so a name must not be allowed to resolve
//! into loopback, link-local (cloud metadata) or private ranges. The literal
//! check and the client's resolver share one rule, so a name and the address
//! it resolves to are judged the same way, and the client connects to the
//! checked address rather than resolving it twice.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Instant;

use reqwest::Url;
use url::Host;

use crate::resolver::{DEFAULT_RESOLVE_TIMEOUT, Resolver};

/// Whether `url`'s host is in an address range a guarded client must not
/// reach on its own: loopback, link-local (cloud metadata lives at
/// 169.254.169.254, 100.100.100.200, fd00:ec2::254 and their NAT64 forms),
/// carrier-grade NAT, the private and unique-local ranges, and the
/// `localhost` names.
///
/// The host comes from [`Url::host`], never from `host_str`: `host_str`
/// returns an IPv6 literal *bracketed* (`"[::1]"`), which parses as no address
/// at all, so a string guard would let every IPv6 loopback, link-local,
/// unique-local and v4-mapped target through.
///
/// A literal is what is decided here: a name that *resolves* to one of these
/// ranges is refused by the client's resolver ([`GuardedResolver`]), which
/// judges every answer by the same rule before any connection is made.
pub fn host_refused(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => ip_refused(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => ip_refused(IpAddr::V6(address)),
        Some(Host::Domain(name)) => localhost_name(name),
        None => false,
    }
}

/// Whether an address is in one of the refused ranges. The literal guard above
/// and the resolver below share it, so a name and the address it resolves to
/// are judged by one rule.
pub fn ip_refused(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => ipv4_refused(address),
        IpAddr::V6(address) => {
            let octets = address.octets();
            if octets[..6] == [0x00, 0x64, 0xff, 0x9b, 0x00, 0x01] {
                // Local-use NAT64 (RFC 8215): the embedded IPv4 address is
                // not well-known and must not be reachable from member input.
                return true;
            }
            match embedded_ipv4(address) {
                // ::ffff:a.b.c.d and the NAT64 prefix 64:ff9b::/96 both carry
                // an IPv4 address: the metadata endpoint can be reached that
                // way round too.
                Some(embedded) => ipv4_refused(embedded),
                None => {
                    address.is_loopback()
                        || address.is_unspecified()
                        // fe80::/10, link-local.
                        || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
                        // fc00::/7, unique local (fd00:ec2::254 is metadata too).
                        || (octets[0] & 0xfe) == 0xfc
                        // ff00::/8, multicast.
                        || octets[0] == 0xff
                        // 2001:db8::/32, documentation.
                        || (octets[0] == 0x20
                            && octets[1] == 0x01
                            && octets[2] == 0x0d
                            && octets[3] == 0xb8)
                }
            }
        }
    }
}

/// Resolves `host` on the process resolver and reports whether any answer is
/// in a refused range. `None` means the lookup failed or answered no address;
/// callers that cannot fail on a transient DNS error still have the guarded
/// client refuse a private answer at connection time.
pub async fn host_resolves_private(host: &str, port: u16) -> Option<bool> {
    let deadline = Instant::now() + DEFAULT_RESOLVE_TIMEOUT;
    match crate::resolver::shared()
        .resolve(host, port, deadline)
        .await
    {
        Ok(addresses) => Some(addresses.iter().any(|address| ip_refused(address.ip()))),
        Err(_) => None,
    }
}

/// The guarded client resolver. Every name the client connects to — an HLS
/// pull's source, variants, segments, maps and redirects, or a push
/// endpoint — resolves here, and a set of answers that is not entirely public
/// is refused unless the client explicitly allows private targets. The client
/// connects to the addresses returned, so the address checked is the address
/// connected to: a name cannot rebind between the check and the connect.
#[derive(Clone)]
pub struct GuardedResolver {
    resolver: Arc<Resolver>,
    allow_private: bool,
}

impl GuardedResolver {
    /// A resolver that refuses every private, loopback or link-local answer.
    pub fn public_only() -> Self {
        Self {
            resolver: crate::resolver::shared(),
            allow_private: false,
        }
    }

    pub(crate) fn on(resolver: Arc<Resolver>, allow_private: bool) -> Self {
        Self {
            resolver,
            allow_private,
        }
    }
}

/// A name the guarded resolver refused: it resolved into a refused range.
#[derive(Debug)]
pub struct PrivateTarget(pub(crate) String);

impl std::fmt::Display for PrivateTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} resolves to a private, loopback or link-local address",
            self.0
        )
    }
}

impl std::error::Error for PrivateTarget {}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let GuardedResolver {
            resolver,
            allow_private,
        } = self.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let deadline = Instant::now() + DEFAULT_RESOLVE_TIMEOUT;
            let addresses = resolver.resolve(&host, 0, deadline).await?;
            if !allow_private && addresses.iter().any(|address| ip_refused(address.ip())) {
                return Err(
                    Box::new(PrivateTarget(host)) as Box<dyn std::error::Error + Send + Sync>
                );
            }
            let addresses: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addresses)
        })
    }
}

/// The IPv4 address an IPv6 literal carries, when it carries one:
/// `::ffff:0:0/96` (v4-mapped) and `64:ff9b::/96` (the well-known NAT64
/// prefix, whose low 32 bits are the destination).
fn embedded_ipv4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return Some(mapped);
    }
    let octets = address.octets();
    if octets[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
        /* Well-known NAT64 64:ff9b::/96. */
        return Some(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }
    if octets[..12] == [0; 12] {
        /* Deprecated IPv4-compatible ::a.b.c.d; :: and ::1 reject below. */
        return Some(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }
    None
}

/// `localhost` in the forms a URL can carry it (RFC 6761): the name, the name
/// with a trailing dot, and any name under it.
fn localhost_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    name.eq_ignore_ascii_case("localhost")
        || name
            .rsplit_once('.')
            .is_some_and(|(_, label)| label.eq_ignore_ascii_case("localhost"))
}

fn ipv4_refused(address: Ipv4Addr) -> bool {
    let [first, second, third, _] = address.octets();
    if matches!(first, 0 | 10 | 127) || first >= 224 {
        return true;
    }
    match (first, second) {
        // 172.16.0.0/12 (RFC 1918) and 100.64.0.0/10 (RFC 6598 carrier-grade
        // NAT, where Alibaba Cloud's metadata endpoint 100.100.100.200 lives),
        // plus loopback-adjacent, link-local and benchmarking ranges.
        (100, 64..=127) | (169, 254) | (172, 16..=31) | (192, 168) | (198, 18 | 19) => true,
        // 192.0.0.0/24 IETF protocol assignments (including Oracle Cloud
        // metadata 192.0.0.192) and 192.0.2.0/24 documentation.
        (192, 0) => third == 0 || third == 2,
        // Documentation networks.
        (198, 51) => third == 100,
        (203, 0) => third == 113,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_purpose_ranges_are_refused_directly() {
        for address in [
            "192.0.0.192",
            "198.18.0.1",
            "198.19.255.255",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "ff02::1",
            "2001:db8::1",
            "::ffff:192.0.0.192",
            "::192.0.0.192",
            "64:ff9b:1::127.0.0.1",
        ] {
            let ip: IpAddr = address.parse().expect("test address");
            assert!(ip_refused(ip), "{address} must be refused");
        }
        for address in ["93.184.216.34", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = address.parse().expect("test address");
            assert!(!ip_refused(ip), "{address} must remain allowed");
        }
    }

    fn refused(url: &str) -> bool {
        host_refused(&Url::parse(url).expect("test URL parses"))
    }

    #[test]
    fn literal_private_hosts_and_alternate_numeric_forms_are_refused() {
        for url in [
            "https://localhost/x",
            "https://localhost./x",
            "https://sub.localhost/x",
            "https://127.0.0.1/x",
            "https://127.1/x",
            "https://2130706433/x",
            "https://0x7f000001/x",
            "https://0177.0.0.1/x",
            "https://169.254.169.254/x",
            "https://0xa9fea9fe/x",
            "https://10.0.0.1/x",
            "https://172.16.0.1/x",
            "https://192.168.1.1/x",
            "https://100.100.100.200/x",
            "https://[::1]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://[fe80::1]/x",
            "https://[fd00:ec2::254]/x",
            "https://[64:ff9b::169.254.169.254]/x",
            "https://192.0.0.192/x",
            "https://198.18.0.1/x",
            "https://192.0.2.1/x",
            "https://198.51.100.1/x",
            "https://203.0.113.1/x",
            "https://224.0.0.1/x",
            "https://240.0.0.1/x",
            "https://255.255.255.255/x",
            "https://[ff02::1]/x",
            "https://[2001:db8::1]/x",
            "https://[64:ff9b::127.0.0.1]/x",
            "https://[64:ff9b:1::127.0.0.1]/x",
        ] {
            assert!(refused(url), "{url}");
        }
        for url in [
            "https://93.184.216.34/x",
            "https://fcm.googleapis.com/x",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
        ] {
            assert!(!refused(url), "{url}");
        }
    }
}

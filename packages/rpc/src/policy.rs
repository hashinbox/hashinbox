//! Outbound RPC address policy: allows any host ([`Policy::Any`], self-hosted)
//! or public internet destinations only ([`Policy::Public`], multitenant),
//! validating both URL literals and DNS resolution inside the HTTP connector to
//! prevent SSRF and TOCTTOU DNS rebinding.

use std::{
    error::Error as StdError,
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use error::{bail, ensure};
use http::HeaderMap;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::{Error, Url};

/// Generic error message for any blocked endpoint address: never reveals
/// resolved private IPs or internal topology.
const BLOCKED_MESSAGE: &str = "JSON-RPC endpoint address is not allowed";

/// Which network addresses an outbound RPC HTTP client may contact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Any HTTP or HTTPS host (including loopback and private LAN nodes).
    #[default]
    Any,
    /// Public internet hosts only: rejects loopback, RFC 1918 private,
    /// link-local / cloud IMDS, CGNAT, ULA, documentation, multicast,
    /// reserved, IPv4-mapped IPv6, NAT64, `localhost`, and dotless hostnames
    /// both in URL literals and after DNS resolution.
    Public,
}

impl Policy {
    /// Validates `url` syntactically against this policy without performing
    /// network I/O.
    ///
    /// This check is required in addition to DNS-time filtering because
    /// `hyper-util`'s connector dials IP literals directly without invoking a
    /// custom [`Resolve`] implementation.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when the scheme is not `http`/`https`
    /// or `self` is [`Policy::Public`] and the host is non-public, `localhost`,
    /// or dotless.
    pub fn check_url(self, url: &url::Url) -> Result<(), Error> {
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            Error::InvalidConfiguration("JSON-RPC endpoint scheme must be http or https".into())
        );
        if self == Self::Any {
            return Ok(());
        }
        match url.host() {
            Some(url::Host::Ipv4(ip)) => {
                ensure!(
                    is_public_ip(IpAddr::V4(ip)),
                    Error::InvalidConfiguration(BLOCKED_MESSAGE.into())
                );
            }
            Some(url::Host::Ipv6(ip)) => {
                ensure!(
                    is_public_ip(IpAddr::V6(ip)),
                    Error::InvalidConfiguration(BLOCKED_MESSAGE.into())
                );
            }
            Some(url::Host::Domain(domain)) => {
                // Defensive check against URL-vs-connector parser differentials
                // (`hyper-util::SocketAddrs::try_parse` strips `[` / `]`).
                if let Ok(ip) = domain.trim_matches(['[', ']']).parse::<IpAddr>() {
                    ensure!(
                        is_public_ip(ip),
                        Error::InvalidConfiguration(BLOCKED_MESSAGE.into())
                    );
                    return Ok(());
                }
                let host = domain.trim_end_matches('.').to_ascii_lowercase();
                ensure!(
                    !host.is_empty()
                        && host != "localhost"
                        && !host.ends_with(".localhost")
                        && host.contains('.'),
                    Error::InvalidConfiguration(BLOCKED_MESSAGE.into())
                );
            }
            None => bail!(Error::InvalidConfiguration(BLOCKED_MESSAGE.into())),
        }
        Ok(())
    }

    /// Builds a `reqwest::Client` configured for `url` under this policy:
    /// proxy environment variables are always ignored (`.no_proxy()`), HTTP
    /// redirects are always disabled, and [`Policy::Public`] enforces
    /// [`Self::check_url`] plus connect-time DNS filtering.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when `url` is disallowed or the client
    /// cannot be constructed.
    pub fn client(
        self,
        url: &Url,
        headers: HeaderMap,
        timeout: Duration,
    ) -> Result<reqwest::Client, Error> {
        #[cfg(feature = "testing")]
        {
            self.build_client(url, headers, timeout, None)
        }
        #[cfg(not(feature = "testing"))]
        {
            self.build_client(url, headers, timeout)
        }
    }

    /// Builds a `reqwest::Client` using a custom DNS resolver (wrapped by the
    /// fail-closed public filter under [`Policy::Public`]) for deterministic
    /// SSRF and DNS-rebinding tests.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when `url` is disallowed or the client
    /// cannot be constructed.
    #[cfg(feature = "testing")]
    pub fn client_with_resolver(
        self,
        url: &Url,
        headers: HeaderMap,
        timeout: Duration,
        resolver: Arc<dyn Resolve>,
    ) -> Result<reqwest::Client, Error> {
        self.build_client(url, headers, timeout, Some(resolver))
    }

    fn build_client(
        self,
        url: &Url,
        headers: HeaderMap,
        timeout: Duration,
        #[cfg(feature = "testing")] custom_resolver: Option<Arc<dyn Resolve>>,
    ) -> Result<reqwest::Client, Error> {
        self.check_url(&url.node)?;
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        #[cfg(feature = "testing")]
        match (self, custom_resolver) {
            (Self::Public, None) => {
                builder = builder.dns_resolver(Arc::new(PublicResolver::system()));
            }
            (Self::Public, Some(resolver)) => {
                builder = builder.dns_resolver(Arc::new(PublicResolver::custom(resolver)));
            }
            (Self::Any, Some(resolver)) => {
                builder = builder.dns_resolver(Arc::new(PassthroughResolver(resolver)));
            }
            (Self::Any, None) => {}
        }
        #[cfg(not(feature = "testing"))]
        if self == Self::Public {
            builder = builder.dns_resolver(Arc::new(PublicResolver::system()));
        }
        builder.build().map_err(|_| {
            Error::InvalidConfiguration("JSON-RPC HTTP client could not be built".into())
        })
    }

    /// Whether `error` failed because [`Policy::Public`] rejected a resolved
    /// non-public IP address at connect time.
    #[must_use]
    pub fn is_blocked_error(error: &reqwest::Error) -> bool {
        let mut current: Option<&(dyn StdError + 'static)> = Some(error);
        while let Some(err) = current {
            if err.is::<BlockedAddress>() {
                return true;
            }
            current = err.source();
        }
        false
    }
}

/// Returns `true` only for globally routable public IP addresses (RFC 6890,
/// RFC 8190, RFC 9637).
///
/// IPv4 rejects unspecified/this-network (`0.0.0.0/8`), RFC 1918 private,
/// CGNAT (`100.64.0.0/10`), loopback (`127.0.0.0/8`), link-local / AWS IMDS
/// (`169.254.0.0/16`), IETF protocol assignments (`192.0.0.0/24`),
/// documentation (`192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`),
/// deprecated 6to4 relay (`192.88.99.0/24`), benchmarking (`198.18.0.0/15`),
/// multicast (`224.0.0.0/4`), and reserved/broadcast (`240.0.0.0/4`).
///
/// IPv6 uses a fail-closed allowlist of Global Unicast (`2000::/3`) minus
/// special-purpose blocks (`2001::/23`, `2001:db8::/32`, `2002::/16`,
/// `3fff::/20`), thereby rejecting loopback, unspecified, IPv4-mapped, NAT64,
/// ULA (including AWS IPv6 IMDS `fd00:ec2::254`), link-local, site-local, and
/// multicast addresses.
#[must_use]
pub const fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

const fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let this_network = o[0] == 0;
    let cgnat = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
    let ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
    let relay_6to4 = o[0] == 192 && o[1] == 88 && o[2] == 99;
    let benchmarking = o[0] == 198 && (o[1] & 0xfe) == 18;
    let reserved_or_broadcast = o[0] >= 240;

    !(this_network
        || ip.is_private()
        || cgnat
        || ip.is_loopback()
        || ip.is_link_local()
        || ietf_protocol
        || ip.is_documentation()
        || relay_6to4
        || benchmarking
        || ip.is_multicast()
        || reserved_or_broadcast)
}

const fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let global_unicast = (s[0] & 0xe000) == 0x2000;
    if !global_unicast {
        return false;
    }
    let ietf_2001 = s[0] == 0x2001 && s[1] <= 0x01ff;
    let documentation_2001 = s[0] == 0x2001 && s[1] == 0x0db8;
    let deprecated_6to4 = s[0] == 0x2002;
    let documentation_3fff = s[0] == 0x3fff && (s[1] & 0xf000) == 0;

    !(ietf_2001 || documentation_2001 || deprecated_6to4 || documentation_3fff)
}

/// Marker error emitted by [`PublicResolver`] when DNS resolves to any
/// non-public IP address.
#[derive(Debug)]
struct BlockedAddress;

impl fmt::Display for BlockedAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(BLOCKED_MESSAGE)
    }
}

impl StdError for BlockedAddress {}

#[cfg(feature = "testing")]
struct PassthroughResolver(Arc<dyn Resolve>);

#[cfg(feature = "testing")]
impl Resolve for PassthroughResolver {
    fn resolve(&self, name: Name) -> Resolving {
        self.0.resolve(name)
    }
}

enum ResolverInner {
    System,
    #[cfg(feature = "testing")]
    Custom(Arc<dyn Resolve>),
}

/// Fail-closed DNS resolver that rejects a lookup if any returned address is
/// not globally routable ([`is_public_ip`]).
struct PublicResolver {
    inner: ResolverInner,
}

impl PublicResolver {
    const fn system() -> Self {
        Self {
            inner: ResolverInner::System,
        }
    }

    #[cfg(feature = "testing")]
    fn custom(resolver: Arc<dyn Resolve>) -> Self {
        Self {
            inner: ResolverInner::Custom(resolver),
        }
    }
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        match &self.inner {
            ResolverInner::System => {
                let host = name.as_str().to_owned();
                Box::pin(async move {
                    let addrs: Vec<SocketAddr> =
                        tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
                    filter_public(addrs)
                })
            }
            #[cfg(feature = "testing")]
            ResolverInner::Custom(inner) => {
                let lookup = inner.resolve(name);
                Box::pin(async move {
                    let addrs: Vec<SocketAddr> = lookup.await?.collect();
                    filter_public(addrs)
                })
            }
        }
    }
}

fn filter_public(addrs: Vec<SocketAddr>) -> Result<Addrs, Box<dyn StdError + Send + Sync>> {
    if addrs.is_empty() {
        return Err(Box::new(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no addresses resolved for host",
        )));
    }
    if addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(Box::new(BlockedAddress));
    }
    Ok(Box::new(addrs.into_iter()))
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::{Policy, is_public_ip};

    #[test]
    fn ipv4_boundaries_are_classified_strictly() {
        let non_public = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.0",
            "10.255.255.255",
            "100.64.0.0",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.0.1",
            "169.254.169.254",
            "172.16.0.0",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ];
        for ip in non_public {
            assert!(!is_public_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }

        let public = [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "198.20.0.1",
        ];
        for ip in public {
            assert!(is_public_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
    }

    #[test]
    fn ipv6_boundaries_are_classified_strictly() {
        let non_public = [
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:1.1.1.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:db8::1",
            "2002:a9fe:a9fe::1",
            "3fff::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ];
        for ip in non_public {
            assert!(!is_public_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }

        let public = [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001::1",
        ];
        for ip in public {
            assert!(is_public_ip(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
    }

    #[test]
    fn check_url_rejects_obfuscated_private_literals_localhost_and_dotless_hosts() {
        let blocked = [
            "http://127.0.0.1:8545/",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://127.0.0.1./",
            "http://0.0.0.0/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1:8545/",
            "http://[::1]:8545/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fd00:ec2::254]/",
            "http://[64:ff9b::169.254.169.254]/",
            "http://localhost:8545/",
            "http://LOCALHOST./",
            "http://a.localhost/",
            "http://postgres:5432/",
            "http://server:3000/",
            "ftp://1.1.1.1/",
        ];
        for raw in blocked {
            let parsed = url::Url::parse(raw).unwrap();
            assert!(Policy::Public.check_url(&parsed).is_err(), "{raw}");
        }
        // Self-hosted allows loopback and private URLs, still rejecting non-http schemes.
        assert!(
            Policy::Any
                .check_url(&url::Url::parse("http://127.0.0.1:8545/").unwrap())
                .is_ok()
        );
        assert!(
            Policy::Any
                .check_url(&url::Url::parse("ftp://1.1.1.1/").unwrap())
                .is_err()
        );
    }

    #[test]
    fn all_seeded_public_urls_pass_public_policy() {
        let seeded = [
            "https://ethereum-sepolia-rpc.publicnode.com",
            "https://ethereum-rpc.publicnode.com",
            "https://bsc-testnet-rpc.publicnode.com",
            "https://bsc-rpc.publicnode.com",
            "https://api.devnet.solana.com",
            "https://api.mainnet-beta.solana.com",
            "https://nile.trongrid.io",
            "https://tron-rpc.publicnode.com",
            "https://api.trongrid.io",
            "https://api.zan.top/public/btc-mainnet",
            "http://1.1.1.1:8545/",
            "http://[2606:4700:4700::1111]:8545/",
        ];
        for raw in seeded {
            let parsed = url::Url::parse(raw).unwrap();
            assert!(Policy::Public.check_url(&parsed).is_ok(), "{raw}");
        }
    }
}

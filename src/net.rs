//! The one HTTP client policy downloads share.

/// A client bounded by stall, not by total time: connecting must succeed
/// within 15 seconds and silence between bytes may last at most 30, but a
/// slow, healthy transfer may take as long as it needs.
///
/// The stall bounds matter more than they look: these requests run under the
/// tray's modal progress dialogs, which cannot be closed until the worker
/// finishes — with no read timeout a half-open socket kept the whole tray
/// hostage until the OS TCP keepalive gave up, hours later.
///
/// The deliberate exception is the update *check* (`update::github::check`),
/// which fetches one small JSON document and uses a plain total timeout —
/// a check that cannot finish quickly should fail quickly.
pub fn stall_bounded_client() -> reqwest::Result<reqwest::Client> {
    stall_bounded_builder().build()
}

/// As `stall_bounded_client`, over IPv4 when the host has it. For YouTube
/// downloads: a stream URL only plays from the address the sidecar asked
/// from, and the sidecar asks over IPv4 whenever the host has it.
pub fn stall_bounded_client_ipv4() -> reqwest::Result<reqwest::Client> {
    stall_bounded_builder().dns_resolver(std::sync::Arc::new(PreferIpv4)).build()
}

pub(crate) fn stall_bounded_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("tt-spotify-bot/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
}

/// A client builder that connects over IPv4 when the host has it.
///
/// YouTube places some hosts' IPv6 ranges in a region it does not serve while
/// their IPv4 works: YouTube Music says "not available in your area", searches
/// come back empty and every video is "not available". IPv6 addresses are
/// dropped rather than put last, or a slow IPv4 connect lets happy eyeballs
/// race IPv6 and win. An IPv6-only host keeps them.
pub fn ipv4_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().dns_resolver(std::sync::Arc::new(PreferIpv4))
}

/// Whether the host has a route to the IPv4 internet. Connecting a UDP socket
/// only consults the routing table; nothing is sent.
pub fn has_ipv4_route() -> bool {
    std::net::UdpSocket::bind(("0.0.0.0", 0))
        .and_then(|s| s.connect(("8.8.8.8", 53)))
        .is_ok()
}

struct PreferIpv4;

impl reqwest::dns::Resolve for PreferIpv4 {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let addrs = ipv4_only(addrs, has_ipv4_route());
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Only the IPv4 addresses when the host can reach them and the name has any;
/// otherwise every address, in resolver order.
fn ipv4_only(
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
    host_has_ipv4: bool,
) -> Vec<std::net::SocketAddr> {
    let addrs: Vec<_> = addrs.into_iter().collect();
    if host_has_ipv4 && addrs.iter().any(|a| a.is_ipv4()) {
        addrs.into_iter().filter(|a| a.is_ipv4()).collect()
    } else {
        addrs
    }
}

#[cfg(test)]
mod tests {
    fn addrs(list: &[&str]) -> Vec<std::net::SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    fn shown(addrs: Vec<std::net::SocketAddr>) -> Vec<String> {
        addrs.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_host_with_ipv4_uses_only_the_ipv4_addresses() {
        let got = super::ipv4_only(addrs(&["[2a00::1]:0", "1.1.1.1:0", "[2a00::2]:0", "2.2.2.2:0"]), true);
        assert_eq!(shown(got), ["1.1.1.1:0", "2.2.2.2:0"]);
    }

    #[test]
    fn an_ipv6_only_host_keeps_every_address() {
        let got = super::ipv4_only(addrs(&["[2a00::1]:0", "1.1.1.1:0"]), false);
        assert_eq!(shown(got), ["[2a00::1]:0", "1.1.1.1:0"]);
    }

    #[test]
    fn a_name_with_only_ipv6_addresses_still_resolves() {
        let got = super::ipv4_only(addrs(&["[2a00::1]:0", "[2a00::2]:0"]), true);
        assert_eq!(shown(got), ["[2a00::1]:0", "[2a00::2]:0"]);
    }
}

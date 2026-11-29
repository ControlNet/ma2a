use std::net::{IpAddr, SocketAddr};

/// Socket mode of a native IPv6 wildcard (`[::]`) TCP listener from `IPV6_V6ONLY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ipv6WildcardMode {
    DualStack,
    Ipv6Only,
}

impl Ipv6WildcardMode {
    pub(crate) const fn from_only_v6(only_v6: bool) -> Self {
        if only_v6 {
            Self::Ipv6Only
        } else {
            Self::DualStack
        }
    }
}

/// Listener address paired with its socket `IPV6_V6ONLY` mode when binding `[::]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListenerEndpoint {
    addr: SocketAddr,
    ipv6_wildcard: Option<Ipv6WildcardMode>,
}

impl ListenerEndpoint {
    pub(crate) const fn new(addr: SocketAddr, ipv6_wildcard: Option<Ipv6WildcardMode>) -> Self {
        Self {
            addr,
            ipv6_wildcard,
        }
    }

    const fn is_known_dual_stack(self) -> bool {
        matches!(self.ipv6_wildcard, Some(Ipv6WildcardMode::DualStack))
    }
}

pub(crate) fn ipv6_wildcard_mode<Fd: rustix::fd::AsFd>(
    addr: SocketAddr,
    socket: Fd,
) -> Option<Ipv6WildcardMode> {
    match addr.ip().to_canonical() {
        IpAddr::V6(v6) if v6.is_unspecified() => rustix::net::sockopt::ipv6_v6only(socket)
            .ok()
            .map(Ipv6WildcardMode::from_only_v6),
        _ => None,
    }
}

pub(crate) fn probe_proposed_ipv6_wildcard_mode(addr: SocketAddr) -> Option<Ipv6WildcardMode> {
    match addr.ip().to_canonical() {
        IpAddr::V6(v6) if v6.is_unspecified() => {
            let socket = tokio::net::TcpSocket::new_v6().ok()?;
            ipv6_wildcard_mode(addr, &socket)
        }
        _ => None,
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
pub(crate) fn probe_proposed_ipv6_wildcard_mode_with(
    addr: SocketAddr,
    override_only_v6: Option<bool>,
) -> Option<Ipv6WildcardMode> {
    match addr.ip().to_canonical() {
        IpAddr::V6(v6) if v6.is_unspecified() => override_only_v6.map_or_else(
            || probe_proposed_ipv6_wildcard_mode(addr),
            |only_v6| Some(Ipv6WildcardMode::from_only_v6(only_v6)),
        ),
        _ => None,
    }
}

const fn ipv6_scope_id(addr: SocketAddr) -> u32 {
    match addr {
        SocketAddr::V6(v6) => v6.scope_id(),
        SocketAddr::V4(_) => 0,
    }
}

pub(crate) fn listeners_conflict(bound: ListenerEndpoint, desired: ListenerEndpoint) -> bool {
    use IpAddr::{V4, V6};
    if desired.addr.port() == 0 || bound.addr.port() != desired.addr.port() {
        return false;
    }
    match (
        bound.addr.ip().to_canonical(),
        desired.addr.ip().to_canonical(),
    ) {
        (V6(a), V6(b)) if a == b => {
            !a.is_unicast_link_local()
                || ipv6_scope_id(bound.addr) == 0
                || ipv6_scope_id(desired.addr) == 0
                || ipv6_scope_id(bound.addr) == ipv6_scope_id(desired.addr)
        }
        (V4(a), V4(b)) if a == b => true,
        (V6(a), V6(b)) => a.is_unspecified() || b.is_unspecified(),
        (V6(v6), V4(_)) => v6.is_unspecified() && bound.is_known_dual_stack(),
        (V4(_), V6(v6)) => v6.is_unspecified() && desired.is_known_dual_stack(),
        (V4(a), V4(b)) => a.is_unspecified() || b.is_unspecified(),
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn find_bindable_link_local_pair() -> Option<(std::net::Ipv6Addr, u32, u32)> {
    let table = std::fs::read_to_string("/proc/net/if_inet6").ok()?;
    for line in table.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hex_addr), Some(hex_index)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(bits), Ok(scope_id)) = (
            u128::from_str_radix(hex_addr, 16),
            u32::from_str_radix(hex_index, 16),
        ) else {
            continue;
        };
        let ip = std::net::Ipv6Addr::from(bits);
        if !ip.is_unicast_link_local() || scope_id == 0 {
            continue;
        }
        if std::net::TcpListener::bind(std::net::SocketAddrV6::new(ip, 0, 0, scope_id)).is_err() {
            continue;
        }
        let Some(other_scope) = (1_u32..=u32::MAX).find(|&candidate| {
            candidate != scope_id
                && std::net::TcpListener::bind(std::net::SocketAddrV6::new(ip, 0, 0, candidate))
                    .is_err()
        }) else {
            continue;
        };
        return Some((ip, scope_id, other_scope));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};

    use super::{
        Ipv6WildcardMode, ListenerEndpoint, ipv6_wildcard_mode, listeners_conflict,
        probe_proposed_ipv6_wildcard_mode,
    };

    fn addr(text: &str) -> SocketAddr {
        text.parse().expect("valid socket")
    }

    fn endpoint(text: &str, mode: Ipv6WildcardMode) -> ListenerEndpoint {
        ListenerEndpoint::new(addr(text), Some(mode))
    }

    #[test]
    fn listeners_conflict_detects_bound_ephemeral_and_same_family_overlaps() {
        for mode in [Ipv6WildcardMode::DualStack, Ipv6WildcardMode::Ipv6Only] {
            for (bound, desired) in [
                ("127.0.0.1:8443", "127.0.0.1:8443"),
                ("0.0.0.0:8443", "127.0.0.1:8443"),
                ("127.0.0.1:8443", "0.0.0.0:8443"),
                ("[::ffff:127.0.0.1]:8443", "127.0.0.1:8443"),
                ("[::ffff:0.0.0.0]:8443", "127.0.0.1:8443"),
                ("127.0.0.1:8443", "[::ffff:0.0.0.0]:8443"),
                ("[::ffff:0.0.0.0]:8443", "[::ffff:127.0.0.1]:8443"),
                ("[::ffff:127.0.0.1]:8443", "[::ffff:0.0.0.0]:8443"),
                ("[::]:8443", "[::]:8443"),
                ("[::]:8443", "[::1]:8443"),
                ("[::1]:8443", "[::]:8443"),
            ] {
                assert!(
                    listeners_conflict(endpoint(bound, mode), endpoint(desired, mode)),
                    "expected conflict for {bound} -> {desired}"
                );
            }
            for (bound, desired) in [
                ("127.0.0.1:8443", "127.0.0.1:0"),
                ("127.0.0.1:8443", "127.0.0.2:8443"),
                ("0.0.0.0:8443", "127.0.0.1:8444"),
                ("[::ffff:0.0.0.0]:8443", "[::1]:8443"),
                ("[::1]:8443", "[::ffff:0.0.0.0]:8443"),
                ("0.0.0.0:8443", "[::1]:8443"),
                ("[::1]:8443", "0.0.0.0:8443"),
            ] {
                assert!(
                    !listeners_conflict(endpoint(bound, mode), endpoint(desired, mode)),
                    "expected no conflict for {bound} -> {desired}"
                );
            }
        }
    }

    #[test]
    fn native_ipv6_wildcard_overlap_uses_each_listeners_own_socket_mode() {
        let ipv4_addrs = [
            "127.0.0.1:8443",
            "0.0.0.0:8443",
            "[::ffff:0.0.0.0]:8443",
            "[::ffff:127.0.0.1]:8443",
        ];
        for ipv4 in ipv4_addrs {
            // Running [::] uses bound socket mode regardless of proposed mode.
            assert!(listeners_conflict(
                endpoint("[::]:8443", Ipv6WildcardMode::DualStack),
                endpoint(ipv4, Ipv6WildcardMode::Ipv6Only),
            ));
            assert!(!listeners_conflict(
                endpoint("[::]:8443", Ipv6WildcardMode::Ipv6Only),
                endpoint(ipv4, Ipv6WildcardMode::DualStack),
            ));
            // Proposed [::] uses proposed socket mode regardless of running mode.
            assert!(listeners_conflict(
                endpoint(ipv4, Ipv6WildcardMode::Ipv6Only),
                endpoint("[::]:8443", Ipv6WildcardMode::DualStack),
            ));
            assert!(!listeners_conflict(
                endpoint(ipv4, Ipv6WildcardMode::DualStack),
                endpoint("[::]:8443", Ipv6WildcardMode::Ipv6Only),
            ));
        }

        let socket = tokio::net::TcpSocket::new_v6().expect("ipv6 socket");
        let expected = rustix::net::sockopt::ipv6_v6only(&socket)
            .map(Ipv6WildcardMode::from_only_v6)
            .ok();
        assert_eq!(ipv6_wildcard_mode(addr("[::]:8443"), &socket), expected);
        assert_eq!(
            probe_proposed_ipv6_wildcard_mode(addr("[::]:8443")),
            expected
        );
        assert_eq!(
            probe_proposed_ipv6_wildcard_mode(addr("127.0.0.1:8443")),
            None
        );
        assert!(!listeners_conflict(
            ListenerEndpoint::new(addr("[::]:8443"), None),
            ListenerEndpoint::new(addr("127.0.0.1:8443"), None),
        ));
    }

    #[test]
    fn link_local_ipv6_overlap_distinguishes_nonzero_scopes() {
        let a: Ipv6Addr = "fe80::1234".parse().expect("valid link-local IPv6");
        let b: Ipv6Addr = "fe80::5678".parse().expect("valid link-local IPv6");
        let scoped = |ip: Ipv6Addr, scope_id: u32, mode: Ipv6WildcardMode| {
            ListenerEndpoint::new(
                SocketAddr::V6(SocketAddrV6::new(ip, 8443, 0, scope_id)),
                Some(mode),
            )
        };
        for mode in [Ipv6WildcardMode::DualStack, Ipv6WildcardMode::Ipv6Only] {
            for (bound, desired) in [
                (scoped(a, 2, mode), scoped(a, 3, mode)),
                (scoped(a, 2, mode), scoped(b, 2, mode)),
            ] {
                assert!(!listeners_conflict(bound, desired));
            }
            for (bound, desired) in [
                (scoped(a, 2, mode), scoped(a, 2, mode)),
                (scoped(a, 0, mode), scoped(a, 2, mode)),
                (scoped(a, 2, mode), scoped(a, 0, mode)),
                (endpoint("[::]:8443", mode), scoped(a, 2, mode)),
                (scoped(a, 2, mode), endpoint("[::]:8443", mode)),
                (
                    scoped(Ipv6Addr::LOCALHOST, 2, mode),
                    scoped(Ipv6Addr::LOCALHOST, 3, mode),
                ),
            ] {
                assert!(listeners_conflict(bound, desired));
            }
        }
    }
}

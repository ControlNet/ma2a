use std::net::{IpAddr, SocketAddr};

/// Effective socket mode of a native IPv6 wildcard (`[::]`) TCP listener bound with OS defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ipv6WildcardMode {
    DualStack,
    Ipv6Only,
}

pub(crate) fn listeners_conflict(bound: SocketAddr, desired: SocketAddr) -> bool {
    listeners_conflict_for(bound, desired, effective_ipv6_wildcard_mode)
}

fn listeners_conflict_for(
    bound: SocketAddr,
    desired: SocketAddr,
    ipv6_wildcard: fn() -> Ipv6WildcardMode,
) -> bool {
    use IpAddr::{V4, V6};
    if desired.port() == 0 || bound.port() != desired.port() {
        return false;
    }
    match (bound.ip().to_canonical(), desired.ip().to_canonical()) {
        (a, b) if a == b => true,
        (V6(a), V6(b)) => a.is_unspecified() || b.is_unspecified(),
        (V6(v6), V4(_)) | (V4(_), V6(v6)) => {
            v6.is_unspecified() && ipv6_wildcard() == Ipv6WildcardMode::DualStack
        }
        (V4(a), V4(b)) => a.is_unspecified() || b.is_unspecified(),
    }
}

#[cfg(any(
    windows,
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const fn effective_ipv6_wildcard_mode() -> Ipv6WildcardMode {
    Ipv6WildcardMode::Ipv6Only
}

#[cfg(target_os = "linux")]
fn effective_ipv6_wildcard_mode() -> Ipv6WildcardMode {
    match std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only") {
        Ok(value) if value.trim() == "1" => Ipv6WildcardMode::Ipv6Only,
        _ => Ipv6WildcardMode::DualStack,
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
const fn effective_ipv6_wildcard_mode() -> Ipv6WildcardMode {
    Ipv6WildcardMode::DualStack
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::{
        Ipv6WildcardMode, effective_ipv6_wildcard_mode, listeners_conflict, listeners_conflict_for,
    };

    const fn dual_stack() -> Ipv6WildcardMode {
        Ipv6WildcardMode::DualStack
    }

    const fn ipv6_only() -> Ipv6WildcardMode {
        Ipv6WildcardMode::Ipv6Only
    }

    fn addr(text: &str) -> SocketAddr {
        text.parse().expect("valid socket")
    }

    #[test]
    fn listeners_conflict_detects_bound_ephemeral_and_same_family_overlaps() {
        for mode in [dual_stack as fn() -> Ipv6WildcardMode, ipv6_only] {
            assert!(listeners_conflict_for(
                addr("127.0.0.1:8443"),
                addr("127.0.0.1:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("0.0.0.0:8443"),
                addr("127.0.0.1:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("127.0.0.1:8443"),
                addr("0.0.0.0:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::ffff:127.0.0.1]:8443"),
                addr("127.0.0.1:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::ffff:0.0.0.0]:8443"),
                addr("127.0.0.1:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("127.0.0.1:8443"),
                addr("[::ffff:0.0.0.0]:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::ffff:0.0.0.0]:8443"),
                addr("[::ffff:127.0.0.1]:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::ffff:127.0.0.1]:8443"),
                addr("[::ffff:0.0.0.0]:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::]:8443"),
                addr("[::]:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::]:8443"),
                addr("[::1]:8443"),
                mode
            ));
            assert!(listeners_conflict_for(
                addr("[::1]:8443"),
                addr("[::]:8443"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("127.0.0.1:8443"),
                addr("127.0.0.1:0"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("127.0.0.1:8443"),
                addr("127.0.0.2:8443"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("0.0.0.0:8443"),
                addr("127.0.0.1:8444"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("[::ffff:0.0.0.0]:8443"),
                addr("[::1]:8443"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("[::1]:8443"),
                addr("[::ffff:0.0.0.0]:8443"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("0.0.0.0:8443"),
                addr("[::1]:8443"),
                mode
            ));
            assert!(!listeners_conflict_for(
                addr("[::1]:8443"),
                addr("0.0.0.0:8443"),
                mode
            ));
        }
    }

    #[test]
    fn native_ipv6_wildcard_overlap_with_ipv4_follows_socket_mode() {
        let pairs = [
            ("[::]:8443", "127.0.0.1:8443"),
            ("127.0.0.1:8443", "[::]:8443"),
            ("[::]:8443", "0.0.0.0:8443"),
            ("0.0.0.0:8443", "[::]:8443"),
            ("[::]:8443", "[::ffff:0.0.0.0]:8443"),
            ("[::ffff:0.0.0.0]:8443", "[::]:8443"),
            ("[::]:8443", "[::ffff:127.0.0.1]:8443"),
            ("[::ffff:127.0.0.1]:8443", "[::]:8443"),
        ];
        for (bound, desired) in pairs {
            assert!(
                listeners_conflict_for(addr(bound), addr(desired), dual_stack),
                "expected dual-stack conflict for {bound} -> {desired}"
            );
            assert!(
                !listeners_conflict_for(addr(bound), addr(desired), ipv6_only),
                "expected IPv6-only disjointness for {bound} -> {desired}"
            );
        }
        let host_conflicts = effective_ipv6_wildcard_mode() == Ipv6WildcardMode::DualStack;
        assert_eq!(
            listeners_conflict(addr("[::]:8443"), addr("127.0.0.1:8443")),
            host_conflicts
        );
        assert_eq!(
            listeners_conflict(addr("127.0.0.1:8443"), addr("[::]:8443")),
            host_conflicts
        );
    }
}

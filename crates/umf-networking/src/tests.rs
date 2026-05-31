//! Unit tests for the `umf-networking` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;

#[test]
fn forward_restore_target_only_reverts_when_we_enabled_it() {
    // We flipped it on (was off) -> restore "0" on teardown.
    assert_eq!(forward_restore_target(Some("0")), Some("0".to_string()));
    // Already on -> nothing to revert (don't disturb a concurrent build).
    assert_eq!(forward_restore_target(Some("1")), None);
    // Unreadable -> leave it alone.
    assert_eq!(forward_restore_target(None), None);
}

#[test]
fn ip_plan_carves_distinct_30s_per_pid() {
    let base = Ipv4Addr::new(10, 69, 0, 0);
    let a = IpPlan::for_pid(base, 1);
    let b = IpPlan::for_pid(base, 2);

    // /30 layout: .0 network, .1 host, .2 container, .3 broadcast.
    assert_eq!(a.network, Ipv4Addr::new(10, 69, 0, 4));
    assert_eq!(a.host, Ipv4Addr::new(10, 69, 0, 5));
    assert_eq!(a.container, Ipv4Addr::new(10, 69, 0, 6));
    assert_eq!(a.prefix, 30);
    assert_eq!(a.cidr(), "10.69.0.4/30");
    // Distinct pids land in distinct /30s.
    assert_ne!(a.network, b.network);
    assert_eq!(b.host, Ipv4Addr::new(10, 69, 0, 9));
}

#[test]
fn ip_plan_wraps_within_the_16_base() {
    let base = Ipv4Addr::new(10, 69, 0, 0);
    // pid 0 → block 0 (.0 network, .1 host, .2 container); host stays in 10.69/16.
    let p = IpPlan::for_pid(base, 0);
    assert_eq!(p.network, Ipv4Addr::new(10, 69, 0, 0));
    assert_eq!(p.cidr(), "10.69.0.0/30");
    assert!(p.host.octets()[0] == 10 && p.host.octets()[1] == 69);
}

//! 驱动侧契约: 申请、续租、归还都只对本实例的那条 link 生效。

use crate::control_iroh::mapping::*;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

fn link() -> Link {
    Link {
        source: Ipv4Addr::new(10, 92, 0, 2),
        gateway: Ipv4Addr::new(10, 92, 0, 1),
        local_port: NonZeroU16::new(36869).unwrap(),
    }
}

fn reply(result: u16, internal: u16, external: u16, lifetime: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 16];
    buf[1] = 0x81;
    buf[2..4].copy_from_slice(&result.to_be_bytes());
    buf[8..10].copy_from_slice(&internal.to_be_bytes());
    buf[10..12].copy_from_slice(&external.to_be_bytes());
    buf[12..16].copy_from_slice(&lifetime.to_be_bytes());
    buf
}

#[test]
fn a_mapping_reply_is_only_ours_when_it_names_our_internal_port() {
    let ours = link().local_port;
    let (external, lifetime) = parse_nat_pmp_mapping(&reply(0, 36869, 60417, 7200), ours).unwrap();
    assert_eq!(external, 60417);
    assert_eq!(lifetime.as_secs(), 7200);

    for (buf, expected) in [
        (reply(0, 36870, 60417, 7200), "nat_pmp_wrong_local_port"),
        (reply(2, 36869, 60417, 7200), "nat_pmp_refused"),
        (reply(0, 36869, 0, 7200), "nat_pmp_zero_external_port"),
    ] {
        assert_eq!(parse_nat_pmp_mapping(&buf, ours).unwrap_err(), expected);
    }
    assert_eq!(
        parse_nat_pmp_mapping(&reply(0, 36869, 60417, 7200)[..15], ours).unwrap_err(),
        "nat_pmp_malformed"
    );
}

#[test]
fn the_mapping_request_names_our_own_socket_and_never_another() {
    let ours = link().local_port;
    let request = nat_pmp_request(ours, 0, 7200);
    assert_eq!(request[0], 0, "version 0");
    assert_eq!(request[1], 1, "MapUdp");
    assert_eq!(u16::from_be_bytes([request[4], request[5]]), ours.get());
    assert_eq!(
        u16::from_be_bytes([request[6], request[7]]),
        0,
        "no suggested external port: the gateway chooses"
    );
    assert_eq!(u32::from_be_bytes(request[8..12].try_into().unwrap()), 7200);
    let release = nat_pmp_request(ours, 0, 0);
    assert_eq!(u32::from_be_bytes(release[8..12].try_into().unwrap()), 0);
    assert_eq!(
        &release[4..6],
        &ours.get().to_be_bytes(),
        "release is keyed by our internal port, so it cannot delete another instance's mapping"
    );
}

#[tokio::test]
async fn a_link_whose_source_is_gone_never_sends_a_release() {
    // 10.255.255.254 不在本机, 所以控制 socket 绑不上: 这是"地址已不属于我们"的可观测形态。
    let gone = Link {
        source: Ipv4Addr::new(10, 255, 255, 254),
        ..link()
    };
    let lease = Lease {
        link: gone,
        protocol: Protocol::NatPmp,
        external: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 60417),
        lifetime: std::time::Duration::from_secs(7200),
        expires_at: Instant::now() + std::time::Duration::from_secs(7200),
        due_at: Instant::now() + std::time::Duration::from_secs(3600),
    };
    assert_eq!(
        release(&lease).await.unwrap(),
        ReleaseFact::ExpiryBound,
        "an undeliverable release is reported as expiry-bound, never as released"
    );
    assert_eq!(ReleaseFact::ExpiryBound.label(), "expiry_bound");
    assert_eq!(ReleaseFact::Sent.label(), "sent");
}

#[test]
fn the_external_address_is_read_after_the_epoch_not_out_of_it() {
    // RFC 6886 §3.3: version, op|0x80, result, epoch(4), then the address(4).
    let mut reply = vec![0u8, 0x80, 0, 0];
    reply.extend_from_slice(&0x0102_0304u32.to_be_bytes());
    reply.extend_from_slice(&[203, 0, 113, 7]);
    assert_eq!(
        parse_nat_pmp_address(&reply),
        Some(Ipv4Addr::new(203, 0, 113, 7)),
        "the epoch bytes must never be mistaken for the address"
    );
    let mut refused = reply.clone();
    refused[3] = 2;
    assert_eq!(parse_nat_pmp_address(&refused), None);
    assert_eq!(parse_nat_pmp_address(&reply[..11]), None);
}

#[test]
fn an_expired_lease_is_not_published_even_when_nobody_has_said_so() {
    let lease = Lease {
        link: link(),
        protocol: Protocol::NatPmp,
        external: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 60417),
        lifetime: std::time::Duration::from_secs(60),
        expires_at: Instant::now() + std::time::Duration::from_secs(60),
        due_at: Instant::now() + std::time::Duration::from_secs(30),
    };
    assert!(
        lease.live(Instant::now()),
        "a lease inside its lifetime is live"
    );
    assert!(
        !lease.live(Instant::now() + std::time::Duration::from_secs(61)),
        "the gateway's own lifetime is what ends it, not a later reply"
    );
}

#[test]
fn a_refusal_is_its_own_outcome_and_never_means_still_held() {
    // A refusal carries the gateway's result code, so the caller can tell it from
    // a timeout and from a plain successful renewal.
    assert_ne!(
        Renewal::Refused(2),
        held(7200, 60417),
        "a refused renewal must never be read as still holding the mapping"
    );
}

fn held(lifetime: u64, external: u16) -> Renewal {
    Renewal::Held(Lease {
        link: link(),
        protocol: Protocol::NatPmp,
        external: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), external),
        lifetime: std::time::Duration::from_secs(lifetime),
        expires_at: Instant::now() + std::time::Duration::from_secs(lifetime),
        due_at: Instant::now() + std::time::Duration::from_secs(lifetime / 2),
    })
}

#[test]
fn a_successful_renewal_carries_the_gateway_s_new_lifetime() {
    // `Held` used to be a unit variant, which meant the caller kept the old
    // `expires_at` and dropped the address a lease early. It now carries the
    // lease the gateway just granted.
    let Renewal::Held(refreshed) = held(7200, 60417) else {
        panic!("Held carries the refreshed lease");
    };
    assert_eq!(
        refreshed.external.port(),
        60417,
        "the address itself does not move"
    );
    assert!(
        refreshed.expires_at > Instant::now(),
        "the renewed lease is valid from now, not from when it was first granted"
    );
}

#[tokio::test]
async fn upnp_is_never_deleted_because_its_delete_has_no_owner_condition() {
    // An IGD delete names only the protocol and the external port, so it can as
    // easily remove another instance's mapping. This lane therefore asks for and
    // renews through UPnP but never deletes: the mapping runs out on its own.
    let lease = Lease {
        link: link(),
        protocol: Protocol::Upnp,
        external: SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 60417),
        lifetime: std::time::Duration::from_secs(UPNP_LIFETIME.into()),
        expires_at: Instant::now() + std::time::Duration::from_secs(UPNP_LIFETIME.into()),
        due_at: Instant::now() + std::time::Duration::from_secs((UPNP_LIFETIME / 2).into()),
    };
    assert_eq!(
        release(&lease).await.unwrap(),
        ReleaseFact::Unowned,
        "nothing is sent, and the fact says so instead of claiming a release"
    );
    assert_eq!(ReleaseFact::Unowned.label(), "unowned");
}

#[test]
fn a_renewal_is_due_at_half_the_lease_not_every_tick() {
    // Asking every 5 s turned a two-hour lease into 720 requests an hour, which is
    // what gateways rate-limit. The cadence follows the grant instead.
    assert_eq!(
        renew_after(Duration::from_secs(7200)),
        Some(Duration::from_secs(3600))
    );
    assert_eq!(
        renew_after(Duration::from_secs(10 * 60)),
        Some(Duration::from_secs(5 * 60))
    );
    assert_eq!(
        renew_after(Duration::from_secs(20)),
        Some(Duration::from_secs(10))
    );
    assert_eq!(
        renew_after(Duration::from_secs(8)),
        None,
        "a grant that lapses before the next ask is not worth taking"
    );
    assert_eq!(
        renew_after(Duration::from_secs(4 * 60 * 60)),
        Some(Duration::from_secs(60 * 60)),
        "an hour is the floor of the wait, not a reason to skip it"
    );
}

#[test]
fn no_reply_is_its_own_outcome_and_never_a_release() {
    // A lost packet is not a deleted mapping: the caller withdraws the candidate
    // and keeps the gateway entry, instead of sending a zero-lifetime request.
    assert_ne!(Renewal::Unreachable, Renewal::Refused(0));
    assert_ne!(Renewal::Unreachable, held(7200, 60417));
}

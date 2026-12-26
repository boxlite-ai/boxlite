//! Linux IPv6 configuration for the private Guest.Init handshake.

use super::{libc, BoxliteError, BoxliteResult};
use std::net::Ipv6Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

// Linux uapi/linux/ipv6_route.h. libc exposes the type with private fields.
#[repr(C)]
struct Route {
    dst: libc::in6_addr,
    src: libc::in6_addr,
    gateway: libc::in6_addr,
    kind: u32,
    dst_len: u16,
    src_len: u16,
    metric: u32,
    info: libc::c_ulong,
    flags: u32,
    index: libc::c_int,
}

const _: () = assert!(std::mem::size_of::<Route>() == std::mem::size_of::<libc::in6_rtmsg>());

fn link(plan: &boxlite_shared::GuestIpv6) -> BoxliteResult<(i32, Ipv6Addr, Ipv6Addr)> {
    let guest = parse(&plan.guest)?;
    let gateway = parse(&plan.gateway)?;
    if plan.interface != "eth0"
        || guest == gateway
        || guest.octets()[..8] != gateway.octets()[..8]
        || plan.challenge.len() != 32
    {
        return Err(BoxliteError::Network("invalid Guest IPv6 launch".into()));
    }
    // SAFETY: the name is a static NUL-terminated string.
    let index = unsafe { libc::if_nametoindex(c"eth0".as_ptr()) } as i32;
    if index <= 0 {
        return Err(BoxliteError::Network(format!(
            "resolve eth0: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok((index, guest, gateway))
}

pub(crate) async fn configure(plan: &boxlite_shared::GuestIpv6) -> BoxliteResult<()> {
    let (index, guest, gateway) = link(plan)?;
    // SAFETY: a successful call returns a new descriptor with a single owner.
    let raw = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(BoxliteError::Network(format!(
            "open IPv6 socket: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: raw is valid and has not been transferred elsewhere.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    let address = libc::in6_ifreq {
        ifr6_addr: libc::in6_addr {
            s6_addr: guest.octets(),
        },
        ifr6_prefixlen: 64,
        ifr6_ifindex: index,
    };
    // SAFETY: AF_INET6 SIOCSIFADDR reads a Linux in6_ifreq.
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFADDR as _, &address) } < 0 {
        return Err(BoxliteError::Network(format!(
            "assign IPv6 address: {}",
            std::io::Error::last_os_error()
        )));
    }
    let route = Route {
        dst: libc::in6_addr { s6_addr: [0; 16] },
        src: libc::in6_addr { s6_addr: [0; 16] },
        gateway: libc::in6_addr {
            s6_addr: gateway.octets(),
        },
        kind: 0,
        dst_len: 0,
        src_len: 0,
        metric: 100,
        info: 0,
        flags: (libc::RTF_UP | libc::RTF_GATEWAY) as u32,
        index,
    };
    // SAFETY: SIOCADDRT reads the initialized in6_rtmsg on this IPv6 socket.
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCADDRT as _, &route) } < 0 {
        return Err(BoxliteError::Network(format!(
            "install IPv6 route: {}",
            std::io::Error::last_os_error()
        )));
    }
    for _ in 0..80 {
        if installed(index, guest, gateway).await? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(BoxliteError::Network(
        "Guest IPv6 address or route not ready".into(),
    ))
}

// A restored Guest already owns its interface. Never change its routes on ping.
pub(crate) async fn verify(plan: &boxlite_shared::GuestIpv6) -> BoxliteResult<bool> {
    let (index, guest, gateway) = link(plan)?;
    installed(index, guest, gateway).await
}

async fn installed(index: i32, guest: Ipv6Addr, gateway: Ipv6Addr) -> BoxliteResult<bool> {
    let addresses = tokio::fs::read_to_string("/proc/net/if_inet6")
        .await
        .map_err(|err| BoxliteError::Network(format!("read /proc/net/if_inet6: {err}")))?;
    let routes = tokio::fs::read_to_string("/proc/net/ipv6_route")
        .await
        .map_err(|err| BoxliteError::Network(format!("read /proc/net/ipv6_route: {err}")))?;

    Ok(ready(&addresses, &routes, index, guest, gateway))
}

fn parse(raw: &str) -> BoxliteResult<Ipv6Addr> {
    raw.parse::<Ipv6Addr>()
        .ok()
        .filter(|addr| addr.octets()[0] == 0xfd && addr.octets()[8..] != [0; 8])
        .ok_or_else(|| BoxliteError::Network("invalid guest ULA".into()))
}

fn ready(addresses: &str, routes: &str, index: i32, guest: Ipv6Addr, gateway: Ipv6Addr) -> bool {
    let guest = format!("{:032x}", u128::from(guest));
    let gateway = format!("{:032x}", u128::from(gateway));
    addresses.lines().any(|line| {
        let row: Vec<_> = line.split_whitespace().collect();
        // IFA_F_TENTATIVE, IFA_F_DADFAILED and deprecated addresses cannot qualify.
        row.len() == 6
            && row[0] == guest
            && i32::from_str_radix(row[1], 16) == Ok(index)
            && row[2] == "40"
            && row[5] == "eth0"
            && u32::from_str_radix(row[4], 16).is_ok_and(|f| f & 0x68 == 0)
    }) && routes.lines().any(|line| {
        let row: Vec<_> = line.split_whitespace().collect();
        row.len() == 10
            && row[0] == "00000000000000000000000000000000"
            && row[1] == "00"
            && row[4] == gateway
            && row[9] == "eth0"
            && u32::from_str_radix(row[8], 16).is_ok_and(|f| f & 0x203 == 3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_ready_address_and_matching_default_route_qualify() {
        let address = "fd120000000000000000000000000002 02 40 00 80 eth0";
        let route = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fd120000000000000000000000000001 00000064 0 0 00000003 eth0";
        let check = |a: &str, r: &str| {
            ready(
                a,
                r,
                2,
                parse("fd12::2").unwrap(),
                parse("fd12::1").unwrap(),
            )
        };
        assert!(check(address, route));
        for flag in ["c0", "88", "a0"] {
            assert!(!check(&address.replace("80", flag), route));
        }
        assert!(!check(address, &route.replace("eth0", "eth1")));
    }
}

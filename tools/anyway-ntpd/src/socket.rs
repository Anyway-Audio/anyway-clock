// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A UDP socket that tells when each datagram arrived, from the kernel
//! (`SO_TIMESTAMPNS`, socket(7)): the receive timestamp T2 is then the
//! moment the kernel took the packet, not when this program got round to
//! reading it. Through `nix`, so no `unsafe` here.
//!
//! When the kernel gives no stamp for a datagram, the system clock is read
//! instead, and the datagram is counted as stamped in user space.
//!
//! It also tells which of the machine's addresses each datagram was sent
//! to (`IP_PKTINFO`, ip(7); `IPV6_RECVPKTINFO`, ipv6(7)), so that an
//! answer from a wildcard socket leaves from the address asked: a client
//! drops an answer from any other. An IPv6 socket is IPv6 only
//! (`IPV6_V6ONLY`), so `0.0.0.0:123` and `[::]:123` can both be bound,
//! whatever `net.ipv6.bindv6only` says.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyway_ntp::time::Timestamp;
use nix::cmsg_space;
use nix::libc::{in_pktinfo, in6_pktinfo};
use nix::sys::socket::{
    AddressFamily, ControlMessage, ControlMessageOwned, MsgFlags, SockFlag, SockType, SockaddrLike,
    SockaddrStorage, bind, recvmsg, sendmsg, setsockopt, socket, sockopt,
};
use nix::sys::time::TimeSpec;
/// One datagram received.
#[derive(Clone, Copy, Debug)]
pub struct Received {
    /// Its length.
    pub len: usize,
    /// Who sent it.
    pub from: SocketAddr,
    /// Which of this machine's addresses it was sent to, when the kernel
    /// says and it is one address (not a broadcast or multicast one).
    pub to: Option<IpAddr>,
    /// The index of the interface it came in on, 0 when not known.
    pub interface: u32,
    /// When it arrived.
    pub at: Timestamp,
    /// True when `at` is the kernel's stamp.
    pub kernel: bool,
}

/// The socket.
pub struct StampedSocket {
    socket: UdpSocket,
}

fn timespec_ns(ts: &TimeSpec) -> i128 {
    i128::from(ts.tv_sec()) * 1_000_000_000 + i128::from(ts.tv_nsec())
}

impl StampedSocket {
    /// Binds `addr` and asks for kernel receive timestamps. `poll` bounds
    /// each wait, so the caller can look at a stop flag.
    pub fn bind(addr: SocketAddr, poll: Duration) -> io::Result<Self> {
        let family = if addr.is_ipv4() {
            AddressFamily::Inet
        } else {
            AddressFamily::Inet6
        };
        let fd = socket(family, SockType::Datagram, SockFlag::SOCK_CLOEXEC, None)?;
        if addr.is_ipv4() {
            setsockopt(&fd, sockopt::Ipv4PacketInfo, &true)?;
        } else {
            setsockopt(&fd, sockopt::Ipv6V6Only, &true)?;
            setsockopt(&fd, sockopt::Ipv6RecvPacketInfo, &true)?;
        }
        setsockopt(&fd, sockopt::ReceiveTimestampns, &true)?;
        bind(fd.as_raw_fd(), &SockaddrStorage::from(addr))?;
        let socket = UdpSocket::from(fd);
        socket.set_read_timeout(Some(poll))?;
        Ok(StampedSocket { socket })
    }

    /// The bound address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Waits for one datagram; `Ok(None)` when the wait ran out.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Option<Received>> {
        let mut cmsg = cmsg_space!(TimeSpec, in_pktinfo, in6_pktinfo);
        let mut iov = [io::IoSliceMut::new(buf)];
        let msg = match recvmsg::<SockaddrStorage>(
            self.socket.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg),
            MsgFlags::empty(),
        ) {
            Ok(m) => m,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => return Ok(None),
            Err(e) => return Err(io::Error::from(e)),
        };
        let mut kernel = None;
        let mut to = None;
        let mut interface = 0;
        if let Ok(cmsgs) = msg.cmsgs() {
            for c in cmsgs {
                match c {
                    ControlMessageOwned::ScmTimestampns(ts) => {
                        kernel = Some(Timestamp::from_unix_ns(timespec_ns(&ts)));
                    }
                    // ipi_spec_dst: the local address, also for a
                    // broadcast (ip(7)).
                    ControlMessageOwned::Ipv4PacketInfo(i) => {
                        to = Some(IpAddr::from(i.ipi_spec_dst.s_addr.to_ne_bytes()));
                        interface = u32::try_from(i.ipi_ifindex).unwrap_or(0);
                    }
                    ControlMessageOwned::Ipv6PacketInfo(i) => {
                        to = Some(IpAddr::from(i.ipi6_addr.s6_addr));
                        interface = i.ipi6_ifindex;
                    }
                    _ => {}
                }
            }
        }
        let from = msg
            .address
            .and_then(|a| match a.family() {
                Some(nix::sys::socket::AddressFamily::Inet) => {
                    a.as_sockaddr_in().map(|s| SocketAddr::from(*s))
                }
                Some(nix::sys::socket::AddressFamily::Inet6) => {
                    a.as_sockaddr_in6().map(|s| SocketAddr::from(*s))
                }
                _ => None,
            })
            .ok_or_else(|| io::Error::other("a datagram with no IP source address"))?;
        Ok(Some(Received {
            len: msg.bytes,
            from,
            to: to.filter(|a| !a.is_multicast() && !a.is_unspecified()),
            interface,
            at: kernel.unwrap_or_else(Timestamp::now),
            kernel: kernel.is_some(),
        }))
    }

    /// Answers `r` with `bytes`, from the address it was sent to.
    pub fn reply(&self, bytes: &[u8], r: &Received) -> io::Result<usize> {
        let iov = [io::IoSlice::new(bytes)];
        let peer = SockaddrStorage::from(r.from);
        // The interface is left to routing (0), except when the address
        // asked is link-local: that means nothing without its interface.
        let interface = match r.to {
            Some(IpAddr::V4(a)) if a.is_link_local() => r.interface,
            Some(IpAddr::V6(a)) if a.is_unicast_link_local() => r.interface,
            _ => 0,
        };
        let (v4, v6);
        let control = match r.to {
            Some(IpAddr::V4(a)) => {
                v4 = in_pktinfo {
                    ipi_ifindex: i32::try_from(interface).unwrap_or(0),
                    ipi_spec_dst: nix::libc::in_addr {
                        s_addr: u32::from_ne_bytes(a.octets()),
                    },
                    ipi_addr: nix::libc::in_addr { s_addr: 0 },
                };
                Some(ControlMessage::Ipv4PacketInfo(&v4))
            }
            Some(IpAddr::V6(a)) => {
                v6 = in6_pktinfo {
                    ipi6_addr: nix::libc::in6_addr {
                        s6_addr: a.octets(),
                    },
                    ipi6_ifindex: interface,
                };
                Some(ControlMessage::Ipv6PacketInfo(&v6))
            }
            None => None,
        };
        Ok(sendmsg(
            self.socket.as_raw_fd(),
            &iov,
            control.as_slice(),
            MsgFlags::empty(),
            Some(&peer),
        )?)
    }

    /// Sends `bytes` to `to`.
    pub fn send_to(&self, bytes: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.socket.send_to(bytes, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_datagrams_carry_a_kernel_stamp() {
        let s =
            StampedSocket::bind("127.0.0.1:0".parse().unwrap(), Duration::from_secs(2)).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let before = Timestamp::now();
        tx.send_to(b"0123", s.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 64];
        let r = s.recv(&mut buf).unwrap().unwrap();
        let after = Timestamp::now();
        assert_eq!(r.len, 4);
        assert_eq!(r.from, tx.local_addr().unwrap());
        assert_eq!(r.to, Some(s.local_addr().unwrap().ip()));
        assert!(r.kernel, "Linux stamps loopback datagrams");
        assert!(r.at.since(before).0 >= 0 && after.since(r.at).0 >= 0);
    }

    #[test]
    fn a_quiet_socket_returns_none() {
        let s =
            StampedSocket::bind("127.0.0.1:0".parse().unwrap(), Duration::from_millis(50)).unwrap();
        let mut buf = [0u8; 64];
        assert!(s.recv(&mut buf).unwrap().is_none());
    }
}

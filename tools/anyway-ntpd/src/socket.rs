// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! A UDP socket that tells when each datagram arrived, from the kernel
//! (`SO_TIMESTAMPNS`, socket(7)): the receive timestamp T2 is then the
//! moment the kernel took the packet, not when this program got round to
//! reading it. Through `nix`, so no `unsafe` here.
//!
//! When the kernel gives no stamp for a datagram, the system clock is read
//! instead, and the datagram is counted as stamped in user space.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyway_ntp::time::Timestamp;
use nix::cmsg_space;
use nix::sys::socket::{
    ControlMessageOwned, MsgFlags, SockaddrLike, SockaddrStorage, recvmsg, setsockopt, sockopt,
};
use nix::sys::time::TimeSpec;

/// One datagram received.
#[derive(Clone, Copy, Debug)]
pub struct Received {
    /// Its length.
    pub len: usize,
    /// Who sent it.
    pub from: SocketAddr,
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
        let socket = UdpSocket::bind(addr)?;
        setsockopt(&socket, sockopt::ReceiveTimestampns, &true).map_err(io::Error::from)?;
        socket.set_read_timeout(Some(poll))?;
        Ok(StampedSocket { socket })
    }

    /// The bound address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Waits for one datagram; `Ok(None)` when the wait ran out.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Option<Received>> {
        let mut cmsg = cmsg_space!(TimeSpec);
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
        if let Ok(cmsgs) = msg.cmsgs() {
            for c in cmsgs {
                if let ControlMessageOwned::ScmTimestampns(ts) = c {
                    kernel = Some(Timestamp::from_unix_ns(timespec_ns(&ts)));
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
            at: kernel.unwrap_or_else(Timestamp::now),
            kernel: kernel.is_some(),
        }))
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

//! Observe fresh guest TCP and UDP traffic independently of saved policy.
use boxlite::{BoxCommand, LiteBox, net::constants::HOST_IP};
use std::io;
use std::net::{SocketAddr, TcpListener, UdpSocket};

/// Maximum number of TCP/UDP port-pair bind attempts before failing on UDP `AddrInUse`.
const MAX_BIND_ATTEMPTS: usize = 32;

#[derive(Debug)]
pub struct GuestDestination {
    tcp: TcpListener,
    udp: UdpSocket,
}

impl GuestDestination {
    pub fn bind() -> Self {
        Self::try_bind_with(
            MAX_BIND_ATTEMPTS,
            |_| TcpListener::bind("127.0.0.1:0"),
            UdpSocket::bind,
        )
        .unwrap_or_else(|err| panic!("{err}"))
    }

    fn try_bind_with<F, G>(
        max_attempts: usize,
        mut bind_tcp: F,
        mut bind_udp: G,
    ) -> io::Result<Self>
    where
        F: FnMut(usize) -> io::Result<TcpListener>,
        G: FnMut(SocketAddr) -> io::Result<UdpSocket>,
    {
        assert!(max_attempts > 0, "max_attempts must be at least 1");

        // Keep colliding TCP listeners open until the loop finishes so the OS
        // does not hand back the same UDP-occupied port on the next retry.
        let mut rejected_tcp = Vec::new();
        let mut last_err = None;

        for attempt in 0..max_attempts {
            let tcp = bind_tcp(attempt).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("failed to bind GuestDestination TCP listener: {err}"),
                )
            })?;
            let addr = tcp.local_addr().map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("failed to read GuestDestination TCP local address: {err}"),
                )
            })?;

            match bind_udp(addr) {
                Ok(udp) => {
                    tcp.set_nonblocking(true).map_err(|err| {
                        io::Error::new(
                            err.kind(),
                            format!(
                                "failed to set GuestDestination TCP listener nonblocking: {err}"
                            ),
                        )
                    })?;
                    udp.set_nonblocking(true).map_err(|err| {
                        io::Error::new(
                            err.kind(),
                            format!("failed to set GuestDestination UDP socket nonblocking: {err}"),
                        )
                    })?;
                    return Ok(Self { tcp, udp });
                }
                Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                    rejected_tcp.push(tcp);
                    last_err = Some(err);
                }
                Err(err) => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("failed to bind GuestDestination UDP socket on {addr}: {err}"),
                    ));
                }
            }
        }

        let err = last_err.expect("at least one bind attempt ran");
        Err(io::Error::new(
            err.kind(),
            format!(
                "failed to bind matching TCP/UDP GuestDestination after {max_attempts} attempts: {err}"
            ),
        ))
    }

    pub fn rule(&self) -> String {
        format!("{HOST_IP}:{}", self.tcp.local_addr().unwrap().port())
    }

    pub async fn check(&self, bx: &LiteBox, allowed: bool) {
        let port = self.tcp.local_addr().unwrap().port().to_string();
        let cmd = BoxCommand::new("sh").args([
            "-c",
            r#"nc -z -w 2 "$1" "$2"; rc=$?; [ "$rc" -le 1 ] || exit "$rc"
               printf probe | nc -u -w 1 "$1" "$2" || exit 3"#,
            "probe",
            HOST_IP,
            &port,
        ]);
        let exec = bx.exec(cmd).await.unwrap();
        assert_eq!(exec.wait().await.unwrap().exit_code, 0, "probe {port}");
        let mut buf = [0; 16];
        if allowed {
            self.tcp.accept().expect("missing TCP connection");
            let n = self.udp.recv(&mut buf).expect("missing datagram");
            assert_eq!(&buf[..n], b"probe");
        } else {
            assert_eq!(
                self.tcp.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert_eq!(
                self.udp.recv(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_retries_when_udp_port_is_in_use() {
        let (occupied_udp, occupied_addr) = loop {
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = udp.local_addr().unwrap();
            if TcpListener::bind(addr).is_ok() {
                break (udp, addr);
            }
        };

        let mut attempts = 0;
        let dest = GuestDestination::try_bind_with(
            MAX_BIND_ATTEMPTS,
            |attempt| {
                attempts += 1;
                if attempt == 0 {
                    TcpListener::bind(occupied_addr)
                } else {
                    TcpListener::bind("127.0.0.1:0")
                }
            },
            UdpSocket::bind,
        )
        .expect("bind should retry and succeed on a fresh TCP/UDP port pair");

        let addr = dest.tcp.local_addr().unwrap();
        assert!(attempts >= 2, "expected retry after initial UDP collision");
        assert_ne!(addr, occupied_addr);
        assert_eq!(dest.udp.local_addr().unwrap(), addr);
        assert_eq!(
            TcpListener::bind(addr).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert_eq!(
            UdpSocket::bind(addr).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(
            TcpListener::bind(occupied_addr).is_ok(),
            "colliding TCP listener should be released after bind succeeds"
        );
        drop(occupied_udp);
    }

    #[test]
    fn bind_does_not_retry_non_addr_in_use_udp_error() {
        let mut attempts = 0;
        let err = GuestDestination::try_bind_with(
            MAX_BIND_ATTEMPTS,
            |_| {
                attempts += 1;
                TcpListener::bind("127.0.0.1:0")
            },
            |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
        )
        .unwrap_err();

        assert_eq!(attempts, 1);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn bind_fails_after_max_attempts_on_udp_addr_in_use() {
        let mut attempts = 0;
        let err = GuestDestination::try_bind_with(
            4,
            |_| {
                attempts += 1;
                TcpListener::bind("127.0.0.1:0")
            },
            |_| Err(io::Error::from(io::ErrorKind::AddrInUse)),
        )
        .unwrap_err();

        assert_eq!(attempts, 4);
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(
            err.to_string().contains("after 4 attempts"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn bind_holds_matching_tcp_and_udp_port() {
        let dest = GuestDestination::bind();
        let addr = dest.tcp.local_addr().unwrap();
        assert_eq!(dest.udp.local_addr().unwrap(), addr);
        assert_eq!(
            TcpListener::bind(addr).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert_eq!(
            UdpSocket::bind(addr).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
    }
}

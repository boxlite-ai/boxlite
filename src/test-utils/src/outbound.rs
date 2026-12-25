//! Observe fresh guest TCP and UDP traffic independently of saved policy.
use boxlite::{BoxCommand, LiteBox, net::constants::HOST_IP};
use std::net::{TcpListener, UdpSocket};

pub struct GuestDestination {
    tcp: TcpListener,
    udp: UdpSocket,
}

impl GuestDestination {
    pub fn bind() -> Self {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind(tcp.local_addr().unwrap()).unwrap();
        tcp.set_nonblocking(true).unwrap();
        udp.set_nonblocking(true).unwrap();
        Self { tcp, udp }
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

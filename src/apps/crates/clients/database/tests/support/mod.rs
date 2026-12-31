use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use url::Url;

pub fn local_url() -> Url {
    let url = Url::parse(&std::env::var("CP_DATABASE_URL").expect("set CP_DATABASE_URL")).unwrap();
    assert_eq!(url.scheme(), "postgres");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && !url.username().is_empty() && url.query().is_none());
    url
}

pub async fn drop_commit_ack(
    listener: &TcpListener,
    primary: SocketAddr,
    command: &[u8],
) -> std::io::Result<()> {
    let (mut downstream, _) = listener.accept().await?;
    assert!(forward_until_commit(&mut downstream, primary, command).await?);
    Ok(())
}

// Leave the client socket open so the test can choose when the lost reply
// becomes observable. Other pool connections can still process ordinary reads.
pub async fn forward_until_commit(
    downstream: &mut TcpStream,
    primary: SocketAddr,
    command: &[u8],
) -> std::io::Result<bool> {
    let mut upstream = TcpStream::connect(primary).await?;
    let (mut reader, mut writer) = downstream.split();
    let (mut server_read, mut server_write) = upstream.split();
    tokio::select! {
        r=tokio::io::copy(&mut reader,&mut server_write)=>r.map(|_|false),
        result=async {
            let mut inserted = false;
            loop {
                let kind=server_read.read_u8().await?;
                let length=server_read.read_u32().await?;
                assert!((4..=1_048_576).contains(&length));
                let mut payload=vec![0;length as usize-4];
                server_read.read_exact(&mut payload).await?;
                if kind == b'C' && payload.starts_with(command) {
                    if payload == b"COMMIT\0" { break; }
                    inserted = true;
                }
                // RETURNING rows and CommandComplete can precede the implicit
                // commit. Withhold ReadyForQuery only after PostgreSQL is idle.
                if inserted && kind == b'Z' {
                    assert_eq!(payload, b"I", "INSERT must finish outside an explicit transaction");
                    break;
                }
                writer.write_u8(kind).await?;
                writer.write_u32(length).await?;
                writer.write_all(&payload).await?;
            }
            Ok(true)
        }=>result,
    }
}

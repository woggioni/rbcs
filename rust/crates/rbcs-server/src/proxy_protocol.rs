//! HAProxy proxy-protocol (v1 and v2) support.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use ipnet::IpNet;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tracing::{debug, trace};

use rbcs_common::cidr::proxy_is_trusted;

/// Signature that introduces a version 2 header.
const V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\x00\r\nQUIT\n";
const V1_PREFIX: &[u8; 6] = b"PROXY ";
const V1_MAX_LINE: usize = 108;

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, message.into())
}

/// Reads a proxy-protocol header from `stream` and returns the forwarded
/// client address.
///
/// The returned address is only meaningful when the remote peer (the proxy)
/// is part of `trusted`; an empty trust list trusts every proxy. `Ok(None)`
/// means the header did not carry a usable address (for example
/// `PROXY UNKNOWN`).
pub async fn read_header(
    stream: &mut TcpStream,
    trusted: &[IpNet],
) -> std::io::Result<Option<SocketAddr>> {
    let mut peek = [0u8; 12];
    let peeked = stream.peek(&mut peek).await?;
    let forwarded = if peeked >= V1_PREFIX.len() && &peek[..V1_PREFIX.len()] == V1_PREFIX {
        read_v1(stream).await?
    } else if peeked >= V2_SIGNATURE.len() && &peek == V2_SIGNATURE {
        read_v2(stream).await?
    } else {
        return Err(invalid("invalid proxy-protocol header"));
    };
    let Some(address) = forwarded else {
        return Ok(None);
    };
    let Some(peer) = stream.peer_addr().ok() else {
        return Ok(None);
    };
    if proxy_is_trusted(trusted, peer.ip()) {
        trace!(peer = %peer, forwarded = %address, "accepted proxy-protocol header");
        Ok(Some(address))
    } else {
        debug!(
            peer = %peer,
            forwarded = %address,
            "ignoring proxy-protocol header from untrusted address"
        );
        Ok(None)
    }
}

async fn read_v1(stream: &mut TcpStream) -> std::io::Result<Option<SocketAddr>> {
    let mut line = Vec::with_capacity(V1_MAX_LINE);
    loop {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await?;
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if line.len() > V1_MAX_LINE {
            return Err(invalid("proxy-protocol v1 header is too long"));
        }
    }
    let line = std::str::from_utf8(&line)
        .map_err(|_| invalid("proxy-protocol v1 header is not valid UTF-8"))?
        .trim_end_matches(['\r', '\n']);
    let parts: Vec<&str> = line.split(' ').collect();
    if parts.len() < 2 {
        return Err(invalid("malformed proxy-protocol v1 header"));
    }
    if parts[1] == "UNKNOWN" {
        return Ok(None);
    }
    if parts.len() != 6 {
        return Err(invalid("malformed proxy-protocol v1 header"));
    }
    let source: IpAddr = parts[2]
        .parse()
        .map_err(|_| invalid(format!("invalid source address '{}'", parts[2])))?;
    let source_port: u16 = parts[4]
        .parse()
        .map_err(|_| invalid(format!("invalid source port '{}'", parts[4])))?;
    Ok(Some(SocketAddr::new(source, source_port)))
}

async fn read_v2(stream: &mut TcpStream) -> std::io::Result<Option<SocketAddr>> {
    let mut header = [0u8; 16];
    stream.read_exact(&mut header).await?;
    let version_command = header[12];
    let family_protocol = header[13];
    let length = u16::from_be_bytes([header[14], header[15]]) as usize;
    let version = version_command >> 4;
    let command = version_command & 0x0F;
    if version != 2 {
        return Err(invalid("unsupported proxy-protocol version"));
    }
    let mut address_block = vec![0u8; length];
    stream.read_exact(&mut address_block).await?;
    // 0x00 = LOCAL (health check from the proxy itself).
    if command == 0x00 {
        return Ok(None);
    }
    if command != 0x01 {
        return Err(invalid("unsupported proxy-protocol command"));
    }
    match family_protocol >> 4 {
        // AF_INET
        0x1 if address_block.len() >= 12 => {
            let source = Ipv4Addr::new(
                address_block[0],
                address_block[1],
                address_block[2],
                address_block[3],
            );
            let port = u16::from_be_bytes([address_block[8], address_block[9]]);
            Ok(Some(SocketAddr::new(IpAddr::V4(source), port)))
        }
        // AF_INET6
        0x2 if address_block.len() >= 36 => {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&address_block[..16]);
            let source = Ipv6Addr::from(bytes);
            let port = u16::from_be_bytes([address_block[32], address_block[33]]);
            Ok(Some(SocketAddr::new(IpAddr::V6(source), port)))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbcs_common::cidr::parse_cidr;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    async fn run_with_header(header: &'static [u8], trusted: Vec<IpNet>) -> Option<SocketAddr> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(header).await.unwrap();
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        let result = read_header(&mut stream, &trusted).await;
        client.await.unwrap();
        result.unwrap()
    }

    #[tokio::test]
    async fn parses_v1_tcp4() {
        let result = run_with_header(
            b"PROXY TCP4 192.168.1.10 10.0.0.1 56324 8080\r\n",
            Vec::new(),
        )
        .await;
        assert_eq!(result, Some("192.168.1.10:56324".parse().unwrap()));
    }

    #[tokio::test]
    async fn parses_v1_unknown() {
        let result = run_with_header(b"PROXY UNKNOWN\r\n", Vec::new()).await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn parses_v2_tcp4() {
        let mut header = Vec::new();
        header.extend_from_slice(V2_SIGNATURE);
        header.push(0x21); // version 2, PROXY
        header.push(0x11); // AF_INET, STREAM
        header.extend_from_slice(&12u16.to_be_bytes());
        header.extend_from_slice(&[192, 168, 1, 10]); // source
        header.extend_from_slice(&[10, 0, 0, 1]); // destination
        header.extend_from_slice(&56324u16.to_be_bytes());
        header.extend_from_slice(&8080u16.to_be_bytes());
        let result = run_with_header(Box::leak(header.into_boxed_slice()), Vec::new()).await;
        assert_eq!(result, Some("192.168.1.10:56324".parse().unwrap()));
    }

    #[tokio::test]
    async fn ignores_headers_from_untrusted_proxies() {
        let trusted = vec![parse_cidr("10.0.0.0/8").unwrap()];
        let result = run_with_header(b"PROXY TCP4 192.168.1.10 10.0.0.1 1 2\r\n", trusted).await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn rejects_garbage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(b"GARBAGE").await.unwrap();
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        assert!(read_header(&mut stream, &[]).await.is_err());
        client.await.unwrap();
    }
}

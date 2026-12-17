//! minimal http/1.1 post client over std::net for VictoriaMetrics and VictoriaLogs.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

struct ParsedUrl<'a> {
    host: &'a str,
    port: u16,
    target: &'a str,
}

fn parse_http_url(url: &str) -> io::Result<ParsedUrl<'_>> {
    let rest = url.strip_prefix("http://").ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "only http:// urls supported")
    })?;
    let (authority, target) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid port"))?,
        ),
        None => (authority, 80),
    };
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty host"));
    }
    Ok(ParsedUrl { host, port, target })
}

pub fn post(url: &str, content_type: &str, body: &[u8]) -> io::Result<()> {
    let parsed = parse_http_url(url)?;
    let addr = (parsed.host, parsed.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "could not resolve host"))?;
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let host_header = if parsed.port == 80 {
        parsed.host.to_string()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    write!(
        stream,
        "POST {} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        parsed.target,
        body.len(),
    )?;
    stream.write_all(body)?;
    stream.flush()?;

    let mut head = [0u8; 256];
    let n = stream.read(&mut head)?;
    let line = std::str::from_utf8(&head[..n])
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("");
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if (200..300).contains(&code) {
        Ok(())
    } else {
        Err(io::Error::other(format!("http post failed: {line}")))
    }
}

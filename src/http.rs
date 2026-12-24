//! HTTP client setup and inspection of links.

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use percent_encoding::percent_decode_str;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, RANGE};
use reqwest::{Client, StatusCode};
use std::net::IpAddr;
use std::time::Duration;

const EDGE: u64 = 64 * 1024;

/// Network connections with an IPv4 address, as (name, address).
pub fn networks() -> Vec<(String, IpAddr)> {
    let usable = |i: &if_addrs::Interface| i.ip().is_ipv4() && !i.is_loopback() && !i.is_link_local();
    if_addrs::get_if_addrs().unwrap_or_default().into_iter().filter(usable).map(|i| (i.name.clone(), i.ip())).collect()
}

/// A client that sends its traffic through one network connection, or through
/// the system default when `via` is `None`.
pub fn client(via: Option<&(String, IpAddr)>) -> Result<Client> {
    let mut b = Client::builder()
        .user_agent(concat!("braid/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(20))
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(30));
    if let Some((_name, ip)) = via {
        // Windows picks the network card from the source address. Unix systems
        // follow the routing table regardless, so name the card as well.
        b = b.local_address(*ip);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            b = b.interface(_name);
        }
    }
    Ok(b.build()?)
}

pub struct Probe {
    pub name: String,
    pub size: u64,
    /// Identifies the file by content, so different links to it match.
    pub print: [u8; 32],
}

/// Find out what a link points to and whether it can be split.
pub async fn probe(c: &Client, url: &str) -> Result<Probe> {
    let parsed = reqwest::Url::parse(url).context("that is not a valid link")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("only http and https links are supported");
    }
    let r = ask(c, url, 0, EDGE - 1).await?;
    let status = r.status();
    let page = header(r.headers(), CONTENT_TYPE).is_some_and(|t| t.starts_with("text/html"));
    if page && status.is_success() {
        bail!("this link opens a web page, not a file. Copy the direct download link instead");
    }
    if status == StatusCode::OK {
        bail!("this server does not support partial downloads, so the file cannot be split");
    }
    if status != StatusCode::PARTIAL_CONTENT {
        bail!("the server answered {status}");
    }
    let (_, size) = content_range(r.headers()).context("the server did not say how big the file is")?;
    let name = file_name(r.headers(), r.url());
    let head = limited(r, EDGE).await?;
    let tail = if size > EDGE {
        let r = ask(c, url, size - EDGE, size - 1).await?;
        if r.status() != StatusCode::PARTIAL_CONTENT {
            bail!("the server answered {} when asked for the end of the file", r.status());
        }
        limited(r, EDGE).await?
    } else {
        Vec::new()
    };
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes()).update(&head).update(&tail);
    Ok(Probe { name, size, print: *h.finalize().as_bytes() })
}

/// Request part of a file. Tries a few times, because mobile connections often
/// fail for a moment.
async fn ask(c: &Client, url: &str, from: u64, to: u64) -> Result<reqwest::Response> {
    let mut tries = 1;
    loop {
        match c.get(url).header(RANGE, format!("bytes={from}-{to}")).send().await {
            Ok(r) => return Ok(r),
            Err(_) if tries < 3 => {
                tokio::time::sleep(Duration::from_secs(tries)).await;
                tries += 1;
            }
            Err(e) => return Err(plain(e)),
        }
    }
}

async fn limited(mut r: reqwest::Response, max: u64) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    while let Some(c) = r.chunk().await.map_err(plain)? {
        let c: Bytes = c;
        out.extend_from_slice(&c);
        if out.len() as u64 > max {
            bail!("the server sent more data than was asked for");
        }
    }
    Ok(out)
}

/// Describe a network error in words, without echoing the link, which may
/// contain a private token.
pub fn plain(e: reqwest::Error) -> anyhow::Error {
    let what = if e.is_timeout() {
        "the connection timed out"
    } else if e.is_connect() {
        "could not connect to the server"
    } else {
        "the connection was interrupted"
    };
    let mut cause = String::new();
    let mut s: Option<&dyn std::error::Error> = std::error::Error::source(&e);
    while let Some(x) = s {
        cause = x.to_string();
        s = x.source();
    }
    if cause.is_empty() { anyhow::anyhow!("{what}") } else { anyhow::anyhow!("{what} ({cause})") }
}

fn header(h: &HeaderMap, k: reqwest::header::HeaderName) -> Option<&str> {
    h.get(k)?.to_str().ok()
}

/// Start offset and total size from `Content-Range`.
pub fn content_range(h: &HeaderMap) -> Option<(u64, u64)> {
    let (range, total) = header(h, CONTENT_RANGE)?.strip_prefix("bytes ")?.split_once('/')?;
    Some((range.split_once('-')?.0.trim().parse().ok()?, total.trim().parse().ok()?))
}

fn file_name(h: &HeaderMap, url: &reqwest::Url) -> String {
    let from_header = h.get(CONTENT_DISPOSITION).and_then(|v| disposition(&String::from_utf8_lossy(v.as_bytes())));
    let from_url = || {
        let last = url.path_segments()?.rfind(|s| !s.is_empty())?;
        Some(percent_decode_str(last).decode_utf8_lossy().into_owned())
    };
    crate::disk::safe_name(&from_header.or_else(from_url).unwrap_or_default())
}

fn disposition(v: &str) -> Option<String> {
    let mut plain = None;
    for part in v.split(';').map(str::trim) {
        let Some((k, val)) = part.split_once('=') else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let enc = val.trim().trim_matches('"').splitn(3, '\'').nth(2)?;
                return Some(percent_decode_str(enc).decode_utf8_lossy().into_owned());
            }
            "filename" => plain = Some(val.trim().trim_matches('"').to_string()),
            _ => {}
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn adding_a_link_survives_a_brief_outage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        crate::use_ring();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/a.bin", l.local_addr().unwrap());
        tokio::spawn(async move {
            for n in 0.. {
                let (mut s, _) = l.accept().await.unwrap();
                if n < 2 {
                    continue; // hang up without an answer
                }
                let _ = s.read(&mut [0; 2048]).await;
                let head = "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-4/5\r\ncontent-length: 5\r\n\r\nhello";
                s.write_all(head.as_bytes()).await.unwrap();
            }
        });
        let p = probe(&client(None).unwrap(), &url).await.unwrap();
        assert_eq!((p.size, p.name.as_str()), (5, "a.bin"));
    }

    #[test]
    fn reads_names_from_headers() {
        assert_eq!(disposition("attachment; filename=\"a b.iso\"").unwrap(), "a b.iso");
        assert_eq!(disposition("attachment; filename=x.bin; filename*=UTF-8''%E2%82%AC.bin").unwrap(), "€.bin");
        assert_eq!(disposition("inline"), None);
    }
}

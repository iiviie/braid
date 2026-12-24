//! Authenticated connections between machines of one crew.
//!
//! Both sides prove they know the crew secret, then derive fresh keys for the
//! connection. Frames are encrypted. Piece contents travel outside of frames
//! and are checked against a hash that was sent inside one.

use anyhow::{Context, Result, bail};
use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit, Nonce, aead::Aead};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const MAGIC: &[u8; 4] = b"BRD1";
const HELLO: usize = 54;
const MAX_FRAME: usize = 1 << 20;
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Control = 0,
    Data = 1,
}

/// What a caller says before anything is proven.
pub struct Hello {
    pub crew: [u8; 8],
    pub slot: u8,
    pub kind: Kind,
    pub session: u64,
    raw: [u8; HELLO],
}

pub struct Keys {
    send: ChaCha20Poly1305,
    recv: ChaCha20Poly1305,
}

fn nonce32() -> Result<[u8; 32]> {
    let mut n = [0; 32];
    getrandom::fill(&mut n).ok().context("no source of randomness")?;
    Ok(n)
}

fn proof(secret: &[u8], who: &[u8], hello: &[u8], reply: &[u8]) -> blake3::Hash {
    let key = blake3::derive_key("braid 2026 handshake", secret);
    blake3::Hasher::new_keyed(&key).update(who).update(hello).update(reply).finalize()
}

fn keys(secret: &[u8], hello: &[u8], reply: &[u8], caller: bool) -> Keys {
    let all = [secret, hello, reply].concat();
    let make = |ctx| ChaCha20Poly1305::new(&Key::from(blake3::derive_key(ctx, &all)));
    let (a, b) = (make("braid 2026 caller to listener"), make("braid 2026 listener to caller"));
    if caller { Keys { send: a, recv: b } } else { Keys { send: b, recv: a } }
}

/// Open a connection. Returns the other machine's slot.
pub async fn call<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    secret: &[u8],
    crew: [u8; 8],
    slot: u8,
    kind: Kind,
    session: u64,
) -> Result<(u8, Keys)> {
    let mut hello = [0u8; HELLO];
    hello[..4].copy_from_slice(MAGIC);
    hello[4..12].copy_from_slice(&crew);
    hello[12] = slot;
    hello[13] = kind as u8;
    hello[14..22].copy_from_slice(&session.to_le_bytes());
    hello[22..].copy_from_slice(&nonce32()?);
    timeout(PATIENCE, async {
        s.write_all(&hello).await?;
        let mut reply = [0u8; 65];
        s.read_exact(&mut reply).await?;
        let (body, mac) = reply.split_at(33);
        if proof(secret, b"listener", &hello, body) != <[u8; 32]>::try_from(mac)? {
            bail!("the other machine does not have the right ticket");
        }
        s.write_all(proof(secret, b"caller", &hello, body).as_bytes()).await?;
        Ok((body[0], keys(secret, &hello, body, true)))
    })
    .await
    .context("the other machine did not answer in time")?
}

pub async fn read_hello<S: AsyncRead + Unpin>(s: &mut S) -> Result<Hello> {
    let mut raw = [0u8; HELLO];
    timeout(PATIENCE, s.read_exact(&mut raw)).await??;
    if &raw[..4] != MAGIC {
        bail!("not a braid connection");
    }
    let kind = match raw[13] {
        0 => Kind::Control,
        1 => Kind::Data,
        _ => bail!("unknown connection type"),
    };
    Ok(Hello { crew: raw[4..12].try_into()?, slot: raw[12], kind, session: u64::from_le_bytes(raw[14..22].try_into()?), raw })
}

/// Accept a connection after `read_hello` has identified the crew.
pub async fn answer<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, h: &Hello, secret: &[u8], slot: u8) -> Result<Keys> {
    let mut body = [0u8; 33];
    body[0] = slot;
    body[1..].copy_from_slice(&nonce32()?);
    timeout(PATIENCE, async {
        let mut out = body.to_vec();
        out.extend_from_slice(proof(secret, b"listener", &h.raw, &body).as_bytes());
        s.write_all(&out).await?;
        let mut mac = [0u8; 32];
        s.read_exact(&mut mac).await?;
        if proof(secret, b"caller", &h.raw, &body) != mac {
            bail!("the other machine does not have the right ticket");
        }
        Ok(keys(secret, &h.raw, &body, false))
    })
    .await?
}

pub struct Tx<W> {
    pub w: W,
    c: ChaCha20Poly1305,
    n: u64,
}
pub struct Rx<R> {
    pub r: R,
    c: ChaCha20Poly1305,
    n: u64,
}

pub fn channel<R, W>(r: R, w: W, k: Keys) -> (Rx<R>, Tx<W>) {
    (Rx { r, c: k.recv, n: 0 }, Tx { w, c: k.send, n: 0 })
}

fn counter(n: &mut u64) -> Nonce {
    let mut b = [0u8; 12];
    b[4..].copy_from_slice(&n.to_le_bytes());
    *n += 1;
    b.into()
}

impl<W: AsyncWrite + Unpin> Tx<W> {
    /// Send a frame. The first byte of `body` says what it is.
    pub async fn send(&mut self, body: &[u8]) -> Result<()> {
        let sealed = self.c.encrypt(&counter(&mut self.n), body).ok().context("could not encrypt")?;
        let mut out = Vec::with_capacity(4 + sealed.len());
        out.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
        out.extend_from_slice(&sealed);
        Ok(self.w.write_all(&out).await?)
    }
}

impl<R: AsyncRead + Unpin> Rx<R> {
    /// Receive a frame, which is never empty.
    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        let n = self.r.read_u32_le().await? as usize;
        if n > MAX_FRAME {
            bail!("the other machine sent an oversized message");
        }
        let mut b = vec![0; n];
        self.r.read_exact(&mut b).await?;
        let v = self.c.decrypt(&counter(&mut self.n), &b[..]).ok().context("a message was altered on the way")?;
        if v.is_empty() {
            bail!("the other machine sent an empty message");
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pair(a: &'static [u8], b: &'static [u8]) -> (Result<(u8, Keys)>, Result<Keys>) {
        let (mut x, mut y) = tokio::io::duplex(4096);
        tokio::join!(
            async move { call(&mut x, a, [1; 8], 1, Kind::Data, 77).await },
            async move {
                let h = read_hello(&mut y).await?;
                assert_eq!((h.crew, h.slot, h.kind, h.session), ([1; 8], 1, Kind::Data, 77));
                answer(&mut y, &h, b, 0).await
            }
        )
    }

    #[tokio::test]
    async fn only_the_right_secret_gets_in() {
        let (a, b) = pair(b"same", b"same").await;
        assert_eq!(a.unwrap().0, 0);
        assert!(b.is_ok());
        let (a, b) = pair(b"same", b"other").await;
        assert!(a.is_err() && b.is_err());
    }

    #[tokio::test]
    async fn frames_round_trip_and_reject_tampering() {
        let (a, b) = pair(b"k", b"k").await;
        let (x, y) = tokio::io::duplex(4096);
        let (_, mut tx) = channel(tokio::io::empty(), x, a.unwrap().1);
        let (mut rx, _) = channel(y, tokio::io::sink(), b.unwrap());
        tx.send(b"\x01hello").await.unwrap();
        tx.send(b"\x02again").await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), b"\x01hello");
        assert_eq!(rx.recv().await.unwrap(), b"\x02again");
        let mut sealed = tx.c.encrypt(&counter(&mut tx.n), &b"\x03x"[..]).unwrap();
        sealed[0] ^= 1;
        tx.w.write_u32_le(sealed.len() as u32).await.unwrap();
        tx.w.write_all(&sealed).await.unwrap();
        assert!(rx.recv().await.is_err());
    }
}

//! Finds the other machines of a crew and copies pieces between them.
//!
//! Each pair of machines has one control connection, which carries what each
//! side has and is working on, and several data connections. Whoever managed
//! to connect opens all of them, so one side behind a firewall is fine.

use crate::board::Hash;
use crate::engine::Engine;
use crate::job::{Job, PeerInfo};
use crate::ticket::unhex;
use crate::wire::{self, Keys, Kind, Rx, Tx};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

pub const PORT: u16 = 7718;
const DATA_CONNS: usize = 4;
/// Bytes requested ahead on each data connection.
const AHEAD: u64 = 16 << 20;
const CHUNK: usize = 1 << 20;
/// How soon the other side hears about a new claim. Anything it downloads in
/// the meantime may be a duplicate, so this is kept short.
const TICK: Duration = Duration::from_millis(25);
/// How often it hears about progress within existing claims.
const PROGRESS: Duration = Duration::from_millis(250);
const SILENCE: Duration = Duration::from_secs(8);

const HELLO: u8 = 1;
const HAVE: u8 = 2;
const SPANS: u8 = 3;
const DELIVERED: u8 = 4;
const WANT: u8 = 5;
const PIECE: u8 = 6;

/// A live control connection with one machine.
pub struct Session {
    id: u64,
    slot: u8,
    closed: watch::Sender<bool>,
}

#[derive(Serialize, Deserialize)]
struct Intro {
    name: String,
    session: u64,
}

struct Ids {
    secret: Vec<u8>,
    crew: [u8; 8],
    slot: u8,
}

fn ids(j: &Job) -> Ids {
    let m = j.meta.lock().unwrap();
    Ids {
        secret: unhex(&m.secret).unwrap_or_default(),
        crew: unhex(&j.id).unwrap_or_default().try_into().unwrap_or_default(),
        slot: m.slot,
    }
}

/// Start listening for other machines. Returns the port in use.
pub async fn start(eng: Arc<Engine>, port: u16, discover: bool) -> Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .await
        .with_context(|| format!("port {port} is in use. Is braid already running?"))?;
    let port = l.local_addr()?.port();
    let e = eng.clone();
    tokio::spawn(async move {
        loop {
            match l.accept().await {
                Ok((s, addr)) => {
                    let e = e.clone();
                    tokio::spawn(async move {
                        let _ = accept(e, s, addr).await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    });
    if discover {
        tokio::spawn(async move {
            if let Err(e) = announce(eng, port).await {
                eprintln!("automatic discovery is off: {e}");
            }
        });
    }
    Ok(port)
}

// ---- discovery -----------------------------------------------------------

/// Announce our downloads on every local network and call machines that
/// announce the same ones.
///
/// Announcements are also answered directly. A firewall that blocks incoming
/// traffic usually lets through replies, so that side can then call us.
async fn announce(eng: Arc<Engine>, port: u16) -> Result<()> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    s.set_reuse_address(true)?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    let sock = UdpSocket::from_std(s.into())?;
    let packet = |j: &Job, reply: bool| {
        let i = ids(j);
        let mut p = b"BRDA".to_vec();
        p.extend_from_slice(&i.crew);
        p.push(i.slot);
        p.extend_from_slice(&port.to_le_bytes());
        p.push(reply as u8);
        p
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let nets: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|i| match i.addr {
                        if_addrs::IfAddr::V4(v) if !v.ip.is_loopback() => v.broadcast,
                        _ => None,
                    })
                    .collect();
                for j in eng.jobs() {
                    if j.meta.lock().unwrap().crew < 2 {
                        continue;
                    }
                    for n in &nets {
                        let _ = sock.send_to(&packet(&j, false), (*n, PORT)).await;
                    }
                }
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((16, from)) = r else { continue };
                if &buf[..4] != b"BRDA" {
                    continue;
                }
                let crew = crate::ticket::hex(&buf[4..12]);
                let (slot, peer_port, reply) = (buf[12], u16::from_le_bytes([buf[13], buf[14]]), buf[15] == 1);
                let Some(j) = eng.job(&crew) else { continue };
                if slot == ids(&j).slot {
                    continue;
                }
                if !reply {
                    let _ = sock.send_to(&packet(&j, true), from).await;
                }
                meet(&eng, &j, slot, SocketAddr::new(from.ip(), peer_port));
            }
        }
    }
}

/// Call a machine we heard from, unless we are already in touch.
fn meet(eng: &Arc<Engine>, j: &Arc<Job>, slot: u8, addr: SocketAddr) {
    let busy = move |j: &Job| j.sessions.lock().unwrap().iter().any(|s| s.slot == slot);
    if busy(j) || !j.calling.lock().unwrap().insert(slot) {
        return;
    }
    let (eng, j) = (eng.clone(), j.clone());
    tokio::spawn(async move {
        // Both sides hear each other at about the same time, so let one go
        // first and only call from the other side if that did not work.
        if ids(&j).slot > slot {
            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
        if !busy(&j) {
            let _ = call(eng, j.clone(), addr).await;
        }
        j.calling.lock().unwrap().remove(&slot);
    });
}

// ---- connections ---------------------------------------------------------

async fn dial(addr: SocketAddr) -> Result<TcpStream> {
    let s = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(addr))
        .await
        .context("no answer")?
        .context("could not connect")?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// Connect to another machine and stay connected. Returns when it ends.
pub async fn call(eng: Arc<Engine>, j: Arc<Job>, addr: SocketAddr) -> Result<()> {
    let i = ids(&j);
    let mut s = dial(addr).await?;
    let (slot, keys) = wire::call(&mut s, &i.secret, i.crew, i.slot, Kind::Control, 0).await?;
    if slot == i.slot {
        bail!("that is this machine");
    }
    session(eng, j, s, keys, slot, addr, true).await
}

/// Connect to an address the user typed, and report if that fails.
pub async fn connect(eng: Arc<Engine>, j: Arc<Job>, addr: SocketAddr) -> Result<()> {
    let before = j.sessions.lock().unwrap().len();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let k = j.clone();
    tokio::spawn(async move { tx.send(call(eng, k, addr).await) });
    let joined = async {
        while j.sessions.lock().unwrap().len() <= before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        r = rx => r?.with_context(|| format!("could not reach braid at {addr}")),
        _ = joined => Ok(()),
    }
}

async fn accept(eng: Arc<Engine>, mut s: TcpStream, addr: SocketAddr) -> Result<()> {
    s.set_nodelay(true)?;
    let h = wire::read_hello(&mut s).await?;
    let j = eng.job(&crate::ticket::hex(&h.crew)).context("unknown crew")?;
    let i = ids(&j);
    if h.slot == i.slot {
        bail!("two machines used the same ticket");
    }
    let keys = wire::answer(&mut s, &h, &i.secret, i.slot).await?;
    match h.kind {
        Kind::Control => session(eng, j, s, keys, h.slot, addr, false).await,
        Kind::Data => {
            let sess = {
                let all = j.sessions.lock().unwrap();
                all.iter().find(|x| x.slot == h.slot && x.id == h.session).cloned()
            };
            data(j, sess.context("no such session")?, s, keys).await
        }
    }
}

async fn session(
    eng: Arc<Engine>,
    j: Arc<Job>,
    s: TcpStream,
    keys: Keys,
    slot: u8,
    addr: SocketAddr,
    caller: bool,
) -> Result<()> {
    let (r, w) = s.into_split();
    let (mut rx, mut tx) = wire::channel(r, w, keys);

    // The listener names the session, and refuses if there already is one.
    let mut id = [0u8; 8];
    getrandom::fill(&mut id).ok().context("no source of randomness")?;
    let mine = Intro { name: eng.settings().name, session: u64::from_le_bytes(id) };
    let hello = |i: &Intro| [&[HELLO][..], &serde_json::to_vec(i).unwrap()].concat();
    let sess = |id| Arc::new(Session { id, slot, closed: watch::channel(false).0 });
    let register = |s: &Arc<Session>| {
        let mut all = j.sessions.lock().unwrap();
        if all.iter().any(|x| x.slot == slot) {
            bail!("already connected");
        }
        all.push(s.clone());
        Ok(())
    };
    let read_intro = async |rx: &mut Rx<OwnedReadHalf>| -> Result<Intro> {
        let f = tokio::time::timeout(SILENCE, rx.recv()).await??;
        if f[0] != HELLO {
            bail!("unexpected message");
        }
        Ok(serde_json::from_slice(&f[1..])?)
    };
    let (me, theirs) = if caller {
        tx.send(&hello(&mine)).await?;
        let theirs = read_intro(&mut rx).await?;
        let me = sess(theirs.session);
        register(&me)?;
        (me, theirs)
    } else {
        let theirs = read_intro(&mut rx).await?;
        let me = sess(mine.session);
        register(&me)?;
        let _ = tx.send(&hello(&mine)).await;
        (me, theirs)
    };

    let _cleanup = Cleanup(&j, me.clone());
    j.board.lock().unwrap().peer_joined(slot);
    let name: String = theirs.name.chars().filter(|c| !c.is_control()).take(40).collect();
    j.peers.lock().unwrap().insert(slot, PeerInfo { name, addr: addr.ip().to_string(), pieces: 0 });

    let mut lanes = JoinSet::new();
    if caller {
        for _ in 0..DATA_CONNS {
            lanes.spawn(lane(j.clone(), me.clone(), addr));
        }
    }
    // Reading is not safe to interrupt halfway, so it gets its own task.
    let (in_tx, mut in_rx) = mpsc::channel(64);
    lanes.spawn(async move {
        while let Ok(f) = rx.recv().await {
            if in_tx.send(f).await.is_err() {
                return;
            }
        }
    });

    let mut sent = 0;
    let mut told: Vec<(u64, u64)> = vec![];
    let mut told_delivered = false;
    let mut last_out = Instant::now();
    let mut last_spans = Instant::now();
    let mut last_in = Instant::now();
    let mut tick = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            f = in_rx.recv() => {
                let Some(f) = f else { return Ok(()) };
                last_in = Instant::now();
                handle(&j, slot, &f)?;
            }
            _ = tick.tick() => {
                if j.gone.load(SeqCst) || last_in.elapsed() > SILENCE {
                    return Ok(());
                }
                // Pieces first: a span must not disappear before the pieces
                // it produced are known, or the other side would fetch them.
                loop {
                    let batch = have_batch(&j, &mut sent);
                    if batch.len() == 1 {
                        break;
                    }
                    tx.send(&batch).await?;
                    last_out = Instant::now();
                }
                let (spans, complete) = {
                    let b = j.board.lock().unwrap();
                    (b.spans(), b.complete())
                };
                let spans = if j.running() { spans } else { vec![] };
                let ends = |v: &[(u64, u64)]| v.iter().map(|s| s.1).collect::<Vec<_>>();
                let moved = spans != told && last_spans.elapsed() > PROGRESS;
                if ends(&spans) != ends(&told) || moved || last_out.elapsed() > Duration::from_secs(2) {
                    let mut m = vec![SPANS];
                    for (s, e) in &spans {
                        m.extend_from_slice(&s.to_le_bytes());
                        m.extend_from_slice(&e.to_le_bytes());
                    }
                    tx.send(&m).await?;
                    told = spans;
                    last_out = Instant::now();
                    last_spans = last_out;
                }
                if complete && !told_delivered && j.meta.lock().unwrap().done {
                    tx.send(&[DELIVERED]).await?;
                    told_delivered = true;
                }
            }
        }
    }
}

/// Up to 4096 pieces the other side has not been told about.
fn have_batch(j: &Job, sent: &mut usize) -> Vec<u8> {
    let b = j.board.lock().unwrap();
    let log = j.log.lock().unwrap();
    let mut m = vec![HAVE];
    for &p in log[*sent..].iter().take(4096) {
        m.extend_from_slice(&p.to_le_bytes());
        m.extend_from_slice(&b.hash_of(p as usize).unwrap_or_default());
        *sent += 1;
    }
    m
}

fn handle(j: &Arc<Job>, slot: u8, f: &[u8]) -> Result<()> {
    let (kind, body) = (f[0], &f[1..]);
    match kind {
        HAVE => {
            let pieces: Vec<(usize, Hash)> = body
                .chunks_exact(36)
                .map(|c| (u32::from_le_bytes(c[..4].try_into().unwrap()) as usize, c[4..].try_into().unwrap()))
                .collect();
            if let Err(p) = j.board.lock().unwrap().peer_has(slot, &pieces) {
                j.conflict(p);
                bail!("different data");
            }
            if let Some(i) = j.peers.lock().unwrap().get_mut(&slot) {
                i.pieces += pieces.len();
            }
            j.wake.notify_waiters();
        }
        SPANS => {
            let spans = body
                .chunks_exact(16)
                .take(1024)
                .map(|c| {
                    (u64::from_le_bytes(c[..8].try_into().unwrap()), u64::from_le_bytes(c[8..].try_into().unwrap()))
                })
                .filter(|(s, e)| s < e)
                .collect();
            j.board.lock().unwrap().peer_spans(slot, spans);
        }
        DELIVERED => {
            let mut m = j.meta.lock().unwrap();
            if !m.want_full && !m.delivered {
                m.delivered = true;
                drop(m);
                j.set_running(false);
            }
        }
        _ => {} // from a newer version
    }
    Ok(())
}

struct Cleanup<'a>(&'a Arc<Job>, Arc<Session>);
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let _ = self.1.closed.send_replace(true);
        self.0.sessions.lock().unwrap().retain(|s| s.id != self.1.id);
        self.0.peers.lock().unwrap().remove(&self.1.slot);
        self.0.board.lock().unwrap().peer_left(self.1.slot);
        self.0.wake.notify_waiters();
    }
}

// ---- data ----------------------------------------------------------------

/// Keep one data connection open for as long as the session lasts.
async fn lane(j: Arc<Job>, sess: Arc<Session>, addr: SocketAddr) {
    let i = ids(&j);
    while !*sess.closed.borrow() {
        let r = async {
            let mut s = dial(addr).await?;
            let (_, keys) = wire::call(&mut s, &i.secret, i.crew, i.slot, Kind::Data, sess.id).await?;
            data(j.clone(), sess.clone(), s, keys).await
        };
        let _ = r.await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

enum Out {
    Want(u32),
    Serve(u32),
}

/// Pieces asked for on one connection. They go back to the pool if it drops.
struct Pending<'a>(&'a Job, Mutex<HashSet<usize>>);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut b = self.0.board.lock().unwrap();
        self.1.lock().unwrap().iter().for_each(|&p| b.pull_failed(p));
    }
}

async fn data(j: Arc<Job>, sess: Arc<Session>, s: TcpStream, keys: Keys) -> Result<()> {
    let (r, w) = s.into_split();
    let (rx, tx) = wire::channel(r, w, keys);
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let pending = Pending(&j, Mutex::default());
    let mut closed = sess.closed.subscribe();
    let ahead = (AHEAD / j.meta.lock().unwrap().piece).clamp(2, 16) as usize;
    tokio::select! {
        r = receive(&j, sess.slot, rx, &out_tx, &pending) => r,
        r = transmit(&j, tx, out_rx) => r,
        r = request(&j, sess.slot, &out_tx, &pending, ahead) => r,
        _ = closed.wait_for(|c| *c) => Ok(()),
    }
}

/// Keep enough requests queued that the link never waits for us.
async fn request(
    j: &Arc<Job>,
    slot: u8,
    out: &mpsc::UnboundedSender<Out>,
    pending: &Pending<'_>,
    ahead: usize,
) -> Result<()> {
    loop {
        while pending.1.lock().unwrap().len() < ahead {
            let Some(p) = j.board.lock().unwrap().pull(slot) else { break };
            pending.1.lock().unwrap().insert(p);
            out.send(Out::Want(p as u32))?;
        }
        tokio::select! {
            _ = j.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

async fn transmit(j: &Arc<Job>, mut tx: Tx<OwnedWriteHalf>, mut out: mpsc::UnboundedReceiver<Out>) -> Result<()> {
    while let Some(o) = out.recv().await {
        match o {
            Out::Want(p) => {
                let mut m = vec![WANT];
                m.extend_from_slice(&p.to_le_bytes());
                tx.send(&m).await?;
            }
            Out::Serve(p) => {
                let (hash, origin, (mut at, end)) = {
                    let b = j.board.lock().unwrap();
                    let hash = b.hash_of(p as usize).context("asked for a piece we do not have")?;
                    (hash, b.origin_of(p as usize), b.piece_range(p as usize))
                };
                let mut m = vec![PIECE];
                m.extend_from_slice(&p.to_le_bytes());
                m.push(origin);
                m.extend_from_slice(&hash);
                tx.send(&m).await?;
                let read = |at: u64, mut buf: Vec<u8>| {
                    let j = j.clone();
                    let n = CHUNK.min((end - at) as usize);
                    tokio::task::spawn_blocking(move || {
                        buf.resize(n, 0);
                        j.file.read_at(&mut buf, at).map(|_| buf)
                    })
                };
                // Read the next part from disk while sending the current one.
                let mut next = Some(read(at, Vec::new()));
                let mut spare = Vec::new();
                while let Some(h) = next.take() {
                    let buf = h.await??;
                    at += buf.len() as u64;
                    if at < end {
                        next = Some(read(at, std::mem::take(&mut spare)));
                    }
                    tx.w.write_all(&buf).await?;
                    j.lan_out.add(buf.len() as u64);
                    spare = buf;
                }
            }
        }
    }
    Ok(())
}

async fn receive(
    j: &Arc<Job>,
    slot: u8,
    mut rx: Rx<OwnedReadHalf>,
    out: &mpsc::UnboundedSender<Out>,
    pending: &Pending<'_>,
) -> Result<()> {
    let mut busy: Option<JoinHandle<Result<(usize, Vec<u8>)>>> = None;
    loop {
        let f = rx.recv().await?;
        let index = |f: &[u8]| f.get(1..5).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        match f[0] {
            WANT => {
                let p = index(&f).context("short message")?;
                if p as usize >= j.board.lock().unwrap().pieces() {
                    bail!("asked for a piece that does not exist");
                }
                out.send(Out::Serve(p))?;
            }
            PIECE if f.len() == 38 => {
                let p = index(&f).context("short message")? as usize;
                if !pending.1.lock().unwrap().contains(&p) {
                    bail!("sent a piece we did not ask for");
                }
                let (origin, want) = (f[5], Hash::try_from(&f[6..38])?);
                let (at, end) = j.board.lock().unwrap().piece_range(p);
                let mut buf = Vec::new();
                if let Some(t) = busy.take() {
                    let (q, spare) = t.await??;
                    pending.1.lock().unwrap().remove(&q);
                    buf = spare;
                }
                buf.resize((end - at) as usize, 0);
                for part in buf.chunks_mut(CHUNK) {
                    tokio::time::timeout(SILENCE, rx.r.read_exact(part)).await??;
                    j.lan_in.add(part.len() as u64);
                }
                // Check it before it touches the file, and meanwhile start
                // receiving the next one.
                let j = j.clone();
                busy = Some(tokio::task::spawn_blocking(move || {
                    if *blake3::hash(&buf).as_bytes() == want {
                        j.file.write_at(&buf, at)?;
                        j.piece_done(p, want, origin);
                    } else {
                        // Their copy is damaged, so get this piece elsewhere.
                        j.board.lock().unwrap().peer_lost(slot, p);
                    }
                    j.wake.notify_waiters();
                    Ok((p, buf))
                }));
            }
            _ => bail!("unexpected message"),
        }
    }
}

/// Read an address typed by the user, with or without a port.
pub fn parse_addr(s: &str) -> Result<SocketAddr> {
    let s = s.trim();
    s.parse::<SocketAddr>()
        .or_else(|_| s.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, PORT)))
        .context("enter an address like 192.168.1.20")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::*;

    /// Pause between 64 KiB blocks that makes 8 connections add up to about
    /// 100 Mbps, a typical home connection.
    const HOME: u64 = 40;

    struct Pair {
        _dir: tempfile::TempDir,
        a: Arc<Engine>,
        b: Arc<Engine>,
        ja: Arc<Job>,
        jb: Arc<Job>,
        addr: SocketAddr,
        origin: Arc<Origin>,
    }

    async fn pair(o: Origin) -> Pair {
        let dir = tempfile::tempdir().unwrap();
        let (origin, url) = origin(o).await;
        let (a, b) = (engine(dir.path(), "a"), engine(dir.path(), "b"));
        let port = start(a.clone(), 0, false).await.unwrap();
        start(b.clone(), 0, false).await.unwrap();
        let ja = a.add(&url).await.unwrap();
        let jb = b.join(&a.tickets(&ja, 1).unwrap()[0], None).await.unwrap();
        Pair { _dir: dir, a, b, ja, jb, addr: ([127, 0, 0, 1], port).into(), origin }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parts_downloaded_apart_are_merged() {
        let p = pair(Origin { data: noise(40_000_000), delay_ms: HOME, ..Default::default() }).await;
        let got = |j: &Job| j.board.lock().unwrap().have_bytes();
        until("both halves", 30, || got(&p.ja) + got(&p.jb) > 34_000_000).await;
        assert!(p.jb.board.lock().unwrap().has(38), "the helper should start from the back");
        assert!(got(&p.jb) > 10_000_000);
        tokio::spawn(call(p.b.clone(), p.jb.clone(), p.addr));
        until("merge", 20, || done(&p.ja)).await;
        assert!(content(&p.ja) == p.origin.data);
        until("the helper to hear about it", 5, || p.jb.meta.lock().unwrap().delivered).await;
        assert!(p.ja.lan_in.total() > 10_000_000);
        assert_eq!(p.jb.lan_in.total(), 0, "the helper does not need the lead's pieces");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connected_machines_do_not_repeat_work() {
        let p = pair(Origin { data: noise(60_000_000), delay_ms: HOME, ..Default::default() }).await;
        // The lead calls the helper this time.
        let port = start(p.b.clone(), 0, false).await.unwrap();
        tokio::spawn(call(p.a.clone(), p.ja.clone(), ([127, 0, 0, 1], port).into()));
        until("download", 30, || done(&p.ja)).await;
        assert!(content(&p.ja) == p.origin.data);
        let fetched = p.ja.net.total() + p.jb.net.total();
        let waste = fetched as f64 / 60_000_000.0 - 1.0;
        println!("downloaded twice: {:.1}%", waste * 100.0);
        assert!(waste < 0.12, "{:.0}% was downloaded twice", waste * 100.0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_connection_is_picked_up_again() {
        let p = pair(Origin { data: noise(40_000_000), delay_ms: HOME, ..Default::default() }).await;
        for _ in 0..4 {
            let t = tokio::spawn(call(p.b.clone(), p.jb.clone(), p.addr));
            tokio::time::sleep(Duration::from_millis(250)).await;
            t.abort();
            until("both sides to notice", 12, || {
                p.ja.sessions.lock().unwrap().is_empty() && p.jb.sessions.lock().unwrap().is_empty()
            })
            .await;
        }
        tokio::spawn(call(p.b.clone(), p.jb.clone(), p.addr));
        until("download", 30, || done(&p.ja)).await;
        assert!(content(&p.ja) == p.origin.data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn damaged_pieces_are_not_accepted() {
        let p = pair(Origin { data: noise(20_000_000), delay_ms: 10, ..Default::default() }).await;
        until("helper progress", 20, || p.jb.board.lock().unwrap().has(18)).await;
        p.ja.set_running(false);
        // Damage the helper's copy on disk after it was hashed.
        p.jb.file.write_at(&[0; 64], 18 * (1 << 20) + 500).unwrap();
        let t = tokio::spawn(call(p.b.clone(), p.jb.clone(), p.addr));
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(!p.ja.board.lock().unwrap().has(18));
        assert!(!t.is_finished(), "one bad piece should not end the connection");
        p.ja.set_running(true);
        until("the lead to fetch it itself", 30, || done(&p.ja)).await;
        assert!(content(&p.ja) == p.origin.data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn strangers_are_turned_away() {
        let p = pair(Origin { data: noise(5_000_000), ..Default::default() }).await;
        let mut s = dial(p.addr).await.unwrap();
        let i = ids(&p.jb);
        assert!(wire::call(&mut s, &[0; 32], i.crew, 1, Kind::Control, 0).await.is_err());
        assert!(p.ja.sessions.lock().unwrap().is_empty());
    }
}

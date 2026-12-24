//! One file being downloaded on this machine.

use crate::board::{Board, Hash, Span};
use crate::disk::{self, DiskFile};
use crate::engine::Engine;
use crate::http;
use crate::link::Session;
use crate::rate::Meter;
use crate::ticket::{crew_id, unhex};
use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use reqwest::{Client, StatusCode, header::RANGE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};

/// Bytes collected from a connection before they are written to disk.
const BUF: usize = 512 * 1024;
/// Refusals in a row, across all connections, before a link counts as dead.
const MAX_REFUSALS: u32 = 5;
/// A connection silent for this long may be replaced by another one.
const QUIET: Duration = Duration::from_secs(2);
/// It is dropped after this many times that.
const GIVE_UP: u32 = 5;

#[derive(Serialize, Deserialize, Clone)]
pub struct Meta {
    pub url: String,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub piece: u64,
    pub print: String,
    pub secret: String,
    pub slot: u8,
    pub crew: u8,
    pub want_full: bool,
    pub paused: bool,
    pub done: bool,
    /// The machine that wanted this file has all of it.
    #[serde(default)]
    pub delivered: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    meta: Meta,
    have: String,
    hashes: String,
    origins: String,
}

/// A connected machine, for display.
#[derive(Clone, Serialize)]
pub struct PeerInfo {
    pub name: String,
    pub addr: String,
    pub pieces: usize,
}

pub struct Job {
    pub id: String,
    pub meta: Mutex<Meta>,
    pub board: Mutex<Board>,
    /// Pieces in the order they completed, so links can send only what is new.
    pub log: Mutex<Vec<u32>>,
    pub file: DiskFile,
    /// Whether to run, plus a counter that restarts the workers when bumped.
    run: watch::Sender<(bool, u64)>,
    pub gone: AtomicBool,
    pub wake: Notify,
    pub net: Meter,
    pub lan_in: Meter,
    pub lan_out: Meter,
    pub error: Mutex<Option<String>>,
    pub peers: Mutex<BTreeMap<u8, PeerInfo>>,
    pub sessions: Mutex<Vec<Arc<Session>>>,
    /// Slots of machines we are trying to reach.
    pub calling: Mutex<HashSet<u8>>,
    pub streaming: AtomicUsize,
    /// Connections the server tolerates, learned from its refusals.
    cap: AtomicUsize,
    last_busy: Mutex<Instant>,
    refusals: AtomicU32,
    dirty: AtomicBool,
    saving: Mutex<()>,
    finishing: AtomicBool,
}

enum Fail {
    Stop,
    Busy,
    Refused(StatusCode),
    Net(anyhow::Error),
    Fatal(String),
}

impl Job {
    pub fn create(meta: Meta) -> Result<Arc<Self>> {
        let board = Board::new(meta.size, meta.piece, meta.slot, meta.crew, meta.want_full);
        let file = DiskFile::open(&meta.path, meta.size)
            .with_context(|| format!("could not create {}", meta.path.display()))?;
        Ok(Arc::new(Self::with(meta, board, file)))
    }

    fn with(meta: Meta, board: Board, file: DiskFile) -> Self {
        let log = (0..board.pieces()).filter(|&p| board.has(p)).map(|p| p as u32).collect();
        Job {
            id: crew_id(&unhex(&meta.secret).unwrap_or_default()),
            run: watch::channel((!meta.paused, 0)).0,
            meta: Mutex::new(meta),
            board: Mutex::new(board),
            log: Mutex::new(log),
            file,
            gone: false.into(),
            wake: Notify::new(),
            net: Meter::default(),
            lan_in: Meter::default(),
            lan_out: Meter::default(),
            error: Mutex::new(None),
            peers: Mutex::default(),
            sessions: Mutex::default(),
            calling: Mutex::default(),
            streaming: 0.into(),
            cap: usize::MAX.into(),
            last_busy: Mutex::new(Instant::now()),
            refusals: 0.into(),
            dirty: true.into(),
            saving: Mutex::new(()),
            finishing: false.into(),
        }
    }

    // ---- saving and loading ----------------------------------------------

    pub fn load(state: &Path) -> Result<Arc<Self>> {
        let s: Saved = serde_json::from_slice(&std::fs::read(state)?)?;
        let mut board = Board::new(s.meta.size, s.meta.piece, s.meta.slot, s.meta.crew, s.meta.want_full);
        let intact = std::fs::metadata(&s.meta.path).is_ok_and(|m| m.len() == s.meta.size);
        let mut meta = s.meta;
        if intact {
            let (have, hashes, origins) = (B64.decode(s.have)?, B64.decode(s.hashes)?, B64.decode(s.origins)?);
            let mut k = 0;
            for p in 0..board.pieces() {
                if have.get(p / 8).is_some_and(|b| b >> (p % 8) & 1 == 1) {
                    let h: Hash = hashes.get(k * 32..k * 32 + 32).context("saved progress is damaged")?.try_into()?;
                    board.complete_piece(p, h, *origins.get(k).context("saved progress is damaged")?);
                    k += 1;
                }
            }
        } else if meta.done {
            anyhow::bail!("{} was moved or deleted", meta.name);
        } else {
            meta.done = false;
        }
        let file = DiskFile::open(&meta.path, meta.size)?;
        Ok(Arc::new(Self::with(meta, board, file)))
    }

    /// Save progress if it changed. The data is flushed first, so saved
    /// progress never claims a piece that a crash could have lost.
    pub fn save(&self, state: &Path) -> Result<()> {
        // One at a time. A second caller waits, then saves only what is newer.
        let _turn = self.saving.lock().unwrap();
        if self.gone.load(SeqCst) || !self.dirty.swap(false, SeqCst) {
            return Ok(());
        }
        let r = self.save_now(state);
        if r.is_err() {
            self.dirty.store(true, SeqCst);
        }
        r
    }

    fn save_now(&self, state: &Path) -> Result<()> {
        let meta = self.meta.lock().unwrap().clone();
        let (mut have, mut hashes, mut origins) = (Vec::new(), Vec::new(), Vec::new());
        {
            let b = self.board.lock().unwrap();
            have.resize(b.pieces().div_ceil(8), 0u8);
            for p in 0..b.pieces() {
                if let Some(h) = b.hash_of(p) {
                    have[p / 8] |= 1 << (p % 8);
                    hashes.extend_from_slice(&h);
                    origins.push(b.origin_of(p));
                }
            }
        }
        self.file.sync()?;
        let s = Saved { meta, have: B64.encode(have), hashes: B64.encode(hashes), origins: B64.encode(origins) };
        Ok(disk::write_atomic(state, &serde_json::to_vec(&s)?)?)
    }

    pub fn touch(&self) {
        self.dirty.store(true, SeqCst);
    }

    // ---- control ---------------------------------------------------------

    pub fn set_running(&self, on: bool) {
        self.meta.lock().unwrap().paused = !on;
        if on {
            *self.error.lock().unwrap() = None;
            self.refusals.store(0, SeqCst);
        }
        self.touch();
        self.run.send_modify(|r| *r = (on, r.1 + 1));
        self.wake.notify_waiters();
    }

    /// Choose whether this machine ends up with the whole file.
    pub fn keep_full(&self, on: bool) {
        self.meta.lock().unwrap().want_full = on;
        self.board.lock().unwrap().set_want_full(on);
        self.touch();
        self.wake.notify_waiters();
    }

    /// Restart the connections, for example after a settings change.
    pub fn restart(&self) {
        self.run.send_modify(|r| r.1 += 1);
    }

    pub fn running(&self) -> bool {
        self.run.borrow().0
    }

    pub fn remove(&self) {
        self.gone.store(true, SeqCst);
        self.run.send_modify(|r| *r = (false, r.1 + 1));
        self.wake.notify_waiters();
    }

    fn fail(&self, why: String) {
        *self.error.lock().unwrap() = Some(why);
        self.run.send_modify(|r| *r = (false, r.1 + 1));
    }

    /// Stop because machines hold different data for the same piece.
    pub fn conflict(&self, p: usize) {
        self.fail(format!(
            "The machines downloaded different data for piece {p}, so their links do not point to the same file."
        ));
    }

    // ---- pieces ----------------------------------------------------------

    /// Write bytes from the internet and complete any piece they finish.
    fn store(&self, at: u64, data: &[u8]) -> std::io::Result<()> {
        self.file.write_at(data, at)?;
        let (ready, slot) = {
            let ready = self.board.lock().unwrap().wrote(at, data.len() as u64);
            (ready, self.meta.lock().unwrap().slot)
        };
        for p in ready {
            let (s, e) = self.board.lock().unwrap().piece_range(p);
            let h = self.file.hash(s, e)?;
            self.piece_done(p, h, slot);
        }
        Ok(())
    }

    pub fn piece_done(&self, p: usize, hash: Hash, origin: u8) {
        let complete = {
            let mut b = self.board.lock().unwrap();
            if b.has(p) {
                return;
            }
            b.complete_piece(p, hash, origin);
            self.log.lock().unwrap().push(p as u32);
            b.complete()
        };
        self.touch();
        self.wake.notify_waiters();
        if complete && !self.finishing.swap(true, SeqCst) {
            if let Err(e) = self.finish() {
                self.finishing.store(false, SeqCst);
                self.fail(format!("Could not finish the file: {e}"));
            }
        }
    }

    fn finish(&self) -> Result<()> {
        self.file.sync()?;
        let mut m = self.meta.lock().unwrap();
        let done = disk::unused(&m.path.with_file_name(&m.name));
        std::fs::rename(&m.path, &done)?;
        m.path = done;
        m.done = true;
        drop(m);
        self.touch();
        self.wake.notify_waiters();
        Ok(())
    }

    // ---- downloading -----------------------------------------------------

    /// Keep the right number of connections running until the job is removed.
    pub async fn supervise(self: Arc<Self>, eng: Arc<Engine>) {
        let mut run = self.run.subscribe();
        loop {
            if self.gone.load(SeqCst) {
                return;
            }
            let now = *run.borrow_and_update();
            if now.0 && !self.board.lock().unwrap().complete() {
                let clients = eng.clients();
                if clients.is_empty() {
                    *self.error.lock().unwrap() =
                        Some("Waiting: none of the connections chosen in Settings is available.".into());
                    let _ = run.changed().await;
                    continue;
                }
                let n = eng.settings().connections as usize * clients.len();
                self.cap.store(n, SeqCst);
                let mut set = JoinSet::new();
                for i in 0..n {
                    set.spawn(self.clone().worker(eng.clone(), clients[i % clients.len()].clone(), i, n, now));
                }
                while set.join_next().await.is_some() {}
                if *run.borrow() != now {
                    continue;
                }
            }
            let _ = run.changed().await;
        }
    }

    async fn worker(self: Arc<Self>, eng: Arc<Engine>, client: Client, i: usize, n: usize, now: (bool, u64)) {
        let mut run = self.run.subscribe();
        let mut backoff = Duration::from_millis(500);
        loop {
            if *run.borrow_and_update() != now || self.board.lock().unwrap().complete() {
                return;
            }
            let cap = self.cap.load(SeqCst);
            let span = if i < cap {
                let per = self.net.speed() / self.streaming.load(SeqCst).max(1) as u64;
                let mut b = self.board.lock().unwrap();
                b.set_pace(per);
                b.pick(cap.min(n))
            } else {
                // Occasionally check whether the server has become more generous.
                let quiet = self.last_busy.lock().unwrap().elapsed() > Duration::from_secs(30);
                if i == cap && quiet {
                    *self.last_busy.lock().unwrap() = Instant::now();
                    self.cap.fetch_add(1, SeqCst);
                    continue;
                }
                None
            };
            let Some(span) = span else {
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = run.changed() => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                continue;
            };
            let r = self.fetch(&eng, &client, span, &mut run).await;
            self.board.lock().unwrap().close(span.id);
            let pause = match r {
                Ok(()) => {
                    backoff = Duration::from_millis(500);
                    continue;
                }
                Err(Fail::Stop) => continue,
                Err(Fail::Fatal(why)) => return self.fail(why),
                Err(Fail::Busy) => {
                    self.calm_down();
                    Duration::from_secs(2)
                }
                Err(Fail::Refused(code)) => {
                    if self.streaming.load(SeqCst) > 0 {
                        // Others are fine, so this is a connection limit.
                        self.calm_down();
                    } else if self.refusals.fetch_add(1, SeqCst) + 1 >= MAX_REFUSALS {
                        return self.fail(format!(
                            "The link stopped working ({code}). Add a fresh link to the same file to continue."
                        ));
                    }
                    Duration::from_secs(1)
                }
                Err(Fail::Net(e)) => {
                    if self.streaming.load(SeqCst) == 0 {
                        *self.error.lock().unwrap() = Some(format!("Retrying: {e}"));
                    }
                    let d = backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(10));
                    d
                }
            };
            tokio::select! {
                _ = run.changed() => {}
                _ = tokio::time::sleep(pause) => {}
            }
        }
    }

    fn calm_down(&self) {
        *self.last_busy.lock().unwrap() = Instant::now();
        self.cap.fetch_min(self.streaming.load(SeqCst).max(1), SeqCst);
    }

    /// Called each time a connection has been silent for another `QUIET`.
    fn gone_quiet(&self, span: u64, times: &mut u32) -> Result<(), Fail> {
        *times += 1;
        if *times >= GIVE_UP {
            return Err(Fail::Net(anyhow::anyhow!("the connection went silent")));
        }
        self.board.lock().unwrap().set_stalled(span, true);
        self.wake.notify_waiters();
        Ok(())
    }

    async fn fetch(
        self: &Arc<Self>,
        eng: &Engine,
        client: &Client,
        span: Span,
        run: &mut watch::Receiver<(bool, u64)>,
    ) -> Result<(), Fail> {
        let (url, size) = {
            let m = self.meta.lock().unwrap();
            (m.url.clone(), m.size)
        };
        let req = client.get(url).header(RANGE, format!("bytes={}-{}", span.pos, span.end - 1)).send();
        tokio::pin!(req);
        let mut quiet = 0;
        let mut resp = loop {
            tokio::select! {
                r = &mut req => break r.map_err(|e| Fail::Net(http::plain(e)))?,
                _ = run.changed() => return Err(Fail::Stop),
                _ = tokio::time::sleep(QUIET) => self.gone_quiet(span.id, &mut quiet)?,
            }
        };
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => return Err(Fail::Busy),
            s if s.is_server_error() => return Err(Fail::Net(anyhow::anyhow!("the server answered {s}"))),
            s => return Err(Fail::Refused(s)),
        }
        match http::content_range(resp.headers()) {
            Some((at, total)) if at == span.pos && total == size => {}
            Some((_, total)) if total != size => {
                return Err(Fail::Fatal("The file on the server has changed since this download started.".into()));
            }
            _ => return Err(Fail::Net(anyhow::anyhow!("the server sent the wrong part of the file"))),
        }

        let _guard = Streaming::new(&self.streaming);
        let mut out = Writer { job: self, id: span.id, buf: Vec::with_capacity(BUF), busy: None };
        let end = loop {
            let c = tokio::select! {
                c = resp.chunk() => c,
                _ = run.changed() => break Err(Fail::Stop),
                _ = tokio::time::sleep(QUIET) => {
                    // Save what we have before someone takes over the rest.
                    out.flush().await?;
                    if let Err(e) = self.gone_quiet(span.id, &mut quiet) {
                        break Err(e);
                    }
                    continue;
                }
            };
            if quiet > 0 {
                quiet = 0;
                self.board.lock().unwrap().set_stalled(span.id, false);
            }
            match c {
                Ok(Some(c)) => {
                    self.net.add(c.len() as u64);
                    self.refusals.store(0, SeqCst);
                    if self.error.lock().unwrap().is_some() {
                        *self.error.lock().unwrap() = None;
                    }
                    eng.limit.take(c.len()).await;
                    out.buf.extend_from_slice(&c);
                    if out.buf.len() >= BUF && !out.flush().await? {
                        break Ok(());
                    }
                }
                Ok(None) => break Ok(()),
                Err(e) => break Err(Fail::Net(http::plain(e))),
            }
        };
        // Keep what arrived, whatever the reason for stopping.
        out.flush().await?;
        out.settle().await?;
        if end.is_ok() && self.board.lock().unwrap().span_open(span.id) {
            return Err(Fail::Net(anyhow::anyhow!("the server closed the connection early")));
        }
        end
    }
}

struct Streaming<'a>(&'a AtomicUsize);
impl<'a> Streaming<'a> {
    fn new(n: &'a AtomicUsize) -> Self {
        n.fetch_add(1, SeqCst);
        Streaming(n)
    }
}
impl Drop for Streaming<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

/// Writes in the background, so the connection keeps being read meanwhile.
struct Writer<'a> {
    job: &'a Arc<Job>,
    id: u64,
    buf: Vec<u8>,
    busy: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
}

impl Writer<'_> {
    /// Hand the buffer to the disk. Returns whether the span wants more.
    async fn flush(&mut self) -> Result<bool, Fail> {
        let spare = self.settle().await?;
        let mut data = std::mem::replace(&mut self.buf, spare);
        let (at, n) = self.job.board.lock().unwrap().reserve(self.id, data.len() as u64);
        if n > 0 {
            data.truncate(n as usize);
            let job = self.job.clone();
            self.busy = Some(tokio::task::spawn_blocking(move || {
                job.store(at, &data)?;
                data.clear();
                Ok(data)
            }));
        }
        Ok(self.job.board.lock().unwrap().span_open(self.id))
    }

    async fn settle(&mut self) -> Result<Vec<u8>, Fail> {
        match self.busy.take() {
            None => Ok(Vec::with_capacity(BUF)),
            Some(h) => match h.await {
                Ok(Ok(buf)) => Ok(buf),
                Ok(Err(e)) => Err(Fail::Fatal(format!("Could not write to disk: {e}"))),
                Err(_) => Err(Fail::Fatal("Writing to disk failed unexpectedly.".into())),
            },
        }
    }
}

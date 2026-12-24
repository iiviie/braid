//! All downloads on this machine, plus settings.

use crate::board::piece_size;
use crate::disk;
use crate::http;
use crate::job::{Job, Meta};
use crate::rate::Limiter;
use crate::ticket::{Ticket, hex, unhex};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    pub dir: PathBuf,
    pub connections: u16,
    /// Bytes per second. 0 means no limit.
    pub limit: u64,
    /// Names of the network connections to download through. Empty means the
    /// system default. With several, all of them are used at once.
    pub via: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { name: "this machine".into(), dir: ".".into(), connections: 8, limit: 0, via: vec![] }
    }
}

pub struct Engine {
    data: PathBuf,
    settings: Mutex<Settings>,
    clients: Mutex<Vec<Client>>,
    pub limit: Limiter,
    jobs: Mutex<Vec<Arc<Job>>>,
}

impl Engine {
    /// Open the data folder and resume saved downloads.
    pub fn open(data: PathBuf, defaults: Settings) -> Result<Arc<Self>> {
        std::fs::create_dir_all(data.join("jobs"))?;
        let settings = match std::fs::read(data.join("settings.json")) {
            Ok(b) => serde_json::from_slice(&b).context("settings.json is damaged")?,
            Err(_) => defaults,
        };
        std::fs::create_dir_all(&settings.dir)
            .with_context(|| format!("could not open the download folder {}", settings.dir.display()))?;
        let eng = Arc::new(Engine {
            clients: Mutex::new(make_clients(&settings.via)?),
            limit: Limiter::new(settings.limit),
            settings: Mutex::new(settings),
            data,
            jobs: Mutex::default(),
        });
        let mut files: Vec<_> = std::fs::read_dir(eng.data.join("jobs"))?.flatten().map(|e| e.path()).collect();
        files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.created()).ok());
        for f in files.iter().filter(|f| f.extension().is_some_and(|e| e == "json")) {
            match Job::load(f) {
                Ok(j) => eng.launch(j),
                Err(e) => eprintln!("skipped a saved download: {e}"),
            }
        }
        tokio::spawn(housekeeping(eng.clone()));
        Ok(eng)
    }

    fn launch(self: &Arc<Self>, job: Arc<Job>) {
        self.jobs.lock().unwrap().push(job.clone());
        tokio::spawn(job.supervise(self.clone()));
    }

    fn state_path(&self, id: &str) -> PathBuf {
        self.data.join("jobs").join(format!("{id}.json"))
    }
    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }
    pub fn clients(&self) -> Vec<Client> {
        self.clients.lock().unwrap().clone()
    }
    pub fn jobs(&self) -> Vec<Arc<Job>> {
        self.jobs.lock().unwrap().clone()
    }
    pub fn job(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs().into_iter().find(|j| j.id == id)
    }

    pub fn configure(&self, s: Settings) -> Result<()> {
        if !(1..=32).contains(&s.connections) {
            bail!("connections must be between 1 and 32");
        }
        std::fs::create_dir_all(&s.dir).with_context(|| format!("could not use the folder {}", s.dir.display()))?;
        let old = self.settings();
        if s.via != old.via {
            *self.clients.lock().unwrap() = make_clients(&s.via)?;
        }
        disk::write_atomic(&self.data.join("settings.json"), &serde_json::to_vec_pretty(&s)?)?;
        self.limit.set(s.limit);
        let restart = s.via != old.via || s.connections != old.connections;
        *self.settings.lock().unwrap() = s;
        if restart {
            self.jobs().iter().for_each(|j| j.restart());
        }
        Ok(())
    }

    /// Start over with fresh connections if the old ones cannot work anymore.
    /// They do not always fail by themselves when a network disappears.
    fn network_changed(&self, old: &[(String, IpAddr)], new: &[(String, IpAddr)]) {
        let lost = old.iter().any(|n| !new.contains(n));
        let via = self.settings().via;
        if !lost && via.is_empty() {
            return;
        }
        if let Ok(c) = make_clients(&via) {
            *self.clients.lock().unwrap() = c;
            self.jobs().iter().for_each(|j| j.restart());
        }
    }

    fn client(&self) -> Result<Client> {
        self.clients().into_iter().next().context("none of the connections chosen in Settings is available")
    }

    /// Add a link. If the same file is already in the list, the link replaces
    /// the old one and the download carries on.
    pub async fn add(self: &Arc<Self>, url: &str) -> Result<Arc<Job>> {
        let url = url.trim();
        let p = http::probe(&self.client()?, url).await?;
        let print = hex(&p.print);
        if let Some(j) = self.jobs().into_iter().find(|j| j.meta.lock().unwrap().print == print) {
            self.relink(&j, url);
            return Ok(j);
        }
        let dir = self.settings().dir;
        let room = fs4::available_space(&dir)?;
        if room < p.size {
            let gb = |b: u64| b as f64 / 1e9;
            bail!("not enough disk space: the file is {:.1} GB and {:.1} GB is free", gb(p.size), gb(room));
        }
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).ok().context("no source of randomness")?;
        self.start(Meta {
            url: url.into(),
            path: part_path(&dir, &p.name),
            name: p.name,
            size: p.size,
            piece: piece_size(p.size),
            print,
            secret: hex(&secret),
            slot: 0,
            crew: 1,
            want_full: true,
            paused: false,
            done: false,
            delivered: false,
        })
    }

    fn relink(&self, j: &Job, url: &str) {
        j.meta.lock().unwrap().url = url.into();
        j.set_running(true);
    }

    /// Help another machine with its download. `link` replaces the link in the
    /// ticket, for sites that tie each link to one visitor.
    pub async fn join(self: &Arc<Self>, ticket: &str, link: Option<&str>) -> Result<Arc<Job>> {
        let t = Ticket::decode(ticket)?;
        let url = link.map(str::trim).filter(|l| !l.is_empty()).unwrap_or(&t.url).to_string();
        let p = http::probe(&self.client()?, &url).await?;
        if hex(&p.print) != t.print || p.size != t.size {
            bail!("this link points to a different file than the one in the ticket");
        }
        let id = crate::ticket::crew_id(&unhex(&t.secret).unwrap_or_default());
        if let Some(j) = self.job(&id) {
            if j.meta.lock().unwrap().slot == 0 {
                bail!("this ticket was made on this machine. Paste it into braid on the other one");
            }
            self.relink(&j, &url);
            return Ok(j);
        }
        let name = disk::safe_name(&t.name);
        self.start(Meta {
            url,
            path: part_path(&self.settings().dir, &name),
            name,
            size: t.size,
            piece: t.piece,
            print: t.print,
            secret: t.secret,
            slot: t.slot,
            crew: t.crew,
            want_full: false,
            paused: false,
            done: false,
            delivered: false,
        })
    }

    fn start(self: &Arc<Self>, meta: Meta) -> Result<Arc<Job>> {
        let job = Job::create(meta)?;
        job.save(&self.state_path(&job.id))?;
        self.launch(job.clone());
        Ok(job)
    }

    /// Tickets for `helpers` other machines.
    pub fn tickets(&self, j: &Job, helpers: u8) -> Result<Vec<String>> {
        if !(1..=15).contains(&helpers) {
            bail!("choose between 1 and 15 helpers");
        }
        let mut m = j.meta.lock().unwrap();
        if m.slot != 0 {
            bail!("only the machine that started the download can add helpers");
        }
        m.crew = helpers + 1;
        let m = m.clone();
        j.board.lock().unwrap().set_crew(m.crew);
        j.touch();
        Ok((1..=helpers)
            .map(|slot| {
                Ticket {
                    url: m.url.clone(),
                    name: m.name.clone(),
                    size: m.size,
                    piece: m.piece,
                    print: m.print.clone(),
                    secret: m.secret.clone(),
                    slot,
                    crew: m.crew,
                }
                .encode()
            })
            .collect())
    }

    /// Take a download off the list. Finished files are never deleted.
    pub fn remove(&self, id: &str, delete_partial: bool) -> Result<()> {
        let j = self.job(id).context("no such download")?;
        j.remove();
        self.jobs.lock().unwrap().retain(|x| x.id != id);
        let _ = std::fs::remove_file(self.state_path(id));
        let m = j.meta.lock().unwrap();
        if delete_partial && !m.done {
            std::fs::remove_file(&m.path)?;
        }
        Ok(())
    }

    pub fn save_all(&self) {
        for j in self.jobs() {
            if let Err(e) = j.save(&self.state_path(&j.id)) {
                eprintln!("could not save progress: {e}");
            }
        }
    }
}

fn part_path(dir: &Path, name: &str) -> PathBuf {
    disk::unused(&dir.join(format!("{name}.part")))
}

/// One client per chosen connection that is available right now.
fn make_clients(via: &[String]) -> Result<Vec<Client>> {
    if via.is_empty() {
        return Ok(vec![http::client(None)?]);
    }
    http::networks().iter().filter(|(name, _)| via.contains(name)).map(|n| http::client(Some(n))).collect()
}

async fn housekeeping(eng: Arc<Engine>) {
    let dt = Duration::from_millis(500);
    let mut tick = tokio::time::interval(dt);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut saving: Option<tokio::task::JoinHandle<()>> = None;
    let mut nets = http::networks();
    for n in 0u64.. {
        tick.tick().await;
        for j in eng.jobs() {
            for m in [&j.net, &j.lan_in, &j.lan_out] {
                m.sample(dt);
            }
        }
        if n % 2 == 0 {
            let now = http::networks();
            if now != nets {
                eng.network_changed(&nets, &now);
                nets = now;
            }
        }
        if n % 6 == 0 && saving.as_ref().is_none_or(|h| h.is_finished()) {
            let e = eng.clone();
            saving = Some(tokio::task::spawn_blocking(move || e.save_all()));
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::{Router, body::Body, extract::State, http::HeaderMap, response::Response, routing::get};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
    use std::time::Instant;

    /// A web server that misbehaves on request.
    #[derive(Default)]
    pub struct Origin {
        pub data: Vec<u8>,
        pub drop_every: usize,
        pub max_conns: usize,
        pub expired: AtomicBool,
        pub requests: AtomicUsize,
        pub open: Arc<AtomicUsize>,
        pub sent: Arc<AtomicU64>,
        pub delay_ms: u64,
    }

    struct Open(Arc<AtomicUsize>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, SeqCst);
        }
    }

    async fn serve(State(o): State<Arc<Origin>>, h: HeaderMap) -> Response {
        let n = o.requests.fetch_add(1, SeqCst);
        let status = |c: u16| Response::builder().status(c).body(Body::empty()).unwrap();
        if o.expired.load(SeqCst) {
            return status(403);
        }
        let open = Open(o.open.clone());
        if o.open.fetch_add(1, SeqCst) >= o.max_conns && o.max_conns > 0 {
            return status(429);
        }
        let r = h["range"].to_str().unwrap().strip_prefix("bytes=").unwrap();
        let (a, b) = r.split_once('-').unwrap();
        let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse::<usize>().unwrap().min(o.data.len() - 1));
        let cut = if o.drop_every > 0 && n % o.drop_every == 2 { a + (b - a) / 2 } else { b + 1 };
        let (o2, delay) = (o.clone(), o.delay_ms);
        let stream = futures_util::stream::unfold((a, open), move |(at, open)| {
            let o = o2.clone();
            async move {
                if at > b {
                    return None;
                }
                if at >= cut {
                    return Some((Err(std::io::Error::other("dropped")), (b + 1, open)));
                }
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let to = (at + 65536).min(cut);
                o.sent.fetch_add((to - at) as u64, SeqCst);
                Some((Ok(bytes::Bytes::copy_from_slice(&o.data[at..to])), (to, open)))
            }
        });
        Response::builder()
            .status(206)
            .header("content-range", format!("bytes {a}-{b}/{}", o.data.len()))
            .header("content-length", b + 1 - a)
            .body(Body::from_stream(stream))
            .unwrap()
    }

    pub fn noise(n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        blake3::Hasher::new().update(b"noise").finalize_xof().fill(&mut v);
        v
    }

    pub async fn origin(o: Origin) -> (Arc<Origin>, String) {
        crate::use_ring();
        let o = Arc::new(o);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.bin", l.local_addr().unwrap());
        let app = Router::new().route("/{*x}", get(serve)).with_state(o.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        (o, url)
    }

    pub fn engine(dir: &Path, name: &str) -> Arc<Engine> {
        let s = Settings { name: name.into(), dir: dir.join(name).join("files"), ..Default::default() };
        Engine::open(dir.join(name).join("data"), s).unwrap()
    }

    pub async fn until(what: &str, secs: u64, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed().as_secs() < secs, "timed out waiting for: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn done(j: &Job) -> bool {
        j.meta.lock().unwrap().done
    }
    pub fn content(j: &Job) -> Vec<u8> {
        std::fs::read(&j.meta.lock().unwrap().path).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_a_file_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let (o, url) = origin(Origin { data: noise(40_000_123), ..Default::default() }).await;
        let e = engine(dir.path(), "a");
        let j = e.add(&url).await.unwrap();
        until("download", 30, || done(&j)).await;
        assert!(content(&j) == o.data);
        assert!(j.meta.lock().unwrap().path.ends_with("file.bin"));
        let extra = o.sent.load(SeqCst) as f64 / o.data.len() as f64;
        assert!(extra < 1.25, "sent {extra:.2} times the file size");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn survives_dropped_connections() {
        let dir = tempfile::tempdir().unwrap();
        let (o, url) = origin(Origin { data: noise(20_000_000), drop_every: 3, ..Default::default() }).await;
        let e = engine(dir.path(), "a");
        // The first two requests inspect the link; later ones are dropped.
        let j = e.add(&url).await.unwrap();
        until("download", 60, || done(&j)).await;
        assert!(content(&j) == o.data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adapts_to_a_connection_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (o, url) = origin(Origin { data: noise(20_000_000), max_conns: 2, delay_ms: 5, ..Default::default() }).await;
        let e = engine(dir.path(), "a");
        let j = e.add(&url).await.unwrap();
        until("download", 60, || done(&j)).await;
        assert!(content(&j) == o.data);
        assert!(o.requests.load(SeqCst) < 200, "kept hammering a busy server");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_link_revives_an_expired_download() {
        let dir = tempfile::tempdir().unwrap();
        let (o, url) = origin(Origin { data: noise(30_000_000), delay_ms: 10, ..Default::default() }).await;
        let e = engine(dir.path(), "a");
        let j = e.add(&url).await.unwrap();
        until("some progress", 20, || j.board.lock().unwrap().have_count() > 3).await;
        o.expired.store(true, SeqCst);
        e.jobs()[0].restart();
        until("the link to fail", 20, || !j.running()).await;
        assert!(j.error.lock().unwrap().as_ref().unwrap().contains("fresh link"));
        let kept = j.board.lock().unwrap().have_count();
        o.expired.store(false, SeqCst);
        let again = e.add(&format!("{url}?token=2")).await.unwrap();
        assert!(Arc::ptr_eq(&again, &j));
        assert!(j.board.lock().unwrap().have_count() >= kept);
        until("download", 30, || done(&j)).await;
        assert!(content(&j) == o.data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resumes_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (o, url) = origin(Origin { data: noise(30_000_000), delay_ms: 10, ..Default::default() }).await;
        let e = engine(dir.path(), "a");
        let j = e.add(&url).await.unwrap();
        until("some progress", 20, || j.board.lock().unwrap().have_count() > 5).await;
        let kept = j.board.lock().unwrap().have_count();
        e.save_all();
        j.remove(); // stop without deleting anything, like a crash
        drop(e);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = o.sent.load(SeqCst);
        let e = engine(dir.path(), "a");
        let j = e.jobs()[0].clone();
        assert!(j.board.lock().unwrap().have_count() >= kept);
        until("download", 30, || done(&j)).await;
        assert!(content(&j) == o.data);
        let refetched = o.sent.load(SeqCst) - before;
        assert!(refetched < 30_000_000 - (kept as u64 - 1) * 1_000_000 + 6_000_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_ticket_must_match_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_a, url) = origin(Origin { data: noise(3_000_000), ..Default::default() }).await;
        let (_b, other) = origin(Origin { data: vec![1; 3_000_000], ..Default::default() }).await;
        let (e, f) = (engine(dir.path(), "a"), engine(dir.path(), "b"));
        let j = e.add(&url).await.unwrap();
        let t = e.tickets(&j, 1).unwrap().remove(0);
        assert!(e.join(&t, None).await.is_err(), "joined its own crew");
        assert!(f.join(&t, Some(&other)).await.is_err(), "accepted a different file");
        assert!(f.join(&t, None).await.is_ok());
    }
}

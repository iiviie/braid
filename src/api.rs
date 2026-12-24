//! The local web interface.

use crate::engine::{Engine, Settings};
use crate::job::Job;
use crate::link;
use crate::ticket::Ticket;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

type Eng = State<Arc<Engine>>;

struct Error(StatusCode, String);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}
type Reply = Result<Json<Value>, Error>;

pub fn router(eng: Arc<Engine>) -> Router {
    Router::new()
        .route("/", get(async || Html(include_str!("ui.html"))))
        .route("/api/state", get(state))
        .route("/api/networks", get(networks))
        .route("/api/add", post(add))
        .route("/api/settings", post(settings))
        .route("/api/jobs/{id}/{action}", post(act))
        .layer(middleware::from_fn(guard))
        .with_state(eng)
}

/// Only accept requests made by our own page.
///
/// Other websites can send requests to a local port too. They cannot add a
/// custom header without permission, and a site that points its own name at
/// this machine shows up in the `Host` header.
async fn guard(req: Request, next: Next) -> Response {
    let ours = |h: &HeaderMap| {
        let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let name = host.parse::<SocketAddr>().map(|a| a.ip().to_string()).unwrap_or_else(|_| {
            host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(host, |x| x.0).to_string()
        });
        name == "localhost" || name.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
    };
    if !ours(req.headers()) || (req.method() != "GET" && !req.headers().contains_key("x-braid")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    r
}

fn describe(j: &Job) -> Value {
    let m = j.meta.lock().unwrap().clone();
    let (have, written, shares, map, waiting) = {
        let b = j.board.lock().unwrap();
        (b.have_bytes(), b.written_bytes(), b.shares(), b.map(400), !m.want_full && b.crew_complete())
    };
    let peers: Vec<Value> = j
        .peers
        .lock()
        .unwrap()
        .iter()
        .map(|(slot, p)| {
            json!({ "slot": slot, "name": p.name, "addr": p.addr, "have": (p.pieces as u64 * m.piece).min(m.size) })
        })
        .collect();
    let host = reqwest::Url::parse(&m.url).ok().and_then(|u| u.host_str().map(String::from));
    json!({
        "id": j.id, "name": m.name, "size": m.size, "piece": m.piece, "host": host,
        "path": m.path, "slot": m.slot, "crew": m.crew, "wantFull": m.want_full,
        "running": j.running(), "paused": m.paused, "done": m.done, "delivered": m.delivered, "waiting": waiting,
        "error": *j.error.lock().unwrap(),
        "have": have, "written": written, "shares": shares, "map": map,
        "connections": j.streaming.load(std::sync::atomic::Ordering::Relaxed),
        "net": j.net.speed(), "lanIn": j.lan_in.speed(), "lanOut": j.lan_out.speed(),
        "netTotal": j.net.total(), "lanInTotal": j.lan_in.total(), "lanOutTotal": j.lan_out.total(),
        "peers": peers,
    })
}

async fn state(State(e): Eng) -> Json<Value> {
    let jobs: Vec<Value> = e.jobs().iter().map(|j| describe(j)).collect();
    Json(json!({ "version": env!("CARGO_PKG_VERSION"), "settings": e.settings(), "jobs": jobs }))
}

async fn networks() -> Reply {
    let all = if_addrs::get_if_addrs().map_err(anyhow::Error::from)?;
    let list: Vec<Value> = all
        .iter()
        .filter(|i| i.ip().is_ipv4() && !i.is_loopback() && !i.is_link_local())
        .map(|i| json!({ "name": i.name, "ip": i.ip() }))
        .collect();
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct Add {
    text: String,
    /// Replaces the link inside a ticket.
    link: Option<String>,
}

/// Add every link in the text, or a ticket.
async fn add(State(e): Eng, Json(a): Json<Add>) -> Reply {
    if Ticket::is_ticket(&a.text) {
        let j = e.join(&a.text, a.link.as_deref()).await?;
        return Ok(Json(json!({ "added": [j.id], "failed": [] })));
    }
    let (mut added, mut failed) = (vec![], vec![]);
    for l in a.text.split_whitespace() {
        match e.add(l).await {
            Ok(j) => added.push(j.id.clone()),
            Err(x) => failed.push(json!({ "link": l, "error": format!("{x:#}") })),
        }
    }
    if added.is_empty() && failed.is_empty() {
        return Err(anyhow::anyhow!("paste a link or a ticket first").into());
    }
    Ok(Json(json!({ "added": added, "failed": failed })))
}

async fn settings(State(e): Eng, Json(s): Json<Settings>) -> Reply {
    tokio::task::spawn_blocking(move || e.configure(s)).await.map_err(anyhow::Error::from)??;
    Ok(Json(json!({})))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Args {
    delete: bool,
    helpers: u8,
    addr: String,
    on: bool,
}

async fn act(State(e): Eng, Path((id, action)): Path<(String, String)>, Json(a): Json<Args>) -> Reply {
    let j = e.job(&id).ok_or(Error(StatusCode::NOT_FOUND, "that download is no longer in the list".into()))?;
    match action.as_str() {
        "pause" => j.set_running(false),
        "resume" => j.set_running(true),
        "remove" => e.remove(&id, a.delete)?,
        "tickets" => return Ok(Json(json!({ "tickets": e.tickets(&j, a.helpers)? }))),
        "keep" => j.keep_full(a.on),
        "connect" => {
            let addr = link::parse_addr(&a.addr)?;
            link::connect(e, j, addr).await?;
        }
        "show" => show(&j.meta.lock().unwrap().path.clone()),
        _ => return Err(Error(StatusCode::NOT_FOUND, "unknown action".into())),
    }
    Ok(Json(json!({})))
}

/// Show a file in the system's file manager.
fn show(path: &std::path::Path) {
    use std::process::Command;
    let _ = if cfg!(windows) {
        Command::new("explorer").arg("/select,").arg(path).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg("-R").arg(path).spawn()
    } else {
        Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, noise, origin};

    #[tokio::test(flavor = "multi_thread")]
    async fn other_websites_cannot_control_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_o, link) = origin(crate::engine::tests::Origin { data: noise(100_000), ..Default::default() }).await;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let app = router(engine(dir.path(), "a"));
        tokio::spawn(async move { axum::serve(l, app).await });
        let c = reqwest::Client::new();
        let body = json!({ "text": link }).to_string();
        let post = || c.post(format!("{base}/api/add")).header("content-type", "application/json").body(body.clone());
        assert_eq!(post().send().await.unwrap().status(), 403);
        assert_eq!(post().header("x-braid", "1").header("host", "evil.example").send().await.unwrap().status(), 403);
        assert_eq!(c.get(format!("{base}/api/state")).header("host", "evil.example:80").send().await.unwrap().status(), 403);
        assert_eq!(post().header("x-braid", "1").send().await.unwrap().status(), 200);
        let s = c.get(format!("{base}/api/state")).header("host", "localhost:7717").send().await.unwrap();
        assert!(s.text().await.unwrap().contains("file.bin"));
    }
}

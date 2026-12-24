//! Speed measurements with no network in the way, so that braid itself is the
//! limit. Run with: cargo test --release -- --ignored --nocapture

use crate::engine::tests::*;
use crate::link;
use std::time::Instant;

const SIZE: usize = 1_000_000_000;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn top_speeds() {
    let dir = tempfile::tempdir().unwrap();
    let (o, url) = origin(Origin { data: noise(SIZE), ..Default::default() }).await;
    let (a, b) = (engine(dir.path(), "a"), engine(dir.path(), "b"));

    // The helper downloads the whole file.
    let ja = a.add(&url).await.unwrap();
    ja.set_running(false);
    let jb = b.join(&a.tickets(&ja, 1).unwrap()[0], None).await.unwrap();
    let t = Instant::now();
    until("download", 60, || done(&jb)).await;
    let secs = t.elapsed().as_secs_f64();
    println!("download from a local web server: {:.0} MB/s", SIZE as f64 / 1e6 / secs);

    // Then the lead copies all of it.
    let had = ja.board.lock().unwrap().have_bytes() as f64;
    let port = link::start(a.clone(), 0, false).await.unwrap();
    let t = Instant::now();
    tokio::spawn(link::call(b.clone(), jb.clone(), ([127, 0, 0, 1], port).into()));
    until("copy", 60, || done(&ja)).await;
    let secs = t.elapsed().as_secs_f64();
    println!("copy between machines: {:.0} MB/s", (SIZE as f64 - had) / 1e6 / secs);
    assert!(content(&ja) == o.data);
}

#![allow(dead_code)]
mod board;
mod disk;
mod engine;
mod http;
mod job;
mod link;
mod rate;
mod ticket;
mod wire;

/// Select the TLS library. `ring` builds everywhere without extra tools; it is
/// marked deprecated only because it lacks post-quantum key exchange.
#[allow(deprecated)]
fn use_ring() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn main() {}

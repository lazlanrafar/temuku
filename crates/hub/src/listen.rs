//! The listener of the hub. `axum::serve` waits for ever for the first line of a request and takes any number of
//! connections. A proxy in front does better, but the hub must also stand without one.
use crate::{api, Shared};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    Router,
};
use hyper::{
    body::Incoming,
    server::conn::http1,
    service::{service_fn, Service},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    io::ErrorKind,
    net::SocketAddr,
    pin::pin,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{watch, Semaphore},
    time::sleep,
};

/// Below the 1024 files that systemd gives a service. More wait until one ends. A WebSocket gives its place back: only
/// a token opens one, and each server has one per program.
// shortcut: strangers can take every place while nothing stands in front, share them by address when such hubs are meant for the internet.
pub const CONNECTIONS: usize = 768;
/// For the first whole request of a connection.
pub const FIRST: Duration = Duration::from_secs(30);
/// For each later one, from the end of the one before. Longer than proxies keep idle connections (Traefik 90 s, Caddy
/// 120 s), so that the hub never closes one that a proxy is about to use.
const NEXT: Duration = Duration::from_secs(150);
/// What a client can make the hub keep of one request before a handler sees it. The default of hyper is 400 KB.
const BUFFER: usize = 64 * 1024;

/// Returns once the hub stops and every request is answered.
pub async fn serve(listener: TcpListener, app: Shared, most: usize, first: Duration) {
    let places = Arc::new(Semaphore::new(most));
    let router = TowerToHyperService::new(api::router(app.clone()));
    let mut stopping = app.stopping.subscribe();
    loop {
        let next = async {
            let place = places.clone().acquire_owned().await.expect("never closed");
            (place, accept(&listener).await)
        };
        let (place, (stream, peer)) = tokio::select! {
            next = next => next,
            _ = stopping.wait_for(|s| *s) => break,
        };
        let (router, stopping) = (router.clone(), app.stopping.subscribe());
        tokio::spawn(async move {
            connection(stream, peer, router, stopping, first).await;
            drop(place);
        });
    }
    drop(listener);
    let _ = places.acquire_many(most as u32).await;
}

async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(next) => return next,
            // Of that one connection.
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset) => {}
            // Most likely too many open files: some close in a moment.
            Err(e) => {
                eprintln!("accept a connection: {e}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn connection(stream: TcpStream, peer: SocketAddr, router: TowerToHyperService<Router>, mut stopping: watch::Receiver<bool>, first: Duration) {
    let asked = AtomicBool::new(false);
    let service = service_fn(|req: Request<Incoming>| {
        asked.store(true, Relaxed);
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(ConnectInfo(peer));
        router.call(req)
    });
    let mut server = http1::Builder::new();
    server.timer(TokioTimer::new()).header_read_timeout(NEXT).max_buf_size(BUFFER);
    let mut open = pin!(server.serve_connection(TokioIo::new(stream), service).with_upgrades());
    let (mut waited, mut looked, mut told) = (pin!(sleep(first)), false, false);
    loop {
        tokio::select! {
            // An error is a client that went away or was too slow.
            _ = open.as_mut() => return,
            () = &mut waited, if !looked => {
                looked = true;
                if !asked.load(Relaxed) {
                    return;
                }
            }
            _ = stopping.wait_for(|s| *s), if !told => {
                told = true;
                open.as_mut().graceful_shutdown();
            }
        }
    }
}

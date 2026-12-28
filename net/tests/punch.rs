//! Hole punching through a router that changes ports for every
//! destination, simulated in a process of its own, with this one held to
//! macOS's default limit of 256 open files.
//!
//! `cargo test -p remotesync-net --test punch -- --nocapture` shows times.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use remotesync_net::punch::{Offer, POOL, Pool, punch};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use tokio::net::UdpSocket;

/// Set in the router's process: the outside devices' addresses.
const ROUTER: &str = "PUNCH_TEST_ROUTER";
/// The router's public address.
const OUTSIDE: &str = "127.0.0.3";
const DEVICES: usize = 8;
const ROUNDS: usize = 5;

fn set_open_files(n: u64) {
    let maximum = getrlimit(Resource::Nofile).maximum;
    let current = Some(maximum.map_or(n, |m| m.min(n)));
    setrlimit(Resource::Nofile, Rlimit { current, maximum }).unwrap();
}

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

/// The router's process, stopped however the test ends.
struct Router(Child);

impl Drop for Router {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One inside socket's outside port for one device.
#[derive(Clone)]
struct OutsidePort {
    sock: Arc<UdpSocket>,
    /// What goes out reaches the device.
    open: Arc<AtomicBool>,
}

/// The router: for each outside device, an inside address standing for it.
/// Each inside socket gets a random outside port per device, which lets in
/// only what that device sends. Every other pair of devices has a router of
/// its own, which lets in only what comes from where the device sent to.
async fn route(devices: Vec<SocketAddr>) {
    for (i, device) in devices.into_iter().enumerate() {
        let inside = Arc::new(UdpSocket::bind("127.0.0.2:0").await.unwrap());
        println!("inside {}", inside.local_addr().unwrap());
        let lets_in_all = i / 2 % 2 == 0;
        tokio::spawn(async move {
            let mut ports: HashMap<SocketAddr, OutsidePort> = HashMap::new();
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = inside.recv_from(&mut buf).await else {
                    continue;
                };
                let port = match ports.get(&from) {
                    Some(p) => p.clone(),
                    None => {
                        let sock = loop {
                            let port = rand::random_range(1024..=65535u16);
                            if let Ok(s) = UdpSocket::bind((OUTSIDE, port)).await {
                                break Arc::new(s);
                            }
                        };
                        let port = OutsidePort {
                            sock,
                            open: Arc::new(AtomicBool::new(lets_in_all)),
                        };
                        ports.insert(from, port.clone());
                        tokio::spawn(let_in(port.clone(), device, inside.clone(), from));
                        port
                    }
                };
                if port.open.load(Relaxed) {
                    let _ = port.sock.send_to(&buf[..n], device).await;
                }
            }
        });
    }
    std::future::pending::<()>().await;
}

/// Passes what `device` sends to an outside port on to its inside socket.
async fn let_in(port: OutsidePort, device: SocketAddr, inside: Arc<UdpSocket>, to: SocketAddr) {
    let mut buf = [0u8; 2048];
    loop {
        if let Ok((n, at)) = port.sock.recv_from(&mut buf).await
            && at == device
        {
            port.open.store(true, Relaxed);
            let _ = inside.send_to(&buf[..n], to).await;
        }
    }
}

/// Where the next datagram `tag` comes from, past leftover probes.
async fn hear(sock: &UdpSocket, tag: &[u8]) -> SocketAddr {
    let mut buf = [0u8; 2048];
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok((n, from)) = sock.recv_from(&mut buf).await
                && &buf[..n] == tag
            {
                return from;
            }
        }
    })
    .await
    .expect("the path carries data")
}

/// `a` speaks first, to `to`; `b` answers where it heard that from.
async fn talk(a: &UdpSocket, to: SocketAddr, b: &UdpSocket) {
    a.send_to(b"hello", to).await.unwrap();
    let back = hear(b, b"hello").await;
    b.send_to(b"yes", back).await.unwrap();
    hear(a, b"yes").await;
}

#[test]
fn many_devices_at_once_behind_a_router_that_changes_ports() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    match std::env::var(ROUTER) {
        Ok(list) => {
            set_open_files(65536);
            rt.block_on(route(list.split(',').map(|a| a.parse().unwrap()).collect()));
        }
        Err(_) => rt.block_on(run()),
    }
}

async fn run() {
    // The outside devices, each on an easy network.
    let mut easy = Vec::new();
    for _ in 0..DEVICES {
        easy.push(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    }
    let at: Vec<SocketAddr> = easy.iter().map(|s| s.local_addr().unwrap()).collect();
    let list: Vec<String> = at.iter().map(SocketAddr::to_string).collect();
    let mut router = Router(
        Command::new(std::env::current_exe().unwrap())
            .arg("--nocapture")
            .env(ROUTER, list.join(","))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(router.0.stdout.take().unwrap()).lines();
    let mut inside: Vec<SocketAddr> = Vec::new();
    while inside.len() < DEVICES {
        let line = lines.next().expect("the router runs").unwrap();
        if let Some((_, a)) = line.rsplit_once("inside ") {
            inside.push(a.parse().unwrap());
        }
    }

    set_open_files(256);
    let pool = Pool::default();
    let before = open_files();
    let most_files = Arc::new(AtomicUsize::new(0));
    let most_shared = Arc::new(AtomicUsize::new(0));
    let watch = tokio::spawn({
        let (pool, files, shared) = (pool.clone(), most_files.clone(), most_shared.clone());
        async move {
            loop {
                files.fetch_max(open_files(), Relaxed);
                shared.fetch_max(pool.open(), Relaxed);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    });
    let mut times = Vec::new();
    for round in 0..ROUNDS {
        let mut all = tokio::task::JoinSet::new();
        for (i, outside) in easy.drain(..).enumerate() {
            let (pool, inside, at) = (pool.clone(), inside[i], at[i]);
            all.spawn(async move {
                let session = (round * DEVICES + i) as u64;
                let hard = Offer {
                    session,
                    addrs: vec![format!("{OUTSIDE}:9").parse().unwrap()],
                    hard: true,
                    iroh: false,
                };
                let theirs = Offer {
                    session,
                    addrs: vec![inside],
                    hard: false,
                    iroh: false,
                };
                // Either side may be the one that connects.
                let out_connects = i % 2 == 0;
                let unused = Pool::default();
                let limit = Duration::from_secs(8);
                let start = Instant::now();
                // One attempt in a hundred meets no port among those it
                // tries: made again, as RemoteSync does.
                let mut outside = Some(outside);
                let mut tries = 0;
                let ((hs, to), (es, from)) = loop {
                    let own = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                    let out = match outside.take() {
                        Some(s) => s,
                        None => UdpSocket::bind(at).await.unwrap(),
                    };
                    let (h, e) = tokio::join!(
                        punch(own, &pool, &hard, &theirs, limit),
                        punch(out, &unused, &theirs, &hard, limit),
                    );
                    tries += 1;
                    match (h, e) {
                        (Ok(h), Ok(e)) => break (h, e),
                        (h, e) if tries == 3 => panic!("inside {h:?}, outside {e:?}"),
                        _ => {}
                    }
                };
                let took = start.elapsed();
                // Both took the same path: what the connecting side sends
                // arrives, and so does the answer.
                if out_connects {
                    talk(&es, from, &hs).await;
                } else {
                    talk(&hs, to, &es).await;
                }
                took
            });
        }
        times.extend(all.join_all().await);
        assert_eq!(pool.open(), 0, "closed with the last attempt");
        for device in &at {
            easy.push(UdpSocket::bind(device).await.unwrap());
        }
    }
    watch.abort();
    times.sort();
    let (files, shared) = (most_files.load(Relaxed), most_shared.load(Relaxed));
    println!(
        "{} of {} through; median {:?}, slowest {:?}; at most {shared} shared sockets and {files} open files",
        times.len(),
        DEVICES * ROUNDS,
        times[times.len() / 2],
        times[times.len() - 1],
    );
    assert!(shared <= POOL, "{shared} shared sockets");

    // Attempts that fail or are dropped midway, as over weeks: nothing
    // stays open.
    for session in 1000..1500 {
        let theirs = Offer {
            session,
            addrs: vec!["127.0.0.1:9".parse().unwrap()],
            hard: false,
            iroh: false,
        };
        let mine = Offer {
            hard: true,
            ..theirs.clone()
        };
        let own = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let short = Duration::from_millis(1 + session % 4);
        let attempt = punch(own, &pool, &mine, &theirs, short);
        if session % 3 == 0 {
            let _ = tokio::time::timeout(Duration::from_millis(1), attempt).await;
        } else {
            assert!(attempt.await.is_err());
        }
    }
    assert_eq!(pool.open(), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while open_files() > before {
        assert!(
            Instant::now() < deadline,
            "{} open files, {before} before",
            open_files()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

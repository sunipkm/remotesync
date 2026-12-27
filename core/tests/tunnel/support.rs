//! The account server, the devices and the local services the tests use.

use std::sync::Arc;
use std::time::Duration;

use remotesync_core::Locked;
use remotesync_core::account::Status;
use remotesync_core::node::Node;
use remotesync_server::{App, auth, config, db::Db};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub async fn server() -> (remotesync_server::Running, String) {
    let api = free_port();
    let public = format!("http://127.0.0.1:{api}");
    let cfg = config::Config {
        public_url: public.clone(),
        listen: format!("127.0.0.1:{api}").parse().unwrap(),
        database: "unused".into(),
        cert: None,
        key: None,
        github: None,
        relay: Some(config::Relay {
            url: public.clone(),
            quic_listen: None,
            client_rate: None,
            punch_listen: Some(vec!["127.0.0.1:0".parse().unwrap(); 2]),
        }),
        limits: Default::default(),
        admin_socket: None,
        releases: String::new(),
    };
    let provider = Arc::new(auth::Fake {
        callback: cfg.callback_url(),
        refuse: vec![],
        ..Default::default()
    });
    let app = App::new(cfg, Db::memory().unwrap(), provider);
    (remotesync_server::start(app).await.unwrap(), public)
}

pub fn device(name: &str, dir: &tempfile::TempDir) -> Arc<Node> {
    let node = Node::new(dir.path().to_path_buf(), tokio::runtime::Handle::current()).unwrap();
    {
        let mut cfg = node.config.locked();
        cfg.name = name.into();
        cfg.download_dir = dir.path().join("Downloads");
    }
    node.save_config().unwrap();
    node
}

pub async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub async fn sign_in(node: &Arc<Node>, server: &str, who: &str) {
    node.sign_in(server).unwrap();
    let mut url = None;
    until("sign-in link", || {
        if let Status::SignIn(u) = &node.account.locked().status {
            url = Some(u.clone());
        }
        url.is_some()
    })
    .await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = http.get(url.unwrap()).send().await.unwrap();
    let to = r.headers()["location"].to_str().unwrap().to_string();
    assert!(
        http.get(format!("{to}{who}"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    until("signed in", || {
        let st = node.account.locked();
        st.status == Status::Online && st.remote().is_some()
    })
    .await;
}

/// A TCP service on localhost answering each line with `tag` and the line.
pub async fn tcp_echo(tag: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut out = tag.as_bytes().to_vec();
                    out.extend_from_slice(&buf[..n]);
                    if s.write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// A TCP service on localhost that answers each connection with who is
/// behind it, as the daemon with this home states it.
#[cfg(unix)]
pub async fn tcp_whois(home: std::path::PathBuf) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let socket = home.join(remotesync_stream::proto::SOCKET_FILE);
    tokio::spawn(async move {
        while let Ok((mut s, from)) = l.accept().await {
            let socket = socket.clone();
            let ask = move || remotesync_stream::caller_at(&socket, from).unwrap();
            let who = tokio::task::spawn_blocking(ask).await.unwrap();
            let text = who.map_or("here".into(), |c| {
                format!(
                    "{} on {}",
                    c.person.unwrap_or("nobody".into()),
                    c.device_name
                )
            });
            s.write_all(text.as_bytes()).await.unwrap();
        }
    });
    port
}

/// Everything that a connection brings until it closes.
#[cfg(unix)]
pub async fn all(mut s: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

/// A UDP service on localhost answering each datagram with `tag` and it.
pub async fn udp_echo(tag: &'static str) -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = s.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = s.recv_from(&mut buf).await {
            let mut out = tag.as_bytes().to_vec();
            out.extend_from_slice(&buf[..n]);
            let _ = s.send_to(&out, from).await;
        }
    });
    port
}

pub async fn ask_tcp(port: u16, line: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(line.as_bytes()).await.unwrap();
    let mut buf = [0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut buf))
        .await
        .expect("an answer")
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

pub async fn ask_udp(port: u16, msg: &str) -> String {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    s.connect(("127.0.0.1", port)).await.unwrap();
    // The first datagram may come before the forward's flow is up.
    for _ in 0..20 {
        s.send(msg.as_bytes()).await.unwrap();
        let mut buf = [0u8; 2048];
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(500), s.recv(&mut buf)).await
        {
            return String::from_utf8_lossy(&buf[..n]).into_owned();
        }
    }
    panic!("no UDP answer");
}

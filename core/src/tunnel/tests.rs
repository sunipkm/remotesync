//! Ports, lists of ports, forward rules, and the relay's chunks.

use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use super::flows::speaks_ssh;
use super::settings::default_connect;
use super::*;

/// A relay's chunks keep their kinds: the stream's bytes, a datagram and
/// a route each read back as themselves, in order.
#[test]
fn route_chunks_read_back() {
    use super::relay::{Frame, read_frame, write_chunk, write_datagram, write_route};
    let mut out = Vec::new();
    write_chunk(&mut out, b"bytes").unwrap();
    write_route(&mut out, true).unwrap();
    write_datagram(&mut out, b"media").unwrap();
    write_route(&mut out, false).unwrap();
    let mut r = out.as_slice();
    assert!(matches!(read_frame(&mut r).unwrap(), Frame::Bytes(b) if b == b"bytes"));
    assert!(matches!(read_frame(&mut r).unwrap(), Frame::Route(true)));
    assert!(matches!(read_frame(&mut r).unwrap(), Frame::Datagram(d) if d == b"media"));
    assert!(matches!(read_frame(&mut r).unwrap(), Frame::Route(false)));
}

/// An ssh server is told by its greeting; a service that waits for
/// the client isn't taken for one.
#[tokio::test]
async fn ssh_servers_are_told_by_their_greeting() {
    async fn server(greeting: &'static [u8]) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let _ = c.write_all(greeting).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        port
    }
    let sshd = server(b"SSH-2.0-OpenSSH_9.6\r\n").await;
    let http = server(b"").await;
    let c = TcpStream::connect(("127.0.0.1", sshd)).await.unwrap();
    assert!(speaks_ssh(&c).await);
    let c = TcpStream::connect(("127.0.0.1", http)).await.unwrap();
    assert!(!speaks_ssh(&c).await);
}

#[test]
fn ports_read_and_write() {
    assert_eq!(
        "22".parse::<Port>().unwrap(),
        Port {
            udp: false,
            number: 22
        }
    );
    assert_eq!(
        "udp/53".parse::<Port>().unwrap(),
        Port {
            udp: true,
            number: 53
        }
    );
    assert_eq!("tcp/80".parse::<Port>().unwrap().to_string(), "80");
    assert!("udp/0".parse::<Port>().is_err());
    assert!("sctp/1".parse::<Port>().is_err());
    assert!("x".parse::<Port>().is_err());
    let t: TunnelSettings =
        toml::from_str("allow = true\nlisten = [\"3000\", \"udp/53\"]").unwrap();
    assert!(t.allow);
    assert_eq!(t.connect, default_connect(), "22 unless changed");
    assert_eq!(t.listen.len(), 2);
    assert!(t.listen[1].allows("udp/53".parse().unwrap()));
    assert!(!TunnelSettings::default().allow, "off unless turned on");
}

#[test]
fn port_lists() {
    let l = parse_port_list(" 22, 5432 ,8000-8100, udp/53, udp/5000-5010, 22").unwrap();
    assert_eq!(
        port_list_text(&l),
        "22, 5432, 8000-8100, udp/53, udp/5000-5010"
    );
    let p = |s: &str| s.parse::<Port>().unwrap();
    assert!(l.iter().any(|r| r.allows(p("8050"))));
    assert!(
        !l.iter().any(|r| r.allows(p("udp/8050"))),
        "TCP ranges are TCP"
    );
    assert!(l.iter().any(|r| r.allows(p("udp/5005"))));
    assert!(!l.iter().any(|r| r.allows(p("9000"))));
    assert_eq!(parse_port_list("none").unwrap(), vec![]);
    assert_eq!(parse_port_list("").unwrap(), vec![]);
    assert_eq!(parse_port_list("22, any").unwrap(), vec![PortRule::Any]);
    assert!(PortRule::Any.allows(p("udp/9")));
    assert!(parse_port_list("9-8").is_err());
    assert!(parse_port_list("x").is_err());
    // Written as text in config.toml, read back the same.
    let t: TunnelSettings =
        toml::from_str("connect = [\"any\"]\nlisten = [\"3000-3010\"]").unwrap();
    assert_eq!(t.connect, vec![PortRule::Any]);
    assert!(toml::to_string(&t).unwrap().contains("\"3000-3010\""));
}

#[test]
fn host_aliases() {
    assert_eq!(host_alias("Sunip's MacBook Pro"), "sunip-s-macbook-pro");
    assert_eq!(host_alias("dragonfly"), "dragonfly");
    assert_eq!(host_alias("  --  "), "");
}

#[test]
fn forward_rules_read_like_sentences() {
    let ids = |d: &str| Ok(format!("id-{d}"));
    let r = parse_rules(
        &["dragonfly:5432".into(), "to".into(), "here:6000".into()],
        false,
        ids,
    )
    .unwrap();
    assert_eq!(
        r[0].from,
        End {
            device: Some("id-dragonfly".into()),
            port: 5432
        }
    );
    assert_eq!(
        r[0].to,
        End {
            device: None,
            port: 6000
        }
    );
    assert!(!r[0].udp);
    // A bare port is here; UDP from either side.
    let r = parse_rules(
        &["dragonfly:udp/53".into(), "to".into(), "5353".into()],
        true,
        ids,
    )
    .unwrap();
    assert!(r[0].udp && r[0].lan);
    assert_eq!(r[0].to.device, None);
    // The other way, and several at once.
    let args: Vec<String> = "here:3000 to dragonfly:3000 pi:80 to 8080"
        .split(' ')
        .map(String::from)
        .collect();
    let r = parse_rules(&args, false, ids).unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].to.device.as_deref(), Some("id-dragonfly"));
    // Mistakes.
    for bad in ["5432 to 6000", "a:1 to b:2", "a:1 into 2", "a:1 to"] {
        let args: Vec<String> = bad.split(' ').map(String::from).collect();
        assert!(parse_rules(&args, false, ids).is_err(), "{bad}");
    }
}

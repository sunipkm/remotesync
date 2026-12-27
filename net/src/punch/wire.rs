//! The packets: scrambled, and our own control messages inside.

use std::net::{IpAddr, SocketAddr};

/// Masks the scrambled packets (not a secret: it only hides their shape).
const KEY: [u8; 32] = *b"remotesync punch scramble key v1";
/// Bytes of each packet masked (QUIC's identifying header is within).
const MASKED: usize = 32;
/// Our control messages start with this (after unscrambling).
const MAGIC: &[u8; 4] = b"RSP\x01";
pub(super) const WHOAMI: u8 = 1;
pub(super) const YOU_ARE: u8 = 2;
pub(super) const PROBE: u8 = 3;

/// `body` scrambled: 4 random bytes, then `body` with its first bytes
/// masked by a keyed hash of them.
pub fn scramble(body: &[u8]) -> Vec<u8> {
    let nonce: [u8; 4] = rand::random();
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(body);
    if let Some(body) = out.get_mut(4..) {
        mask(&nonce, body);
    }
    out
}

/// Undoes [`scramble`] in place; the body's length (it now starts at 0).
pub fn unscramble(buf: &mut [u8]) -> Option<usize> {
    if buf.len() < 5 {
        return None;
    }
    let nonce = *buf.first_chunk::<4>()?;
    buf.copy_within(4.., 0);
    let len = buf.len() - 4;
    mask(&nonce, buf.get_mut(..len)?);
    Some(len)
}

fn mask(nonce: &[u8; 4], body: &mut [u8]) {
    let m = blake3::keyed_hash(&KEY, nonce);
    for (b, k) in body.iter_mut().zip(m.as_bytes().iter()).take(MASKED) {
        *b ^= k;
    }
}

pub(super) fn control(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.push(kind);
    v.extend_from_slice(payload);
    scramble(&v)
}

/// A control message: its kind and payload, if `body` is one.
pub(super) fn parse_control(body: &[u8]) -> Option<(u8, &[u8])> {
    let rest = body.strip_prefix(MAGIC)?;
    let (kind, payload) = rest.split_first()?;
    Some((*kind, payload))
}

pub(super) fn encode_addr(a: SocketAddr) -> Vec<u8> {
    let mut v = Vec::new();
    match a.ip() {
        IpAddr::V4(ip) => {
            v.push(4);
            v.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            v.push(6);
            v.extend_from_slice(&ip.octets());
        }
    }
    v.extend_from_slice(&a.port().to_be_bytes());
    v
}

pub(super) fn decode_addr(b: &[u8]) -> Option<SocketAddr> {
    let (kind, b) = b.split_first()?;
    let (ip, rest): (IpAddr, &[u8]) = match *kind {
        4 => b
            .split_first_chunk::<4>()
            .map(|(ip, r)| ((*ip).into(), r))?,
        6 => b
            .split_first_chunk::<16>()
            .map(|(ip, r)| ((*ip).into(), r))?,
        _ => return None,
    };
    let port = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    Some(SocketAddr::new(ip, port))
}

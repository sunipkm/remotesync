//! RTP (RFC 3550) for Opus (RFC 7587), as GStreamer's `rtpopuspay` and
//! `rtpopusdepay` speak it (Linux's up to 0.3.1): payload type 96, a 48 kHz
//! clock.

/// The payload type both sides use.
const PAYLOAD_TYPE: u8 = 96;
const HEADER: usize = 12;

/// Numbers the packets this side sends.
pub struct Packetizer {
    seq: u16,
    timestamp: u32,
    ssrc: u32,
}

impl Packetizer {
    pub fn new() -> Packetizer {
        // Any start; the time is fine for a stream's identity.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        Packetizer {
            seq: (now & 0xffff) as u16,
            timestamp: now.rotate_left(7),
            ssrc: now ^ 0x5243_534e,
        }
    }

    /// An Opus packet of `samples` (48 kHz) as an RTP packet.
    pub fn wrap(&mut self, opus: &[u8], samples: u32) -> Vec<u8> {
        let mut p = Vec::with_capacity(HEADER + opus.len());
        p.push(0x80); // version 2
        p.push(PAYLOAD_TYPE);
        p.extend_from_slice(&self.seq.to_be_bytes());
        p.extend_from_slice(&self.timestamp.to_be_bytes());
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        p.extend_from_slice(opus);
        self.seq = self.seq.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(samples);
        p
    }

    /// `packets` of `samples` each were not sent (nothing was captured): the
    /// next one's number and time are as after them.
    pub fn skip(&mut self, packets: u32, samples: u32) {
        self.seq = self.seq.wrapping_add(packets as u16);
        self.timestamp = self.timestamp.wrapping_add(packets.wrapping_mul(samples));
    }
}

impl Default for Packetizer {
    fn default() -> Packetizer {
        Packetizer::new()
    }
}

/// A received packet: its sequence number and Opus payload.
pub struct Packet<'a> {
    pub seq: u16,
    pub payload: &'a [u8],
}

/// An RTP packet's sequence number and payload, if it is one (version 2, with its CSRCs,
/// extension and padding skipped).
pub fn parse(p: &[u8]) -> Option<Packet<'_>> {
    let (&first, rest) = p.split_first()?;
    if first >> 6 != 2 {
        return None;
    }
    let csrcs = usize::from(first & 0x0f) * 4;
    let seq = u16::from_be_bytes([*p.get(2)?, *p.get(3)?]);
    // The timestamp (bytes 4 to 7) isn't needed: packets are in 20 ms.
    p.get(7)?;
    let mut start = HEADER + csrcs;
    if first & 0x10 != 0 {
        let words = u16::from_be_bytes([*p.get(start + 2)?, *p.get(start + 3)?]);
        start += 4 + usize::from(words) * 4;
    }
    let mut end = p.len();
    if first & 0x20 != 0 {
        let pad = usize::from(*p.last()?);
        end = end.checked_sub(pad)?;
    }
    let _ = rest;
    Some(Packet {
        seq,
        payload: p.get(start..end)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_count_on() {
        let mut out = Packetizer::new();
        let a = out.wrap(&[1, 2, 3], 960);
        let b = out.wrap(&[4], 960);
        let (pa, pb) = (parse(&a).unwrap(), parse(&b).unwrap());
        assert_eq!(pa.payload, &[1, 2, 3]);
        assert_eq!(pb.seq, pa.seq.wrapping_add(1));
        let ts = |p: &[u8]| u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
        assert_eq!(ts(&b), ts(&a).wrapping_add(960));
        assert!(parse(&[0x40, 96]).is_none(), "not version 2");
        assert!(parse(&[0x80]).is_none(), "too short");
    }
}

//! Wire format v2 (UDP). Every packet starts with an 8-byte common header:
//!
//! ```text
//! 0..2   magic "AL"
//! 2      version (2)
//! 3      type: 0 = audio, 1 = report, 2 = echo
//! 4..8   link token (u32 BE) derived from the shared key; 0 when no key is set
//! ```
//!
//! **Audio** (sender -> receiver), 22-byte header then blocks:
//! ```text
//! 8 codec, 9 channels, 10 block count, 11 reserved,
//! 12..14 frame samples per channel (u16), 14..22 sequence of block 0 (u64)
//! blocks: u16 length + payload; block i carries frame (seq - i)
//! ```
//!
//! **Report** (receiver -> sender, every 250 ms): keeps NAT open, tells the sender where to
//! stream, measures round-trip time, and carries receiver health back to the studio.
//!
//! **Echo** (sender -> receiver): answers a report so the receiver can measure RTT, and tells it
//! the sender-side latency (input buffer + frame + codec lookahead).

use std::collections::VecDeque;

use crate::codec::CodecKind;
use crate::jitter::StreamParams;

const MAGIC: [u8; 2] = *b"AL";
const VERSION: u8 = 2;
const COMMON_LEN: usize = 8;
pub const AUDIO_HEADER_LEN: usize = 22;
pub const VALID_FRAMES: [usize; 4] = [120, 240, 480, 960];

const T_AUDIO: u8 = 0;
const T_REPORT: u8 = 1;
const T_ECHO: u8 = 2;

/// Derive the link token from a shared key (FNV-1a 64, folded). Not encryption: it stops
/// strangers hijacking the link or using the sender as a traffic amplifier.
pub fn token(key: Option<&str>) -> u32 {
    let Some(k) = key.filter(|k| !k.is_empty()) else { return 0 };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in b"airlink-v2:".iter().chain(k.as_bytes()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let t = (h ^ (h >> 32)) as u32;
    t.max(1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Receiver's clock when sent (µs since its link started), echoed back for RTT.
    pub t_us: u64,
    pub concealed: u64,
    pub late: u64,
    pub depth_us: u32,
    /// Receiver's estimate of total one-way delay, input to output (µs).
    pub delay_us: u32,
    /// Clock-recovery correction in ppb (positive = sender faster).
    pub drift_ppb: i32,
    /// Bit 0: receiver is GPS/externally locked. Bit 1: output silent.
    pub flags: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    Audio { p: StreamParams, seq: u64, blocks: Vec<&'a [u8]> },
    Report(Report),
    Echo { t_us: u64, sender_lat_us: u32 },
}

fn common(out: &mut Vec<u8>, ty: u8, tok: u32) {
    out.clear();
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(ty);
    out.extend_from_slice(&tok.to_be_bytes());
}

pub fn build_audio(
    out: &mut Vec<u8>,
    tok: u32,
    p: StreamParams,
    seq: u64,
    blocks: &VecDeque<Vec<u8>>,
) {
    common(out, T_AUDIO, tok);
    out.push(p.codec as u8);
    out.push(p.channels as u8);
    out.push(blocks.len() as u8);
    out.push(0);
    out.extend_from_slice(&(p.frame as u16).to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    for b in blocks {
        out.extend_from_slice(&(b.len() as u16).to_be_bytes());
        out.extend_from_slice(b);
    }
}

pub fn build_report(out: &mut Vec<u8>, tok: u32, r: &Report) {
    common(out, T_REPORT, tok);
    out.extend_from_slice(&r.t_us.to_be_bytes());
    out.extend_from_slice(&r.concealed.to_be_bytes());
    out.extend_from_slice(&r.late.to_be_bytes());
    out.extend_from_slice(&r.depth_us.to_be_bytes());
    out.extend_from_slice(&r.delay_us.to_be_bytes());
    out.extend_from_slice(&r.drift_ppb.to_be_bytes());
    out.push(r.flags);
}

pub fn build_echo(out: &mut Vec<u8>, tok: u32, t_us: u64, sender_lat_us: u32) {
    common(out, T_ECHO, tok);
    out.extend_from_slice(&t_us.to_be_bytes());
    out.extend_from_slice(&sender_lat_us.to_be_bytes());
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(b[i..i + 8].try_into().unwrap())
}

/// Returns the packet's token and contents, or None if it isn't a valid v2 packet.
pub fn parse(buf: &[u8]) -> Option<(u32, Packet<'_>)> {
    if buf.len() < COMMON_LEN || buf[0..2] != MAGIC[..] || buf[2] != VERSION {
        return None;
    }
    let tok = u32_at(buf, 4);
    let pkt = match buf[3] {
        T_AUDIO => {
            if buf.len() < AUDIO_HEADER_LEN {
                return None;
            }
            let codec = CodecKind::from_u8(buf[8])?;
            let channels = buf[9] as usize;
            let nblocks = buf[10] as usize;
            let frame = u16_at(buf, 12) as usize;
            if !(1..=2).contains(&channels) || !VALID_FRAMES.contains(&frame) || nblocks == 0 {
                return None;
            }
            let seq = u64_at(buf, 14);
            let mut blocks = Vec::with_capacity(nblocks);
            let mut pos = AUDIO_HEADER_LEN;
            for _ in 0..nblocks {
                if pos + 2 > buf.len() {
                    return None;
                }
                let len = u16_at(buf, pos) as usize;
                pos += 2;
                if pos + len > buf.len() {
                    return None;
                }
                blocks.push(&buf[pos..pos + len]);
                pos += len;
            }
            Packet::Audio { p: StreamParams { codec, channels, frame }, seq, blocks }
        }
        T_REPORT => {
            if buf.len() < COMMON_LEN + 37 {
                return None;
            }
            let b = COMMON_LEN;
            Packet::Report(Report {
                t_us: u64_at(buf, b),
                concealed: u64_at(buf, b + 8),
                late: u64_at(buf, b + 16),
                depth_us: u32_at(buf, b + 24),
                delay_us: u32_at(buf, b + 28),
                drift_ppb: u32_at(buf, b + 32) as i32,
                flags: buf[b + 36],
            })
        }
        T_ECHO => {
            if buf.len() < COMMON_LEN + 12 {
                return None;
            }
            Packet::Echo { t_us: u64_at(buf, COMMON_LEN), sender_lat_us: u32_at(buf, COMMON_LEN + 8) }
        }
        _ => return None,
    };
    Some((tok, pkt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_roundtrip() {
        let p = StreamParams { codec: CodecKind::Opus, channels: 2, frame: 240 };
        let mut hist = VecDeque::new();
        hist.push_back(vec![1, 2, 3]);
        hist.push_back(vec![4, 5]);
        let mut out = Vec::new();
        build_audio(&mut out, 77, p, 42, &hist);
        let (tok, pkt) = parse(&out).unwrap();
        assert_eq!(tok, 77);
        assert_eq!(pkt, Packet::Audio { p, seq: 42, blocks: vec![&[1u8, 2, 3][..], &[4u8, 5][..]] });
        assert!(parse(&out[..out.len() - 1]).is_none());
    }

    #[test]
    fn report_and_echo_roundtrip() {
        let r = Report {
            t_us: 123_456,
            concealed: 9,
            late: 2,
            depth_us: 20_000,
            delay_us: 37_500,
            drift_ppb: -42_000,
            flags: 1,
        };
        let mut out = Vec::new();
        build_report(&mut out, 5, &r);
        assert_eq!(parse(&out), Some((5, Packet::Report(r))));
        build_echo(&mut out, 5, 999, 8_000);
        assert_eq!(parse(&out), Some((5, Packet::Echo { t_us: 999, sender_lat_us: 8_000 })));
    }

    #[test]
    fn tokens() {
        assert_eq!(token(None), 0);
        assert_eq!(token(Some("")), 0);
        assert_ne!(token(Some("studio")), 0);
        assert_ne!(token(Some("studio")), token(Some("Studio")));
        assert_eq!(token(Some("studio")), token(Some("studio")));
    }
}

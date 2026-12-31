//! Optional protocol 21 video protection. A stripe of XOR parity follows
//! the encoded picture on the same stream. A missing packet can straddle
//! two stripes: its bytes still occupy distinct columns. QUIC supplies
//! authenticated offsets and retransmits anything we cannot recover.
use std::ops::Range;

use crate::{FrameHeader, ProtoError, decode, encode_framed};

pub const VERSION: u32 = 21;
const TAG: [u8; 4] = *b"XOR1";
const STRIPE: usize = 1500;
// Bound redundancy to 12.5% and speculative allocation on the receiver.
pub const SIZES: Range<usize> = 8 * STRIPE..4 * 1024 * 1024;

// Protocol 23 appends the time the frame entered QUIC, after any XOR
// metadata. Older peers ignore the trailing fields in the framed prefix.
const SENT: [u8; 4] = *b"SNT1";

pub fn header(
    frame: FrameHeader,
    protected_size: Option<usize>,
    sent_us: u64,
) -> Result<Vec<u8>, ProtoError> {
    match protected_size {
        Some(size) => encode_framed(&(frame, TAG, size as u32, SENT, sent_us)),
        None => encode_framed(&(frame, SENT, sent_us)),
    }
}

pub fn parse(bytes: &[u8]) -> Result<(FrameHeader, Option<Picture>, u64), ProtoError> {
    let (frame, mut extension) = postcard::take_from_bytes::<FrameHeader>(bytes)?;
    let picture = if let Some(encoded_size) = extension.strip_prefix(&TAG) {
        let (size, rest) = postcard::take_from_bytes::<u32>(encoded_size)?;
        extension = rest;
        let size = size as usize;
        if !SIZES.contains(&size) {
            return Err(ProtoError::TooLarge(size));
        }
        let total = size + STRIPE;
        Some(Picture {
            bytes: vec![0; total],
            missing: std::iter::once(0..total).collect(),
        })
    } else {
        None
    };
    let sent_us = match extension.strip_prefix(&SENT) {
        Some(timestamp) => decode::<u64>(timestamp)?,
        None => frame.capture_us.saturating_add(frame.encode_us as u64),
    };
    Ok((frame, picture, sent_us))
}

pub fn parity(data: &[u8]) -> [u8; STRIPE] {
    let mut xor = [0; STRIPE];
    for stripe in data.chunks(STRIPE) {
        for (x, b) in xor.iter_mut().zip(stripe) {
            *x ^= b;
        }
    }
    xor
}

pub struct Picture {
    bytes: Vec<u8>,
    missing: Vec<Range<usize>>,
}

#[derive(Debug, PartialEq)]
pub enum Progress {
    Waiting,
    Complete,
    Repaired,
}

impl Picture {
    /// QUIC unordered reads deliver disjoint byte ranges, once each.
    pub fn push(&mut self, offset: usize, chunk: &[u8]) -> Option<Progress> {
        let end = offset.checked_add(chunk.len())?;
        let i = self.missing.partition_point(|r| r.end <= offset);
        let gap = self.missing.get(i)?.clone();
        if offset < gap.start || end > gap.end || chunk.is_empty() {
            return None;
        }
        self.bytes[offset..end].copy_from_slice(chunk);
        if offset == gap.start {
            if end == gap.end {
                self.missing.remove(i);
            } else {
                self.missing[i].start = end;
            }
        } else {
            self.missing[i].end = offset;
            if end < gap.end {
                self.missing.insert(i + 1, end..gap.end);
            }
        }

        let size = self.bytes.len() - STRIPE;
        if self.missing.first().is_none_or(|r| r.start >= size) {
            return Some(Progress::Complete);
        }
        if let [hole] = self.missing.as_slice()
            && hole.len() <= STRIPE
            && hole.end <= size
        {
            // Missing bytes still contain zero. Fold in the parity suffix
            // separately: the final data stripe can be short.
            let known = parity(&self.bytes[..size]);
            for pos in hole.clone() {
                let col = pos % STRIPE;
                self.bytes[pos] = known[col] ^ self.bytes[size + col];
            }
            return Some(Progress::Repaired);
        }
        Some(Progress::Waiting)
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.bytes.truncate(self.bytes.len() - STRIPE);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Codec;

    fn frame() -> FrameHeader {
        FrameHeader {
            surface: 1,
            seq: 2,
            capture_us: 3,
            encode_us: 4,
            keyframe: false,
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            full_chroma: false,
        }
    }

    #[test]
    fn old_header_and_unprotected_payload() {
        let bytes = encode_framed(&frame()).unwrap();
        let (h, picture, sent) = parse(&bytes[4..]).unwrap();
        assert_eq!(h, frame());
        assert!(picture.is_none());
        assert_eq!(sent, 7);
        let old = encode_framed(&(frame(), TAG, 15000u32)).unwrap();
        let (_, picture, sent) = parse(&old[4..]).unwrap();
        assert!(picture.is_some());
        assert_eq!(sent, 7);
    }

    #[test]
    fn send_time_preserves_the_original_header_and_parity_size() {
        for size in [None, Some(15000)] {
            let bytes = header(frame(), size, 8007).unwrap();
            let (h, picture, sent) = parse(&bytes[4..]).unwrap();
            assert_eq!(h, frame());
            assert_eq!(picture.is_some(), size.is_some());
            assert_eq!(sent, 8007);
            assert_eq!(decode::<FrameHeader>(&bytes[4..]).unwrap(), h);
            if size.is_some() {
                assert_eq!(
                    decode::<(FrameHeader, [u8; 4], u32)>(&bytes[4..]).unwrap(),
                    (h, TAG, 15000)
                );
            }
        }
    }

    #[test]
    fn bounds_declared_size_before_allocating() {
        for size in [0, SIZES.start - 1, SIZES.end, u32::MAX as usize] {
            let bytes = header(frame(), Some(size), 7).unwrap();
            assert!(parse(&bytes[4..]).is_err());
        }
    }

    #[test]
    fn multiple_holes_need_retransmission_before_repair() {
        let data: Vec<_> = (0..15_007).map(|i| (i * 17) as u8).collect();
        let h = header(frame(), Some(data.len()), 7).unwrap();
        let mut pic = parse(&h[4..]).unwrap().1.unwrap();
        assert_eq!(
            pic.push(data.len(), &parity(&data)),
            Some(Progress::Waiting)
        );
        assert_eq!(pic.push(1000, &data[1000..8000]), Some(Progress::Waiting));
        assert_eq!(pic.push(9000, &data[9000..]), Some(Progress::Waiting));
        assert_eq!(pic.push(0, &data[..1000]), Some(Progress::Repaired));
        assert_eq!(pic.finish(), data);
    }

    #[test]
    fn recovers_one_packet_even_across_stripes() {
        let data: Vec<_> = (0..30_127).map(|i| (i * 13) as u8).collect();
        let h = header(frame(), Some(data.len()), 7).unwrap();
        let p = parity(&data);
        for start in [0, 1440, 9999, data.len() - STRIPE] {
            let mut pic = parse(&h[4..]).unwrap().1.unwrap();
            let end = start + STRIPE;
            if start > 0 {
                pic.push(0, &data[..start]).unwrap();
            }
            if end < data.len() {
                pic.push(end, &data[end..]).unwrap();
            }
            assert_eq!(pic.push(data.len(), &p), Some(Progress::Repaired));
            assert_eq!(pic.finish(), data);
        }
    }

    #[test]
    fn waits_for_retransmission_and_does_not_need_parity_for_intact_frames() {
        let data = vec![42; 15_000];
        let h = header(frame(), Some(data.len()), 7).unwrap();
        let mut pic = parse(&h[4..]).unwrap().1.unwrap();
        assert_eq!(pic.push(16_500, &[0]), None);
        assert_eq!(pic.push(3000, &data[3000..]), Some(Progress::Waiting));
        assert_eq!(pic.push(0, &data[..3000]), Some(Progress::Complete));
        assert_eq!(pic.finish(), data);
    }
}

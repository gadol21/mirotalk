//! Minimal-latency ordered jitter buffer for 10 ms Opus RTP audio frames.

use std::collections::BTreeMap;

/// 10 ms frame at 48 kHz = 480 samples per channel.
pub const FRAME_DURATION_MS: u16 = 10;

#[derive(Debug, Clone)]
pub struct JitterPacket {
    pub seq: u16,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct JitterStats {
    pub buffered_frames: usize,
    pub target_frames: usize,
    pub buffered_ms: u16,
    pub underruns: u64,
    pub late_drops: u64,
    pub overflow_drops: u64,
}

/// Ordered audio jitter buffer that minimizes playout delay while absorbing small Wi-Fi jitter.
///
/// Uses sequence-number wraparound arithmetic (`u16::wrapping_sub`) so calls running for hours
/// seamlessly cross the 65535 -> 0 RTP sequence boundary.
pub struct AudioJitterBuffer {
    target_frames: usize,
    max_frames: usize,
    next_seq: Option<u16>,
    primed: bool,
    queue: BTreeMap<i32, Vec<u8>>,
    base_seq: u16,
    underruns: u64,
    late_drops: u64,
    overflow_drops: u64,
}

impl AudioJitterBuffer {
    pub fn new(target_ms: u16) -> Self {
        let target_frames =
            (target_ms.max(FRAME_DURATION_MS) as usize).div_ceil(FRAME_DURATION_MS as usize);
        let max_frames = (target_frames + 4).max(6);
        Self {
            target_frames,
            max_frames,
            next_seq: None,
            primed: false,
            queue: BTreeMap::new(),
            base_seq: 0,
            underruns: 0,
            late_drops: 0,
            overflow_drops: 0,
        }
    }

    pub fn set_target_ms(&mut self, target_ms: u16) {
        let target_frames =
            (target_ms.max(FRAME_DURATION_MS) as usize).div_ceil(FRAME_DURATION_MS as usize);
        self.target_frames = target_frames;
        self.max_frames = (target_frames + 4).max(6);
        self.trim_overflow();
    }

    pub fn push(&mut self, seq: u16, payload: Vec<u8>) {
        if self.next_seq.is_none() {
            self.base_seq = seq;
            self.next_seq = Some(seq);
        }

        let expected = self.next_seq.unwrap();
        let rel_to_expected = seq.wrapping_sub(expected) as i16 as i32;

        // Drop packets that arrived after we already played past their sequence number.
        if self.primed && rel_to_expected < 0 {
            self.late_drops += 1;
            return;
        }

        // Large jump (> 2 seconds) indicates a stream restart or SSRC discontinuity: resync.
        if rel_to_expected.abs() > 200 {
            self.queue.clear();
            self.base_seq = seq;
            self.next_seq = Some(seq);
            self.primed = false;
        }

        let key = seq.wrapping_sub(self.base_seq) as i16 as i32;
        self.queue.insert(key, payload);

        if !self.primed && self.queue.len() >= self.target_frames {
            self.primed = true;
            if let Some(&first_key) = self.queue.keys().next() {
                self.next_seq = Some(self.base_seq.wrapping_add(first_key as u16));
            }
        }

        self.trim_overflow();
    }

    /// Pop the next 10 ms Opus frame for playout, or `None` if an underrun occurred
    /// (caller should run Opus PLC `decode(&[], ...)`).
    pub fn pop(&mut self) -> Option<Vec<u8>> {
        if !self.primed {
            return None;
        }

        let expected = self.next_seq?;
        let key = expected.wrapping_sub(self.base_seq) as i16 as i32;

        if let Some(pkt) = self.queue.remove(&key) {
            self.advance_seq(expected.wrapping_add(1));
            return Some(pkt);
        }

        // If we have buffered frames ahead of `expected` beyond target, catch up rather than stalling.
        if self.queue.len() > self.target_frames
            && let Some(&first_key) = self.queue.keys().next()
            && let Some(pkt) = self.queue.remove(&first_key)
        {
            let jumped_seq = self.base_seq.wrapping_add(first_key as u16);
            self.advance_seq(jumped_seq.wrapping_add(1));
            return Some(pkt);
        }

        self.underruns += 1;
        self.advance_seq(expected.wrapping_add(1));
        if self.queue.is_empty() {
            self.primed = false;
        }
        None
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats {
            buffered_frames: self.queue.len(),
            target_frames: self.target_frames,
            buffered_ms: (self.queue.len() as u16) * FRAME_DURATION_MS,
            underruns: self.underruns,
            late_drops: self.late_drops,
            overflow_drops: self.overflow_drops,
        }
    }

    fn advance_seq(&mut self, next: u16) {
        self.next_seq = Some(next);
        // Re-anchor base_seq periodically so relative i16 keys never wrap.
        let drift = next.wrapping_sub(self.base_seq) as i16;
        if !(-10_000..=10_000).contains(&drift) {
            let old_base = self.base_seq;
            self.base_seq = next;
            let entries: Vec<(i32, Vec<u8>)> = self
                .queue
                .iter()
                .map(|(k, v)| {
                    let seq = old_base.wrapping_add(*k as u16);
                    let new_k = seq.wrapping_sub(self.base_seq) as i16 as i32;
                    (new_k, v.clone())
                })
                .collect();
            self.queue.clear();
            for (k, v) in entries {
                self.queue.insert(k, v);
            }
        }
    }

    fn trim_overflow(&mut self) {
        while self.queue.len() > self.max_frames {
            if let Some((&oldest, _)) = self.queue.iter().next() {
                self.queue.remove(&oldest);
                self.overflow_drops += 1;
                if let Some(&new_first) = self.queue.keys().next() {
                    self.next_seq = Some(self.base_seq.wrapping_add(new_first as u16));
                }
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_out_of_order_packets_with_minimal_target() {
        let mut jb = AudioJitterBuffer::new(20); // 2 frames
        jb.push(101, vec![2]);
        assert_eq!(jb.pop(), None); // not primed yet
        jb.push(100, vec![1]);
        assert_eq!(jb.pop(), Some(vec![1]));
        assert_eq!(jb.pop(), Some(vec![2]));
        assert_eq!(jb.pop(), None); // underrun
        assert_eq!(jb.stats().underruns, 1);
    }

    #[test]
    fn handles_u16_sequence_wraparound() {
        let mut jb = AudioJitterBuffer::new(10); // 1 frame
        jb.push(65535, vec![10]);
        jb.push(0, vec![11]);
        jb.push(1, vec![12]);
        assert_eq!(jb.pop(), Some(vec![10]));
        assert_eq!(jb.pop(), Some(vec![11]));
        assert_eq!(jb.pop(), Some(vec![12]));
    }

    #[test]
    fn trims_overflow_to_bound_latency() {
        let mut jb = AudioJitterBuffer::new(10); // target 1, max 6
        for i in 0..15u16 {
            jb.push(i, vec![i as u8]);
        }
        assert!(jb.stats().buffered_frames <= 6);
        assert!(jb.stats().overflow_drops > 0);
        // Should play recent frames rather than stale ones
        let popped = jb.pop().unwrap();
        assert!(popped[0] >= 9);
    }
}

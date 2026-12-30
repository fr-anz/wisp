//! Single producer handoff. A generation belongs to one negotiated video format.
use anyhow::{Result, ensure};
use std::sync::{
    Mutex,
    atomic::{Ordering, compiler_fence},
};

pub const ARRIVAL_NS: u64 = 20_000_000;
pub const QUIET_NS: u64 = 50_000_000;

pub fn monotonic_now_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub bgrx: Vec<u8>,
    pub timestamp_ns: u64,
    pub generation: u64,
}

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the mutable slice owns each initialized byte exclusively.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

impl Drop for RawFrame {
    fn drop(&mut self) {
        wipe(&mut self.bgrx);
        #[cfg(test)]
        tests::observe_wipe(&self.bgrx);
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    latest: Option<RawFrame>,
    // Retain timing evidence after the consumer takes ownership of the pixels.
    arrived: Option<u64>,
    stamped: u64,
}

#[derive(Default)]
pub struct FrameSlot(Mutex<State>);

impl FrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.0.lock().unwrap().generation
    }

    /// Call before reconnecting or applying a format change. Capture this ID
    /// before mapping a buffer and pass it back unchanged to publish.
    pub fn invalidate(&self) -> u64 {
        let mut s = self.0.lock().unwrap();
        s.generation = s
            .generation
            .checked_add(1)
            .expect("frame generation exhausted");
        s.latest = None;
        s.arrived = None;
        s.generation
    }

    pub fn publish(
        &self,
        generation: u64,
        width: u32,
        height: u32,
        bgrx: Vec<u8>,
        arrived_ns: u64,
    ) -> Result<bool> {
        let mut frame = RawFrame {
            width,
            height,
            bgrx,
            timestamp_ns: 0,
            generation,
        };
        let mut s = self.0.lock().unwrap();
        if generation != s.generation {
            return Ok(false);
        }
        s.arrived = None;
        s.latest = None;
        ensure!(
            (1..=8192).contains(&width)
                && (1..=8192).contains(&height)
                && frame.bgrx.len() == (width * height * 4) as usize,
            "invalid packed frame"
        );
        s.stamped = s.stamped.max(arrived_ns.saturating_sub(ARRIVAL_NS));
        frame.timestamp_ns = s.stamped;
        s.arrived = Some(arrived_ns);
        s.latest = Some(frame);
        Ok(true)
    }

    /// The consumer must forward pending pixels first. Otherwise a keepalive
    /// would certify the previous image while new damage is waiting.
    pub fn keepalive(&self, generation: u64, now_ns: u64) -> Option<u64> {
        let mut s = self.0.lock().unwrap();
        if generation != s.generation
            || s.latest.is_some()
            || now_ns.saturating_sub(s.arrived?) < QUIET_NS
        {
            return None;
        }
        let stamp = now_ns.checked_sub(QUIET_NS)?;
        if stamp < s.stamped {
            return None;
        }
        s.stamped = stamp;
        Some(stamp)
    }

    pub fn take_latest(&self) -> Option<RawFrame> {
        self.0.lock().unwrap().latest.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    thread_local! { static WIPED: Cell<usize> = const { Cell::new(0) }; }
    // Inspect the allocation while still live, just before Vec deallocation.
    pub(super) fn observe_wipe(pixels: &[u8]) {
        assert!(pixels.iter().all(|&p| p == 0));
        WIPED.set(WIPED.get() + pixels.len());
    }
    #[test]
    fn stamps_and_quiet_window() {
        let slot = FrameSlot::new();
        assert!(slot.keepalive(0, u64::MAX).is_none());
        for (arrival, expected) in [(1, 0), (100_000_000, 80_000_000), (99_000_000, 80_000_000)] {
            assert!(slot.publish(0, 1, 1, vec![255; 4], arrival).unwrap());
            assert!(slot.keepalive(0, u64::MAX).is_none());
            assert_eq!(slot.take_latest().unwrap().timestamp_ns, expected);
        }
        assert_eq!(slot.keepalive(0, 148_999_999), None);
        assert_eq!(slot.keepalive(0, 149_000_000), Some(99_000_000));
        assert_eq!(slot.keepalive(0, 200_000_000), Some(150_000_000));
        assert_eq!(slot.keepalive(0, 199_000_000), None);
        assert!(monotonic_now_ns() <= super::monotonic_now_ns());
    }
    #[test]
    fn renegotiation_wipes_pending_and_late_frames() {
        WIPED.set(0);
        let slot = FrameSlot::new();
        slot.publish(0, 1, 1, vec![1; 4], 1).unwrap();
        let next = slot.invalidate();
        assert_eq!(next, 1);
        assert!(!slot.publish(0, 1, 1, vec![2; 4], 2).unwrap());
        assert_eq!(WIPED.get(), 8);
        assert!(slot.take_latest().is_none());
        for g in [0, next] {
            assert_eq!(slot.keepalive(g, u64::MAX), None);
        }
        slot.publish(next, 1, 1, vec![3; 4], 3).unwrap();
        drop(slot.take_latest());
        assert_eq!(WIPED.get(), 12);
        assert_eq!(slot.keepalive(0, u64::MAX), None);
        assert!(slot.publish(next, u32::MAX, 2, vec![9], 4).is_err());
        assert_eq!(slot.keepalive(next, u64::MAX), None);
        assert_eq!(WIPED.get(), 13);
    }
}

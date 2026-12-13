//! Canaan's V/F order (vf_step_toward in the A3197S SDK) on the minerd side:
//! raise the core rail before the clock goes up, lower the clock before the
//! rail comes down.
//!
//! rtos_core already applies a rail raise ahead of the PLL ramp when both
//! arrive in the same pass. minerd sends them as two IPC messages, so a
//! clock that went out first could still ramp on the old, lower rail.
//! [VfGate] holds a clock change back while a rail raise is in flight,
//! until the DC-DC readback (i2c-3 0x48 reg 0xF8) reaches the target
//! (within half a 26 mV grid step) or [RAIL_WAIT_TIMEOUT] passes.

use std::time::{Duration, Instant};

/// DC-DC VOUT grid: 3600 mV reference, 26 mV per code step.
pub(crate) const DCDC_VOL_REF_MV: i32 = 3600;
pub(crate) const DCDC_STEP_MV: i32 = 26;
/// Longest a clock change waits for the rail readback.
pub(crate) const RAIL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Readback within this of the target counts as reached.
const RAIL_REACHED_SLACK_MV: i32 = DCDC_STEP_MV / 2;

/// Decodes the DC-DC VOUT code (i2c-3 0x48 reg 0xF8): 3600 + n*26, bit 7
/// set means below 3600.
pub(crate) fn decode_dcdc_code(code: u8) -> i32 {
    let n = (code & 0x7f) as i32 * DCDC_STEP_MV;
    if code & 0x80 != 0 {
        DCDC_VOL_REF_MV - n
    } else {
        DCDC_VOL_REF_MV + n
    }
}

/// True if moving from prev to new is a rail raise. An unknown previous
/// rail is treated as a raise, so the clock waits.
pub(crate) fn is_raise(new_mv: i32, prev_mv: Option<i32>) -> bool {
    prev_mv.is_none_or(|p| new_mv > p)
}

/// Gate between rail raises and clock changes.
#[derive(Debug, Default)]
pub(crate) struct VfGate {
    raise: Option<(i32, Instant)>,
    pending: Option<[u32; 4]>,
}

impl VfGate {
    pub(crate) const fn new() -> Self {
        VfGate {
            raise: None,
            pending: None,
        }
    }

    /// Records a rail write that went out. A drop ends any wait.
    pub(crate) fn note_voltage(&mut self, new_mv: i32, prev_mv: Option<i32>, now: Instant) {
        if is_raise(new_mv, prev_mv) {
            self.raise = Some((new_mv, now));
        } else {
            self.raise = None;
        }
    }

    /// True while a raise is in flight and has not been reached.
    pub(crate) fn waiting(&mut self, now: Instant, rail_mv: Option<i32>) -> bool {
        match self.raise {
            Some((target, at)) => {
                let reached = rail_mv.is_some_and(|r| r + RAIL_REACHED_SLACK_MV >= target);
                let timed_out = now.saturating_duration_since(at) >= RAIL_WAIT_TIMEOUT;
                if reached || timed_out {
                    self.raise = None;
                    false
                } else {
                    true
                }
            }
            None => false,
        }
    }

    /// Restarts the wait timer of a raise in flight (a stepped rail walk
    /// sends its next step; the timeout counts from the latest step).
    pub(crate) fn restart_wait(&mut self, now: Instant) {
        if let Some((target, _)) = self.raise {
            self.raise = Some((target, now));
        }
    }

    /// True if a raise is in flight (a rail read is worth doing).
    pub(crate) fn raise_in_flight(&self) -> bool {
        self.raise.is_some()
    }

    /// Returns the clock to send now, or holds it until the rail is up.
    pub(crate) fn gate_mode(
        &mut self,
        freq: [u32; 4],
        now: Instant,
        rail_mv: Option<i32>,
    ) -> Option<[u32; 4]> {
        if self.waiting(now, rail_mv) {
            self.pending = Some(freq);
            None
        } else {
            self.pending = None;
            Some(freq)
        }
    }

    /// The held clock, once the rail has reached its target or timed out.
    pub(crate) fn poll(&mut self, now: Instant, rail_mv: Option<i32>) -> Option<[u32; 4]> {
        self.pending?;
        if self.waiting(now, rail_mv) {
            None
        } else {
            self.pending.take()
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Drops a held clock (a later direct clock change supersedes it).
    pub(crate) fn cancel_pending(&mut self) {
        self.pending = None;
    }
}

/// Orders one batch of clock and rail commands: for a raise the rail goes
/// first, for a drop the clock goes first. Other commands keep their place
/// after the V/F pair. is_mode and volt_of classify the items.
pub(crate) fn order_vf<T>(
    cmds: Vec<T>,
    prev_mv: Option<i32>,
    is_mode: impl Fn(&T) -> bool,
    volt_of: impl Fn(&T) -> Option<i32>,
) -> Vec<T> {
    let raise = cmds
        .iter()
        .filter_map(&volt_of)
        .next_back()
        .is_some_and(|mv| is_raise(mv, prev_mv));
    let mut modes = Vec::new();
    let mut volts = Vec::new();
    let mut rest = Vec::new();
    for c in cmds {
        if is_mode(&c) {
            modes.push(c);
        } else if volt_of(&c).is_some() {
            volts.push(c);
        } else {
            rest.push(c);
        }
    }
    let mut out = Vec::new();
    if raise {
        out.extend(volts);
        out.extend(modes);
    } else {
        out.extend(modes);
        out.extend(volts);
    }
    out.extend(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_matches_grid() {
        assert_eq!(decode_dcdc_code(0x00), 3600);
        assert_eq!(decode_dcdc_code(0x0f), 3600 + 15 * 26);
        assert_eq!(decode_dcdc_code(0x84), 3600 - 4 * 26);
    }

    #[test]
    fn clock_waits_for_rail_raise() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3964, Some(3834), t0);
        assert_eq!(g.gate_mode([396, 402, 408, 414], t0, Some(3834)), None);
        assert!(g.has_pending());
        assert_eq!(g.poll(t0 + Duration::from_secs(1), Some(3886)), None);
        assert_eq!(
            g.poll(t0 + Duration::from_secs(2), Some(3964)),
            Some([396, 402, 408, 414])
        );
        assert!(!g.has_pending());
    }

    #[test]
    fn clock_released_after_timeout_without_readback() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3964, Some(3834), t0);
        assert_eq!(g.gate_mode([1, 2, 3, 4], t0, None), None);
        assert_eq!(g.poll(t0 + Duration::from_secs(9), None), None);
        assert_eq!(g.poll(t0 + RAIL_WAIT_TIMEOUT, None), Some([1, 2, 3, 4]));
    }

    #[test]
    fn drop_does_not_hold_clock() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3756, Some(3964), t0);
        assert_eq!(
            g.gate_mode([174, 180, 186, 192], t0, Some(3964)),
            Some([174, 180, 186, 192])
        );
    }

    #[test]
    fn order_raise_puts_rail_first_and_drop_puts_clock_first() {
        #[derive(Debug, PartialEq)]
        enum C {
            M,
            V(i32),
            F,
        }
        let is_m = |c: &C| matches!(c, C::M);
        let v = |c: &C| if let C::V(mv) = c { Some(*mv) } else { None };
        assert_eq!(
            order_vf(vec![C::M, C::V(3964), C::F], Some(3834), is_m, v),
            vec![C::V(3964), C::M, C::F]
        );
        assert_eq!(
            order_vf(vec![C::V(3756), C::M, C::F], Some(3964), is_m, v),
            vec![C::M, C::V(3756), C::F]
        );
    }
}

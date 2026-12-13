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

/// What the shim actually writes for a requested rail: it truncates the
/// offset from 3600 mV toward zero in 26 mV steps (nano3s_ipc_shim.c), so
/// 3900 lands on 3886 and 3500 on 3522. The readback is compared to this.
pub(crate) fn dcdc_applied_mv(target_mv: i32) -> i32 {
    let steps = ((target_mv - DCDC_VOL_REF_MV) / DCDC_STEP_MV).clamp(-0x7f, 0x7f);
    DCDC_VOL_REF_MV + steps * DCDC_STEP_MV
}

/// True if moving from prev to new is a rail raise. An unknown previous
/// rail is treated as a raise, so the clock waits.
pub(crate) fn is_raise(new_mv: i32, prev_mv: Option<i32>) -> bool {
    prev_mv.is_none_or(|p| new_mv > p)
}

/// True if the new clock is higher than the old one on any domain. An
/// unknown old clock counts as a raise.
pub(crate) fn is_clock_raise(new: &[u32; 4], old: Option<&[u32; 4]>) -> bool {
    old.is_none_or(|o| new.iter().zip(o.iter()).any(|(n, o)| n > o))
}

/// Result of [VfGate::poll].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GatePoll {
    /// Nothing held.
    Idle,
    /// A clock raise is held; the rail has not reached its target yet.
    Hold,
    /// The rail reached its target: send this clock now.
    Send([u32; 4]),
    /// The rail did not reach its target (timeout, or a later rail drop
    /// replaced the raise). The held clock is dropped and never sent; the
    /// chain stays on the clock it had.
    Abandon { clock: [u32; 4], reason: String },
}

/// Gate between rail raises and clock raises. A clock raise is only sent
/// once the DC-DC readback shows the rail at its target. It is never
/// released on a timeout: if the rail does not get there, the clock raise
/// is abandoned and reported.
#[derive(Debug, Default)]
pub(crate) struct VfGate {
    /// Applied rail target of the raise in flight, and when it last made
    /// progress (sent, or a stepped walk confirmed a step).
    raise: Option<(i32, Instant)>,
    pending: Option<[u32; 4]>,
    abandoned: Option<([u32; 4], String)>,
    fault: Option<String>,
}

impl VfGate {
    pub(crate) const fn new() -> Self {
        VfGate {
            raise: None,
            pending: None,
            abandoned: None,
            fault: None,
        }
    }

    /// Records a rail request. target_mv is the applied value expected on
    /// the readback. A drop ends any wait; a clock raise held for the old,
    /// higher target is abandoned (it was planned for a rail that is no
    /// longer coming).
    pub(crate) fn note_voltage(&mut self, target_mv: i32, prev_mv: Option<i32>, now: Instant) {
        if is_raise(target_mv, prev_mv) {
            self.raise = Some((target_mv, now));
        } else {
            if let (Some(clock), Some((t, _))) = (self.pending, self.raise)
                && target_mv < t
            {
                self.pending = None;
                self.abandoned = Some((
                    clock,
                    format!("rail lowered to {target_mv} mV while a clock raise waited for {t} mV"),
                ));
            }
            self.raise = None;
        }
    }

    /// A stepped walk made progress: restart the wait.
    pub(crate) fn restart_wait(&mut self, now: Instant) {
        if let Some((target, _)) = self.raise {
            self.raise = Some((target, now));
        }
    }

    /// Ends a raise that cannot complete (for example the rail does not
    /// move). A held clock is abandoned on the next poll.
    pub(crate) fn fail_raise(&mut self, reason: String) {
        if let Some(clock) = self.pending.take() {
            self.abandoned = Some((clock, reason.clone()));
        }
        self.raise = None;
        self.fault = Some(reason);
    }

    fn reached(&self, rail_mv: Option<i32>) -> bool {
        match self.raise {
            Some((target, _)) => rail_mv.is_some_and(|r| r + RAIL_REACHED_SLACK_MV >= target),
            None => true,
        }
    }

    /// True if a raise is in flight (a rail read is worth doing).
    pub(crate) fn raise_in_flight(&self) -> bool {
        self.raise.is_some()
    }

    /// Returns the clock to send now, or holds it. Clock drops (and the
    /// same clock) always go at once and replace any held raise; a clock
    /// raise waits while a rail raise is in flight and not yet reached.
    pub(crate) fn gate_mode(
        &mut self,
        freq: [u32; 4],
        old: Option<&[u32; 4]>,
        rail_mv: Option<i32>,
    ) -> Option<[u32; 4]> {
        if !is_clock_raise(&freq, old) {
            self.pending = None;
            return Some(freq);
        }
        if self.raise.is_some() && !self.reached(rail_mv) {
            self.pending = Some(freq);
            return None;
        }
        self.raise = None;
        self.pending = None;
        self.fault = None;
        Some(freq)
    }

    /// Checks a held clock against the rail readback.
    pub(crate) fn poll(&mut self, now: Instant, rail_mv: Option<i32>) -> GatePoll {
        if let Some((clock, reason)) = self.abandoned.take() {
            self.fault = Some(reason.clone());
            return GatePoll::Abandon { clock, reason };
        }
        let Some(clock) = self.pending else {
            return GatePoll::Idle;
        };
        if self.reached(rail_mv) {
            self.pending = None;
            self.raise = None;
            self.fault = None;
            return GatePoll::Send(clock);
        }
        let (target, at) = self.raise.expect("pending with no raise is reached");
        if now.saturating_duration_since(at) >= RAIL_WAIT_TIMEOUT {
            let reason = format!(
                "rail did not reach {target} mV within {}s (readback {rail_mv:?} mV); clock raise to {clock:?} not sent",
                RAIL_WAIT_TIMEOUT.as_secs()
            );
            self.pending = None;
            self.raise = None;
            self.fault = Some(reason.clone());
            return GatePoll::Abandon { clock, reason };
        }
        GatePoll::Hold
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some() || self.abandoned.is_some()
    }

    /// Held clock, if any.
    pub(crate) fn pending(&self) -> Option<[u32; 4]> {
        self.pending
    }

    /// Raise target in flight, if any.
    pub(crate) fn raise_target(&self) -> Option<i32> {
        self.raise.map(|(t, _)| t)
    }

    /// Last rail error (cleared by the next clock that goes out normally).
    pub(crate) fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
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

    const HI: [u32; 4] = [378, 398, 418, 438];
    const LO: [u32; 4] = [250, 270, 290, 310];

    #[test]
    fn decode_matches_grid() {
        assert_eq!(decode_dcdc_code(0x00), 3600);
        assert_eq!(decode_dcdc_code(0x0f), 3600 + 15 * 26);
        assert_eq!(decode_dcdc_code(0x84), 3600 - 4 * 26);
    }

    #[test]
    fn applied_matches_shim_truncation() {
        assert_eq!(dcdc_applied_mv(3900), 3886);
        assert_eq!(dcdc_applied_mv(3912), 3912);
        assert_eq!(dcdc_applied_mv(3500), 3522);
        assert_eq!(dcdc_applied_mv(3496), 3496);
    }

    #[test]
    fn clock_waits_for_rail_raise() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3522), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3522)), None);
        assert_eq!(g.poll(t0 + Duration::from_secs(1), Some(3600)), GatePoll::Hold);
        assert_eq!(g.poll(t0 + Duration::from_secs(2), Some(3886)), GatePoll::Send(HI));
        assert_eq!(g.poll(t0 + Duration::from_secs(3), Some(3886)), GatePoll::Idle);
    }

    /// Hardware failure on rc1: the rail never left 3496 mV. The clock
    /// must never be raised, on any number of polls, and the raise is
    /// reported once the wait runs out.
    #[test]
    fn stuck_rail_never_raises_the_clock() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3496), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3496)), None);
        let mut abandoned = 0;
        for s in 0..600 {
            match g.poll(t0 + Duration::from_millis(200 * s), Some(3496)) {
                GatePoll::Send(c) => panic!("clock {c:?} sent on a stuck rail"),
                GatePoll::Abandon { clock, .. } => {
                    assert_eq!(clock, HI);
                    abandoned += 1;
                }
                _ => {}
            }
        }
        assert_eq!(abandoned, 1);
        assert!(g.fault().is_some_and(|f| f.contains("did not reach")));
    }

    #[test]
    fn stuck_rail_without_readback_never_raises_the_clock() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3496), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), None), None);
        for s in 0..300 {
            assert!(!matches!(g.poll(t0 + Duration::from_secs(s), None), GatePoll::Send(_)));
        }
    }

    #[test]
    fn rail_drop_while_held_abandons_the_clock() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3522), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3522)), None);
        // A power-target or safety write lowers the rail before it arrives.
        g.note_voltage(3548, Some(3886), t0 + Duration::from_secs(1));
        assert!(matches!(
            g.poll(t0 + Duration::from_secs(2), Some(3548)),
            GatePoll::Abandon { clock, .. } if clock == HI
        ));
        assert_eq!(g.poll(t0 + Duration::from_secs(3), Some(3548)), GatePoll::Idle);
    }

    #[test]
    fn clock_drop_is_never_held() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3496), t0);
        assert_eq!(g.gate_mode(LO, Some(&HI), Some(3496)), Some(LO));
    }

    #[test]
    fn off_grid_target_counts_as_reached_on_the_applied_value() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(dcdc_applied_mv(3900), Some(3522), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3522)), None);
        assert_eq!(g.poll(t0 + Duration::from_secs(1), Some(3886)), GatePoll::Send(HI));
    }

    #[test]
    fn fail_raise_abandons_held_clock() {
        let t0 = Instant::now();
        let mut g = VfGate::new();
        g.note_voltage(3886, Some(3496), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3496)), None);
        g.fail_raise("rail did not move".into());
        assert!(matches!(g.poll(t0, Some(3496)), GatePoll::Abandon { .. }));
    }

    /// The rc2 stepped walk with a rail that never moves: the stepper keeps
    /// asking, the readback stays at 3496, and the clock is never sent.
    #[test]
    fn stepped_walk_on_stuck_rail_never_raises_the_clock() {
        use crate::board::nano3s_canaan::{RAIL_STEP_INTERVAL, RailStepper};
        let t0 = Instant::now();
        let mut g = VfGate::new();
        let mut r = RailStepper::new(3496);
        r.request(3886);
        g.note_voltage(r.target(), Some(r.current()), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3496)), None);
        let mut now = t0;
        for _ in 0..200 {
            now += RAIL_STEP_INTERVAL / 5;
            // Steps go out but the readback never confirms one, so the
            // gate's wait is never restarted by progress.
            let _ = r.poll(now);
            if r.inflight_timed_out(now, Duration::from_secs(10)) {
                g.fail_raise("rail did not move".into());
            }
            assert!(!matches!(g.poll(now, Some(3496)), GatePoll::Send(_)));
        }
    }

    #[test]
    fn stepped_walk_that_moves_releases_the_clock_at_the_end() {
        use crate::board::nano3s_canaan::{RAIL_STEP_INTERVAL, RailStepper};
        let t0 = Instant::now();
        let mut g = VfGate::new();
        let mut r = RailStepper::new(3496);
        r.request(3886);
        g.note_voltage(r.target(), Some(r.current()), t0);
        assert_eq!(g.gate_mode(HI, Some(&LO), Some(3496)), None);
        let mut now = t0;
        let mut rail = 3496;
        let mut sent = None;
        for _ in 0..100 {
            now += RAIL_STEP_INTERVAL;
            if let Some(mv) = r.inflight() {
                rail = mv;
                r.confirm(mv, now);
                g.restart_wait(now);
            }
            let _ = r.poll(now);
            match g.poll(now, Some(rail)) {
                GatePoll::Send(c) => {
                    sent = Some(c);
                    break;
                }
                GatePoll::Abandon { reason, .. } => panic!("{reason}"),
                _ => assert!(rail < r.target(), "clock held after the rail arrived"),
            }
        }
        assert_eq!(sent, Some(HI));
        assert_eq!(rail, r.target());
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

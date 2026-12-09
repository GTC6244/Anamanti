//! Mic off in the dark (issue #206 follow-up): the display can ask the engine to stop
//! capturing altogether while its screen is dark for the night ("In the dark: turn
//! screen and mic off"). Unlike the wake-word switch, which only skips inference, this
//! closes the microphone: the Android `AudioRecord` session is released (or the cpal
//! stream paused) until the display asks for it again.
//!
//! The decision and what the loop does with it are a small state machine over a
//! [`Capture`] seam, so both can be unit-tested off-device. The engine only pauses
//! while it is idle: a turn in flight, a touch-to-talk request it is about to serve, or
//! someone recording / testing a wake word keeps the mic open even if the display still
//! asks for it closed. A pause or resume that fails is retried after [`RETRY`] instead
//! of on every loop pass, and only a successful pause counts as paused. After
//! [`MAX_RESUME_FAILURES`] failed reopens in a row the engine gives up
//! ([`Step::GaveUp`]): the loop reports an error and stops, so the display restarts the
//! engine (which opens the mic afresh) instead of running on with a dead mic it thinks
//! is open.

use std::time::{Duration, Instant};

use anyhow::Result;

/// How long to wait before trying again after a failed pause or resume.
pub(crate) const RETRY: Duration = Duration::from_secs(1);

/// Failed reopens in a row before the engine gives up and asks for a restart.
pub(crate) const MAX_RESUME_FAILURES: u32 = 3;

/// What the engine loop should do with capture on this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureAction {
    /// Leave capture as it is.
    Keep,
    /// Close the mic.
    Pause,
    /// Reopen the mic.
    Resume,
}

/// The capture the engine can close and reopen: the Android `AudioRecord` or the cpal
/// stream in production, a fake in tests.
pub(crate) trait Capture {
    /// Close the mic.
    fn pause(&mut self) -> Result<()>;
    /// Reopen the mic. Returns the rate the reopened capture reports, if it has a new
    /// one (`AudioRecord`); `None` keeps the current rate (cpal).
    fn resume(&mut self) -> Result<Option<u32>>;
}

/// What happened to capture on this pass, for the loop to log and act on.
#[derive(Debug)]
pub(crate) enum Step {
    /// Nothing to do.
    Keep,
    /// The mic is closed.
    Paused,
    /// Closing the mic failed; it stays open and the pause is retried later.
    PauseFailed(anyhow::Error),
    /// The mic is open again. The loop resets the detector (and the resampler, if the
    /// capture reports a new `rate`).
    Resumed { rate: Option<u32> },
    /// Reopening the mic failed; retried later.
    ResumeFailed(anyhow::Error),
    /// Reopening failed [`MAX_RESUME_FAILURES`] times in a row: report it and stop.
    GaveUp(anyhow::Error),
}

/// Tracks whether the engine has closed the mic for the dark.
#[derive(Debug, Default)]
pub(crate) struct MicPause {
    paused: bool,
    /// After a failed pause or resume, the earliest time to try again.
    retry_at: Option<Instant>,
    /// Failed reopens since the last successful one.
    resume_failures: u32,
}

impl MicPause {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// What to do now, given whether the display asks for the mic off (`requested`) and
    /// whether the engine needs the mic regardless (`busy`: a turn, a pending touch, a
    /// wake-word practice).
    pub(crate) fn decide(&self, requested: bool, busy: bool, now: Instant) -> CaptureAction {
        let want_paused = requested && !busy;
        let due = self.retry_at.is_none_or(|at| now >= at);
        match (self.paused, want_paused) {
            (false, true) if due => CaptureAction::Pause,
            (true, false) if due => CaptureAction::Resume,
            _ => CaptureAction::Keep,
        }
    }

    /// Decide, then close or reopen `capture` and record how it went.
    pub(crate) fn step(
        &mut self,
        requested: bool,
        busy: bool,
        now: Instant,
        capture: &mut impl Capture,
    ) -> Step {
        match self.decide(requested, busy, now) {
            CaptureAction::Keep => Step::Keep,
            CaptureAction::Pause => match capture.pause() {
                Ok(()) => {
                    self.paused = true;
                    self.retry_at = None;
                    Step::Paused
                }
                Err(e) => {
                    self.retry_at = Some(now + RETRY);
                    Step::PauseFailed(e)
                }
            },
            CaptureAction::Resume => match capture.resume() {
                Ok(rate) => {
                    self.paused = false;
                    self.retry_at = None;
                    self.resume_failures = 0;
                    Step::Resumed { rate }
                }
                Err(e) => {
                    self.resume_failures += 1;
                    self.retry_at = Some(now + RETRY);
                    if self.resume_failures >= MAX_RESUME_FAILURES {
                        Step::GaveUp(e)
                    } else {
                        Step::ResumeFailed(e)
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    /// A capture whose pause/resume results are scripted, counting the calls.
    #[derive(Default)]
    struct FakeCapture {
        fail_pause: bool,
        fail_resume: bool,
        rate: Option<u32>,
        pauses: u32,
        resumes: u32,
    }

    impl Capture for FakeCapture {
        fn pause(&mut self) -> Result<()> {
            self.pauses += 1;
            if self.fail_pause {
                return Err(anyhow!("pause failed"));
            }
            Ok(())
        }

        fn resume(&mut self) -> Result<Option<u32>> {
            self.resumes += 1;
            if self.fail_resume {
                return Err(anyhow!("resume failed"));
            }
            Ok(self.rate)
        }
    }

    /// A [`MicPause`] that has closed the mic.
    fn paused(cap: &mut FakeCapture, now: Instant) -> MicPause {
        let mut p = MicPause::new();
        assert!(matches!(p.step(true, false, now, cap), Step::Paused));
        p
    }

    #[test]
    fn an_idle_engine_closes_the_mic_when_asked() {
        let p = MicPause::new();
        let now = Instant::now();
        assert_eq!(p.decide(false, false, now), CaptureAction::Keep);
        assert_eq!(p.decide(true, false, now), CaptureAction::Pause);
    }

    #[test]
    fn a_busy_engine_keeps_the_mic_open() {
        let p = MicPause::new();
        assert_eq!(p.decide(true, true, Instant::now()), CaptureAction::Keep);
    }

    #[test]
    fn a_closed_mic_reopens_when_the_display_asks_or_the_engine_needs_it() {
        let mut cap = FakeCapture::default();
        let now = Instant::now();
        let mut p = paused(&mut cap, now);
        assert!(matches!(p.step(true, false, now, &mut cap), Step::Keep));
        // The touch: the display asks for the mic back.
        assert_eq!(p.decide(false, false, now), CaptureAction::Resume);
        // A touch-to-talk request (or a turn) the engine serves while still asked to
        // stay closed.
        assert_eq!(p.decide(true, true, now), CaptureAction::Resume);
        assert!(matches!(
            p.step(true, true, now, &mut cap),
            Step::Resumed { rate: None }
        ));
        assert!(matches!(p.step(false, false, now, &mut cap), Step::Keep));
        assert_eq!((cap.pauses, cap.resumes), (1, 1));
    }

    #[test]
    fn a_reopened_audiorecord_reports_its_rate() {
        let mut cap = FakeCapture {
            rate: Some(16_000),
            ..FakeCapture::default()
        };
        let now = Instant::now();
        let mut p = paused(&mut cap, now);
        assert!(matches!(
            p.step(false, false, now, &mut cap),
            Step::Resumed { rate: Some(16_000) }
        ));
    }

    #[test]
    fn a_failed_pause_leaves_the_mic_open_and_is_retried_later() {
        let mut cap = FakeCapture {
            fail_pause: true,
            ..FakeCapture::default()
        };
        let now = Instant::now();
        let mut p = MicPause::new();
        assert!(matches!(
            p.step(true, false, now, &mut cap),
            Step::PauseFailed(_)
        ));
        // Not paused: nothing to reopen, and no retry on every pass.
        assert!(matches!(p.step(false, false, now, &mut cap), Step::Keep));
        assert!(matches!(p.step(true, false, now, &mut cap), Step::Keep));
        assert_eq!(cap.pauses, 1);
        cap.fail_pause = false;
        assert!(matches!(
            p.step(true, false, now + RETRY, &mut cap),
            Step::Paused
        ));
    }

    #[test]
    fn a_failed_resume_is_retried_after_a_pause() {
        let mut cap = FakeCapture::default();
        let now = Instant::now();
        let mut p = paused(&mut cap, now);
        cap.fail_resume = true;
        assert!(matches!(
            p.step(false, false, now, &mut cap),
            Step::ResumeFailed(_)
        ));
        assert!(matches!(p.step(false, false, now, &mut cap), Step::Keep));
        cap.fail_resume = false;
        assert!(matches!(
            p.step(false, false, now + RETRY, &mut cap),
            Step::Resumed { .. }
        ));
        // Closing again works at once.
        assert!(matches!(
            p.step(true, false, now + RETRY, &mut cap),
            Step::Paused
        ));
    }

    #[test]
    fn repeated_failed_reopens_give_up() {
        let mut cap = FakeCapture::default();
        let mut now = Instant::now();
        let mut p = paused(&mut cap, now);
        cap.fail_resume = true;
        for _ in 1..MAX_RESUME_FAILURES {
            assert!(matches!(
                p.step(false, false, now, &mut cap),
                Step::ResumeFailed(_)
            ));
            now += RETRY;
        }
        assert!(matches!(
            p.step(false, false, now, &mut cap),
            Step::GaveUp(_)
        ));
        assert_eq!(cap.resumes, MAX_RESUME_FAILURES);
    }

    #[test]
    fn a_successful_reopen_resets_the_failure_count() {
        let mut cap = FakeCapture::default();
        let mut now = Instant::now();
        let mut p = paused(&mut cap, now);
        for _ in 0..3 {
            cap.fail_resume = true;
            for _ in 1..MAX_RESUME_FAILURES {
                assert!(matches!(
                    p.step(false, false, now, &mut cap),
                    Step::ResumeFailed(_)
                ));
                now += RETRY;
            }
            cap.fail_resume = false;
            assert!(matches!(
                p.step(false, false, now, &mut cap),
                Step::Resumed { .. }
            ));
            assert!(matches!(p.step(true, false, now, &mut cap), Step::Paused));
        }
    }
}

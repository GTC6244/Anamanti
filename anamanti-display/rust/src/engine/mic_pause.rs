//! Mic off in the dark (issue #206 follow-up): the display can ask the engine to stop
//! capturing altogether while its screen is dark for the night ("In the dark: turn
//! screen and mic off"). Unlike the wake-word switch, which only skips inference, this
//! closes the microphone: the Android `AudioRecord` session is released (or the cpal
//! stream paused) until the display asks for it again.
//!
//! The decision is a small pure state machine so it can be unit-tested off-device. The
//! engine only pauses while it is idle: a turn in flight, a touch-to-talk request it is
//! about to serve, or someone recording / testing a wake word keeps the mic open even
//! if the display still asks for it closed. A resume that fails is retried after
//! [`RESUME_RETRY`] instead of on every loop pass.

use std::time::{Duration, Instant};

/// How long to wait before trying to reopen the mic after a failed resume.
pub(crate) const RESUME_RETRY: Duration = Duration::from_secs(1);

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

/// Tracks whether the engine has closed the mic for the dark.
#[derive(Debug, Default)]
pub(crate) struct MicPause {
    paused: bool,
    /// After a failed resume, the earliest time to try again.
    retry_at: Option<Instant>,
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
        match (self.paused, want_paused) {
            (false, true) => CaptureAction::Pause,
            (true, false) if self.retry_at.is_none_or(|at| now >= at) => {
                CaptureAction::Resume
            }
            _ => CaptureAction::Keep,
        }
    }

    /// The mic was closed.
    pub(crate) fn paused(&mut self) {
        self.paused = true;
        self.retry_at = None;
    }

    /// The mic was reopened.
    pub(crate) fn resumed(&mut self) {
        self.paused = false;
        self.retry_at = None;
    }

    /// Reopening the mic failed; try again after [`RESUME_RETRY`].
    pub(crate) fn resume_failed(&mut self, now: Instant) {
        self.retry_at = Some(now + RESUME_RETRY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut p = MicPause::new();
        let now = Instant::now();
        p.paused();
        assert_eq!(p.decide(true, false, now), CaptureAction::Keep);
        // The touch: the display asks for the mic back.
        assert_eq!(p.decide(false, false, now), CaptureAction::Resume);
        // A touch-to-talk request (or a turn) the engine serves while still asked to
        // stay closed.
        assert_eq!(p.decide(true, true, now), CaptureAction::Resume);
        p.resumed();
        assert_eq!(p.decide(false, false, now), CaptureAction::Keep);
    }

    #[test]
    fn a_failed_resume_is_retried_after_a_pause() {
        let mut p = MicPause::new();
        let now = Instant::now();
        p.paused();
        p.resume_failed(now);
        assert_eq!(p.decide(false, false, now), CaptureAction::Keep);
        assert_eq!(
            p.decide(false, false, now + RESUME_RETRY),
            CaptureAction::Resume
        );
        // Closing again clears the retry.
        p.resumed();
        assert_eq!(p.decide(true, false, now), CaptureAction::Pause);
        p.paused();
        assert_eq!(p.decide(false, false, now), CaptureAction::Resume);
    }
}

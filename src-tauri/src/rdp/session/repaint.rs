//! Asking the host to draw the whole picture again (spec rdp-h264-zero-copy,
//! task 3.8; requirements 5.2, 5.3; design "Error Handling"): pixels the
//! graphics tap held on the GPU and could not pay back into the session's
//! image (a read-back failed, the renderer is gone, pixels only the store
//! had) are lost from it. The session asks the host through the existing
//! resume path ([`crate::rdp::idle_preview::Repaint`]), at most once for any
//! number of reports that arrive together, and never more often than a
//! hostile or stuck host could turn into a flood of requests. The last
//! request is kept back for leaving the GPU ([`Cause`]).

use std::time::Duration;

use tokio::time::Instant;

/// The most requests one connection makes. A connection leaves the GPU once
/// and then holds nothing, so an ordinary one asks once or twice; the rest
/// covers orphans given up while it stays on the GPU. Of these, reports made
/// while the tap is on the GPU use at most [`REPAINT_REQUESTS_ON_GPU`]: the
/// last is kept for leaving it, so that whatever happened before, the pixels
/// the leaving could not pay back are asked for.
pub(super) const MAX_REPAINT_REQUESTS: u32 = 8;

/// The most requests reports made while the tap is on the GPU use
/// ([`Cause::OnGpu`]): all but the one kept for leaving the GPU, which
/// happens at most once per connection.
pub(super) const REPAINT_REQUESTS_ON_GPU: u32 = MAX_REPAINT_REQUESTS - 1;

/// The least time between two requests; reports within it wait for the next
/// request.
pub(super) const REPAINT_SPACING: Duration = Duration::from_secs(1);

/// Where the tap was when it made the reports: it decides how many requests
/// they may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The tap holds pictures on the GPU (orphans given up, read-backs that
    /// failed): at most [`REPAINT_REQUESTS_ON_GPU`] requests.
    OnGpu,
    /// The tap left the GPU, which it does once per connection: what it could
    /// not pay back, and what it reports from then on. These may use the
    /// last of [`MAX_REPAINT_REQUESTS`], which on-GPU reports never use.
    LeftGpu,
}

impl Cause {
    /// The most requests made by the time a request for reports of this
    /// cause is made, those of the other cause included.
    const fn budget(self) -> u32 {
        match self {
            Self::OnGpu => REPAINT_REQUESTS_ON_GPU,
            Self::LeftGpu => MAX_REPAINT_REQUESTS,
        }
    }
}

/// The requests of one connection.
#[derive(Debug, Default)]
pub(super) struct Repaints {
    asked: u32,
    last: Option<Instant>,
    waiting: Waiting,
    told: Told,
}

/// Whether reports wait for a request, and for which [`Cause`]: reports
/// that arrive together make one request, made for leaving the GPU if any
/// of them was.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    #[default]
    No,
    Yes(Cause),
}

/// What the session was told it cannot have: each is said once.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Told {
    /// On-GPU reports used [`REPAINT_REQUESTS_ON_GPU`].
    on_gpu_exhausted: Said,
    /// Reports used [`MAX_REPAINT_REQUESTS`].
    exhausted: Said,
    unanswerable: Said,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Said {
    #[default]
    Not,
    Once,
}

/// What to do about the reports that wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    /// Nothing waits, or a request was made within [`REPAINT_SPACING`].
    Nothing,
    /// Ask the host now; counted as made.
    Ask,
    /// The requests reports of this cause may use were made: these
    /// reports, and all later ones of the cause, go unanswered. Given once
    /// per cause. For [`Cause::OnGpu`] that is [`REPAINT_REQUESTS_ON_GPU`],
    /// one more is kept for leaving the GPU; for [`Cause::LeftGpu`] it is
    /// [`MAX_REPAINT_REQUESTS`].
    Exhausted(Cause),
}

impl Repaints {
    /// Notes the reports of one take of the tap, made for `cause`; none
    /// notes nothing. Reports for leaving the GPU are not made on-GPU ones
    /// by reports noted after them.
    pub(super) fn note(&mut self, reports: usize, cause: Cause) {
        if reports == 0 {
            return;
        }
        self.waiting = match self.waiting {
            Waiting::Yes(Cause::LeftGpu) => Waiting::Yes(Cause::LeftGpu),
            Waiting::No | Waiting::Yes(Cause::OnGpu) => Waiting::Yes(cause),
        };
    }

    /// Whether to ask the host at `now` for the reports that wait: once
    /// for all of them, no sooner than [`REPAINT_SPACING`] after the last
    /// request, at most [`MAX_REPAINT_REQUESTS`] times, of which on-GPU
    /// reports use at most [`REPAINT_REQUESTS_ON_GPU`].
    pub(super) fn due(&mut self, now: Instant) -> Due {
        let Waiting::Yes(cause) = self.waiting else {
            return Due::Nothing;
        };
        if self.asked >= cause.budget() {
            self.waiting = Waiting::No;
            let told = match cause {
                Cause::OnGpu => &mut self.told.on_gpu_exhausted,
                Cause::LeftGpu => &mut self.told.exhausted,
            };
            return match std::mem::replace(told, Said::Once) {
                Said::Not => Due::Exhausted(cause),
                Said::Once => Due::Nothing,
            };
        }
        let spaced = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= REPAINT_SPACING);
        if !spaced {
            return Due::Nothing;
        }
        self.waiting = Waiting::No;
        self.asked += 1;
        self.last = Some(now);
        Due::Ask
    }

    /// The reports that wait need no request of their own: the display's
    /// resume repaints everything.
    pub(super) fn settled(&mut self) {
        self.waiting = Waiting::No;
    }

    /// The reports that wait cannot be answered: the host cannot be asked.
    /// True the first time reports meet this, so that it is said once.
    pub(super) fn unanswerable(&mut self) -> bool {
        let waited = std::mem::replace(&mut self.waiting, Waiting::No) != Waiting::No;
        waited && std::mem::replace(&mut self.told.unanswerable, Said::Once) == Said::Not
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes `count` requests for reports of `cause`, each one spacing after
    /// `now`, which ends at the last.
    fn ask(repaints: &mut Repaints, now: &mut Instant, count: u32, cause: Cause) {
        for n in 0..count {
            *now += REPAINT_SPACING;
            repaints.note(1, cause);
            assert_eq!(repaints.due(*now), Due::Ask, "request {n} of {count}");
        }
    }

    // One request for any number of reports that arrive together, none for
    // none; reports within the spacing wait for the next request; after the
    // requests on-GPU reports may use, they go unanswered, once said.
    #[test]
    fn the_host_is_asked_once_per_batch_spaced_and_bounded() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        repaints.note(0, Cause::OnGpu);
        assert_eq!(repaints.due(start), Due::Nothing, "nothing reported");
        repaints.note(3, Cause::OnGpu);
        assert_eq!(repaints.due(start), Due::Ask);
        assert_eq!(repaints.due(start), Due::Nothing, "asked for this batch");

        repaints.note(1, Cause::OnGpu);
        let soon = start + REPAINT_SPACING / 2;
        assert_eq!(repaints.due(soon), Due::Nothing, "within the spacing");
        repaints.note(2, Cause::OnGpu);
        assert_eq!(repaints.due(soon), Due::Nothing);
        let later = start + REPAINT_SPACING;
        assert_eq!(repaints.due(later), Due::Ask, "both batches, one request");
        assert_eq!(repaints.due(later + REPAINT_SPACING), Due::Nothing);

        let mut now = later;
        ask(
            &mut repaints,
            &mut now,
            REPAINT_REQUESTS_ON_GPU - 2,
            Cause::OnGpu,
        );
        now += REPAINT_SPACING;
        repaints.note(1, Cause::OnGpu);
        assert_eq!(repaints.due(now), Due::Exhausted(Cause::OnGpu));
        assert_eq!(repaints.due(now), Due::Nothing);
        repaints.note(1, Cause::OnGpu);
        assert_eq!(
            repaints.due(now + REPAINT_SPACING),
            Due::Nothing,
            "said once, unanswered from then on"
        );
    }

    // Reports made on the GPU use at most seven requests; the eighth is
    // kept for leaving the GPU, spaced as any other, and nothing asks past
    // it.
    #[test]
    fn the_last_request_is_kept_for_leaving_the_gpu() {
        assert_eq!(REPAINT_REQUESTS_ON_GPU, 7);
        assert_eq!(MAX_REPAINT_REQUESTS, 8);
        let mut now = Instant::now();
        let mut repaints = Repaints::default();
        ask(
            &mut repaints,
            &mut now,
            REPAINT_REQUESTS_ON_GPU,
            Cause::OnGpu,
        );
        repaints.note(1, Cause::OnGpu);
        assert_eq!(
            repaints.due(now + REPAINT_SPACING),
            Due::Exhausted(Cause::OnGpu),
            "the eighth is not for on-GPU reports"
        );

        repaints.note(1, Cause::LeftGpu);
        let soon = now + REPAINT_SPACING / 2;
        assert_eq!(repaints.due(soon), Due::Nothing, "within the spacing");
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Ask, "the eighth, for leaving");

        repaints.note(1, Cause::LeftGpu);
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Exhausted(Cause::LeftGpu));
        assert_eq!(repaints.due(now), Due::Nothing);
        for cause in [Cause::OnGpu, Cause::LeftGpu] {
            now += REPAINT_SPACING;
            repaints.note(1, cause);
            assert_eq!(repaints.due(now), Due::Nothing, "{cause:?}: said once");
        }
    }

    // On-GPU reports cannot spend the kept request whatever the order: ones
    // waiting when the tap leaves join the request for leaving, and ones
    // noted after leaving do not make it an on-GPU one again.
    #[test]
    fn on_gpu_reports_never_spend_the_kept_request() {
        let mut now = Instant::now();
        let mut repaints = Repaints::default();
        ask(
            &mut repaints,
            &mut now,
            REPAINT_REQUESTS_ON_GPU - 1,
            Cause::OnGpu,
        );
        // The seventh waits for its spacing while the tap leaves.
        repaints.note(1, Cause::OnGpu);
        repaints.note(2, Cause::LeftGpu);
        repaints.note(1, Cause::OnGpu);
        assert_eq!(repaints.due(now), Due::Nothing, "within the spacing");
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Ask, "one request for all three");
        // The eighth is left: later on-GPU reports cannot have it.
        repaints.note(1, Cause::OnGpu);
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Exhausted(Cause::OnGpu));
        repaints.note(1, Cause::LeftGpu);
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Ask, "the eighth");
        repaints.note(1, Cause::LeftGpu);
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Exhausted(Cause::LeftGpu));
    }

    // A connection that leaves the GPU early may use all eight requests for
    // what it reports from then on, and none past them.
    #[test]
    fn reports_after_leaving_use_at_most_all_requests() {
        let mut now = Instant::now();
        let mut repaints = Repaints::default();
        ask(&mut repaints, &mut now, 2, Cause::OnGpu);
        ask(
            &mut repaints,
            &mut now,
            MAX_REPAINT_REQUESTS - 2,
            Cause::LeftGpu,
        );
        repaints.note(1, Cause::LeftGpu);
        now += REPAINT_SPACING;
        assert_eq!(repaints.due(now), Due::Exhausted(Cause::LeftGpu));
        repaints.note(1, Cause::OnGpu);
        now += REPAINT_SPACING;
        assert_eq!(
            repaints.due(now),
            Due::Exhausted(Cause::OnGpu),
            "nothing past eight"
        );
    }

    // Reports settled otherwise (the resume repaints, or the host cannot be
    // asked) make no request.
    #[test]
    fn settled_reports_make_no_request() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        repaints.note(1, Cause::LeftGpu);
        repaints.settled();
        assert_eq!(repaints.due(start), Due::Nothing);
        repaints.note(1, Cause::OnGpu);
        assert_eq!(repaints.due(start), Due::Ask, "a later batch asks");
    }

    // Reports a host cannot be asked about are said once, and ask nothing.
    #[test]
    fn unanswerable_reports_are_said_once() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        assert!(!repaints.unanswerable(), "nothing waits");
        repaints.note(2, Cause::OnGpu);
        assert!(repaints.unanswerable());
        assert_eq!(repaints.due(start), Due::Nothing);
        repaints.note(1, Cause::LeftGpu);
        assert!(!repaints.unanswerable(), "said already");
        assert_eq!(repaints.due(start), Due::Nothing);
    }
}

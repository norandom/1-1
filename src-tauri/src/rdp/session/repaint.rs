//! Asking the host to draw the whole picture again (spec rdp-h264-zero-copy,
//! task 3.8; requirements 5.2, 5.3; design "Error Handling"): pixels the
//! graphics tap held on the GPU and could not pay back into the session's
//! image (a read-back failed, the renderer is gone, pixels only the store
//! had) are lost from it. The session asks the host through the existing
//! resume path ([`crate::rdp::idle_preview::Repaint`]), at most once for any
//! number of reports that arrive together, and never more often than a
//! hostile or stuck host could turn into a flood of requests.

use std::time::Duration;

use tokio::time::Instant;

/// The most requests one connection makes. A connection leaves the GPU once
/// and then holds nothing, so an ordinary one asks once or twice; the rest
/// covers orphans given up while it stays on the GPU.
pub(super) const MAX_REPAINT_REQUESTS: u32 = 8;

/// The least time between two requests; reports within it wait for the next
/// request.
pub(super) const REPAINT_SPACING: Duration = Duration::from_secs(1);

/// The requests of one connection.
#[derive(Debug, Default)]
pub(super) struct Repaints {
    asked: u32,
    last: Option<Instant>,
    waiting: Waiting,
    told: Told,
}

/// Whether reports wait for a request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    #[default]
    No,
    Yes,
}

/// What the session was told it cannot have: each is said once.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Told {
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
    /// [`MAX_REPAINT_REQUESTS`] were made: these reports, and all later
    /// ones, go unanswered. Given once.
    Exhausted,
}

impl Repaints {
    /// Notes the reports of one take of the tap; none notes nothing.
    pub(super) fn note(&mut self, reports: usize) {
        if reports > 0 {
            self.waiting = Waiting::Yes;
        }
    }

    /// Whether to ask the host at `now` for the reports that wait: once
    /// for all of them, no sooner than [`REPAINT_SPACING`] after the last
    /// request, at most [`MAX_REPAINT_REQUESTS`] times.
    pub(super) fn due(&mut self, now: Instant) -> Due {
        if self.waiting == Waiting::No {
            return Due::Nothing;
        }
        if self.asked >= MAX_REPAINT_REQUESTS {
            self.waiting = Waiting::No;
            return match std::mem::replace(&mut self.told.exhausted, Said::Once) {
                Said::Not => Due::Exhausted,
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
        let waited = std::mem::replace(&mut self.waiting, Waiting::No) == Waiting::Yes;
        waited && std::mem::replace(&mut self.told.unanswerable, Said::Once) == Said::Not
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One request for any number of reports that arrive together, none for
    // none; reports within the spacing wait for the next request; after the
    // most requests a connection makes, reports go unanswered, once said.
    #[test]
    fn the_host_is_asked_once_per_batch_spaced_and_bounded() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        repaints.note(0);
        assert_eq!(repaints.due(start), Due::Nothing, "nothing reported");
        repaints.note(3);
        assert_eq!(repaints.due(start), Due::Ask);
        assert_eq!(repaints.due(start), Due::Nothing, "asked for this batch");

        repaints.note(1);
        let soon = start + REPAINT_SPACING / 2;
        assert_eq!(repaints.due(soon), Due::Nothing, "within the spacing");
        repaints.note(2);
        assert_eq!(repaints.due(soon), Due::Nothing);
        let later = start + REPAINT_SPACING;
        assert_eq!(repaints.due(later), Due::Ask, "both batches, one request");
        assert_eq!(repaints.due(later + REPAINT_SPACING), Due::Nothing);

        let mut now = later;
        for _ in 2..MAX_REPAINT_REQUESTS {
            now += REPAINT_SPACING;
            repaints.note(1);
            assert_eq!(repaints.due(now), Due::Ask);
        }
        now += REPAINT_SPACING;
        repaints.note(1);
        assert_eq!(repaints.due(now), Due::Exhausted);
        assert_eq!(repaints.due(now), Due::Nothing);
        repaints.note(1);
        assert_eq!(
            repaints.due(now + REPAINT_SPACING),
            Due::Nothing,
            "said once, unanswered from then on"
        );
    }

    // Reports settled otherwise (the resume repaints, or the host cannot be
    // asked) make no request.
    #[test]
    fn settled_reports_make_no_request() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        repaints.note(1);
        repaints.settled();
        assert_eq!(repaints.due(start), Due::Nothing);
        repaints.note(1);
        assert_eq!(repaints.due(start), Due::Ask, "a later batch asks");
    }

    // Reports a host cannot be asked about are said once, and ask nothing.
    #[test]
    fn unanswerable_reports_are_said_once() {
        let start = Instant::now();
        let mut repaints = Repaints::default();
        assert!(!repaints.unanswerable(), "nothing waits");
        repaints.note(2);
        assert!(repaints.unanswerable());
        assert_eq!(repaints.due(start), Due::Nothing);
        repaints.note(1);
        assert!(!repaints.unanswerable(), "said already");
        assert_eq!(repaints.due(start), Due::Nothing);
    }
}

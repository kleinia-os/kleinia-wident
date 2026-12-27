// SPDX-License-Identifier: Apache-2.0
//! The publishing state machine of one lane.
//!
//! A lane is one published conclusion about a subject: its CPU need, its IO
//! need, its page-cache need or its scenario. Every re-evaluation proposes a
//! value for each lane, and the lane decides when a proposal replaces the
//! published value, so that an input hovering around a threshold does not
//! make the conclusion flap:
//!
//! * A proposal equal to the published value discards whatever candidate is
//!   pending; only the rule recorded as the source follows the proposal.
//! * A proposal takes effect at once when it comes from a name rule or from
//!   the workload a desktop entry declares for itself, when the lane has no
//!   published value yet (the first conclusion after warm-up), or when it is
//!   more urgent than the published value.
//! * Every other proposal — less urgent, or lateral, including the absence
//!   of evidence — has to be proposed unchanged for a wait before it is
//!   published. The wait is the quiet period, or the rest of the cooldown,
//!   whichever is longer, counted from the moment the candidate first
//!   appears, and it does not shrink while the candidate waits. A different
//!   proposal restarts the wait, which is why an input that alternates
//!   around a threshold never gets published.
//!
//! Urgency is defined per value type by [`Urgency`]. The absence of a value
//! is below every value, so recovering evidence is always an upgrade.
//!
//! Time is the microsecond value the caller passes in; the lane never reads
//! a clock, which is what lets the tests drive it with a simulated one.

use wident_model::{CpuNeed, EvidenceKind, IoNeed, MemNeed};

/// How much more urgent one value of a lane is than another.
pub trait Urgency: PartialEq {
    /// Position in the urgency order; a larger number is more urgent.
    fn urgency(&self) -> usize;
}

impl Urgency for CpuNeed {
    fn urgency(&self) -> usize {
        self.rank()
    }
}

impl Urgency for IoNeed {
    fn urgency(&self) -> usize {
        self.rank()
    }
}

impl Urgency for MemNeed {
    fn urgency(&self) -> usize {
        self.rank()
    }
}

/// Scenario names are lateral to each other: only the step from no scenario
/// to one is an upgrade.
impl Urgency for String {
    fn urgency(&self) -> usize {
        0
    }
}

/// Where a value comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    /// Layer of the rule set.
    pub kind: EvidenceKind,
    /// `<pack id>/<rule id>` of the rule, or `desktop/<desktop id>` for the
    /// workload a desktop entry declares.
    pub reference: String,
    /// Confidence the rule declared.
    pub confidence: f64,
}

/// The value one re-evaluation proposes for a lane.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal<T> {
    /// The proposed value.
    pub value: T,
    /// The rule behind it.
    pub origin: Origin,
    /// Whether the proposal takes effect without a wait.
    pub immediate: bool,
}

/// A published value, since when it is published, and the rule behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct Published<T> {
    /// The value.
    pub value: T,
    /// When it was published, in microseconds.
    pub since: u64,
    /// The rule that produced it.
    pub origin: Origin,
}

/// The two durations that hold a less urgent or lateral proposal back, in
/// microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// How long such a proposal must be proposed unchanged before it is
    /// published.
    pub quiet_us: u64,
    /// How long a published value stays before such a proposal may replace
    /// it.
    pub cooldown_us: u64,
}

/// One lane of a subject.
///
/// A lane without a published value is `unknown`: nothing was concluded yet,
/// or the evidence went away and the absence has been published.
#[derive(Debug, Clone, PartialEq)]
pub struct Lane<T> {
    published: Option<Published<T>>,
    pending: Option<(Option<Proposal<T>>, u64)>,
}

impl<T> Default for Lane<T> {
    fn default() -> Self {
        Self {
            published: None,
            pending: None,
        }
    }
}

impl<T> Lane<T> {
    /// An empty lane.
    pub fn new() -> Self {
        Self::default()
    }

    /// The published value with its age and its rule; `None` while the lane
    /// is unknown.
    pub fn published(&self) -> Option<&Published<T>> {
        self.published.as_ref()
    }

    /// The published value; `None` while the lane is unknown.
    pub fn value(&self) -> Option<&T> {
        self.published.as_ref().map(|published| &published.value)
    }

    /// Whether a proposal is waiting to be published.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The moment at which the waiting proposal becomes publishable if it
    /// keeps being proposed unchanged under `policy`; `None` while no
    /// proposal waits.
    ///
    /// A lane with a waiting proposal always has a published value behind
    /// it: a proposal that owes no wait is published at once.
    pub fn pending_deadline_us(&self, policy: Policy) -> Option<u64> {
        let (_, since) = self.pending.as_ref()?;
        Some(since.saturating_add(self.hold_us(*since, policy)))
    }

    /// How long a proposal that first appeared at `since_us` has to be
    /// proposed unchanged: the quiet period, or the rest of the cooldown of
    /// the published value, whichever is longer.
    fn hold_us(&self, since_us: u64, policy: Policy) -> u64 {
        let published_since = self
            .published
            .as_ref()
            .map_or(since_us, |published| published.since);
        policy
            .quiet_us
            .max(published_since.saturating_add(policy.cooldown_us).saturating_sub(since_us))
    }
}

impl<T: Urgency + Clone> Lane<T> {
    /// Feeds the proposal of one re-evaluation observed at `now_us`; `None`
    /// is the absence of evidence. Returns whether the published value
    /// changed.
    pub fn propose(&mut self, now_us: u64, proposal: Option<Proposal<T>>, policy: Policy) -> bool {
        let proposed = proposal.as_ref().map(|proposal| proposal.value.clone());
        let published = self.published.as_ref().map(|published| published.value.clone());
        if proposed == published {
            self.pending = None;
            if let (Some(proposal), Some(published)) = (proposal, self.published.as_mut()) {
                published.origin = proposal.origin;
            }
            return false;
        }

        if self.wait_us(now_us, proposal.as_ref(), policy) == 0 {
            self.publish(now_us, proposal);
            return true;
        }

        // A waited proposal always replaces a published value: the wait is
        // zero whenever nothing is published.
        if self.published.is_none() {
            self.publish(now_us, proposal);
            return true;
        }

        // The same candidate keeps its start; a different one starts over.
        let since = match &self.pending {
            Some((current, since)) if current.as_ref().map(|current| current.value.clone()) == proposed => {
                *since
            }
            _ => now_us,
        };
        // The wait is measured from the candidate's start and never shrinks
        // afterwards: a candidate may not leave the cooldown early just
        // because it has been waiting for long.
        let held = self.hold_us(since, policy);
        if now_us.saturating_sub(since) >= held {
            self.publish(now_us, proposal);
            return true;
        }
        self.pending = Some((proposal, since));
        false
    }

    /// How long `proposal` has to be proposed unchanged before it replaces
    /// the published value, judged at the moment of the call. It is zero
    /// exactly when the proposal is published at once.
    fn wait_us(&self, now_us: u64, proposal: Option<&Proposal<T>>, policy: Policy) -> u64 {
        let (urgency, immediate) = match proposal {
            Some(proposal) => (Some(proposal.value.urgency()), proposal.immediate),
            None => (None, false),
        };
        if immediate {
            return 0;
        }
        let Some(published) = &self.published else {
            return 0;
        };
        if urgency > Some(published.value.urgency()) {
            return 0;
        }
        let age = now_us.saturating_sub(published.since);
        policy.quiet_us.max(policy.cooldown_us.saturating_sub(age))
    }

    /// Makes `proposal` the published value and forgets the candidate.
    fn publish(&mut self, now_us: u64, proposal: Option<Proposal<T>>) {
        self.pending = None;
        self.published = proposal.map(|proposal| Published {
            value: proposal.value,
            since: now_us,
            origin: proposal.origin,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000;
    const QUIET: Policy = Policy {
        quiet_us: 3 * SECOND,
        cooldown_us: 2 * SECOND,
    };
    const LONG_COOLDOWN: Policy = Policy {
        quiet_us: 3 * SECOND,
        cooldown_us: 10 * SECOND,
    };

    fn origin(kind: EvidenceKind, reference: &str) -> Origin {
        Origin {
            kind,
            reference: reference.to_owned(),
            confidence: 0.5,
        }
    }

    fn named(value: CpuNeed) -> Proposal<CpuNeed> {
        Proposal {
            value,
            origin: origin(EvidenceKind::Name, "io.kleinia.apps.games/steam-game"),
            immediate: true,
        }
    }

    fn behavioural(value: CpuNeed) -> Proposal<CpuNeed> {
        Proposal {
            value,
            origin: origin(EvidenceKind::Fallback, "io.kleinia.core/cpu-idle"),
            immediate: false,
        }
    }

    fn stream(value: IoNeed) -> Proposal<IoNeed> {
        Proposal {
            value,
            origin: origin(EvidenceKind::Fallback, "io.kleinia.core/io-latency"),
            immediate: false,
        }
    }

    fn scenario(name: &str) -> Proposal<String> {
        Proposal {
            value: name.to_owned(),
            origin: origin(EvidenceKind::Scenario, "io.kleinia.core/game"),
            immediate: false,
        }
    }

    fn value(lane: &Lane<CpuNeed>) -> Option<CpuNeed> {
        lane.published().map(|published| published.value)
    }

    fn step<T: Urgency + Clone>(
        lane: &mut Lane<T>,
        at: u64,
        proposal: Option<Proposal<T>>,
    ) -> bool {
        lane.propose(at * SECOND, proposal, QUIET)
    }

    #[test]
    fn the_first_conclusion_is_published_at_once() {
        let mut lane = Lane::new();
        assert!(!step(&mut lane, 0, None), "nothing to publish yet");
        assert!(step(&mut lane, 5, Some(behavioural(CpuNeed::Idle))));
        assert_eq!(value(&lane), Some(CpuNeed::Idle));
        assert_eq!(lane.published().map(|published| published.since), Some(5 * SECOND));
    }

    #[test]
    fn a_more_urgent_value_is_published_at_once() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(behavioural(CpuNeed::Background)));
        assert!(step(&mut lane, 1, Some(behavioural(CpuNeed::Interactive))));
        assert_eq!(value(&lane), Some(CpuNeed::Interactive));
        // Recovering evidence is an upgrade over a published unknown.
        step(&mut lane, 2, None);
        assert_eq!(value(&lane), Some(CpuNeed::Interactive));
        assert!(step(&mut lane, 5, None));
        assert_eq!(value(&lane), None);
        assert!(step(&mut lane, 6, Some(behavioural(CpuNeed::Idle))));
        assert_eq!(value(&lane), Some(CpuNeed::Idle));
    }

    #[test]
    fn a_less_urgent_value_needs_the_quiet_period() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(behavioural(CpuNeed::Interactive)));
        assert!(!step(&mut lane, 1, Some(behavioural(CpuNeed::Idle))));
        assert!(lane.is_pending());
        assert!(!step(&mut lane, 3, Some(behavioural(CpuNeed::Idle))));
        assert_eq!(value(&lane), Some(CpuNeed::Interactive));
        assert!(step(&mut lane, 4, Some(behavioural(CpuNeed::Idle))));
        assert_eq!(value(&lane), Some(CpuNeed::Idle));
        assert!(!lane.is_pending());
        assert_eq!(lane.published().map(|published| published.since), Some(4 * SECOND));
    }

    #[test]
    fn a_lateral_value_needs_the_quiet_period() {
        // `latency` and `mixed` share one rank, so neither is more urgent.
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(stream(IoNeed::Latency)));
        assert!(!step(&mut lane, 10, Some(stream(IoNeed::Mixed))));
        assert!(step(&mut lane, 13, Some(stream(IoNeed::Mixed))));
        assert_eq!(lane.published().map(|published| published.value), Some(IoNeed::Mixed));
    }

    #[test]
    fn leaving_is_held_by_the_quiet_period_and_recovers_at_once() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(behavioural(CpuNeed::Throughput)));
        assert!(!step(&mut lane, 1, None), "evidence gone is a downgrade");
        assert_eq!(value(&lane), Some(CpuNeed::Throughput));
        assert!(step(&mut lane, 4, None));
        assert_eq!(value(&lane), None);
        assert!(step(&mut lane, 5, Some(behavioural(CpuNeed::Background))));
    }

    #[test]
    fn the_candidate_restarts_whenever_the_proposal_changes() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(behavioural(CpuNeed::Interactive)));
        step(&mut lane, 1, Some(behavioural(CpuNeed::Idle)));
        // Two seconds later another less urgent value: the wait starts over.
        step(&mut lane, 3, Some(behavioural(CpuNeed::Background)));
        assert!(!step(&mut lane, 5, Some(behavioural(CpuNeed::Background))));
        assert!(step(&mut lane, 6, Some(behavioural(CpuNeed::Background))));
        assert_eq!(value(&lane), Some(CpuNeed::Background));
    }

    #[test]
    fn a_proposal_equal_to_the_published_value_clears_the_candidate() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(behavioural(CpuNeed::Interactive)));
        step(&mut lane, 1, Some(behavioural(CpuNeed::Idle)));
        assert!(lane.is_pending());
        assert!(!step(&mut lane, 2, Some(behavioural(CpuNeed::Interactive))));
        assert!(!lane.is_pending());
        // The published value never left, so its age is unbroken.
        assert_eq!(lane.published().map(|published| published.since), Some(0));
    }

    #[test]
    fn the_cooldown_holds_a_candidate_back_until_the_published_value_is_old_enough() {
        let mut lane = Lane::new();
        assert!(lane.propose(0, Some(behavioural(CpuNeed::Interactive)), LONG_COOLDOWN));
        // Proposed 1 s after publication: 9 s of cooldown outlast the 3 s
        // quiet period, so the wait is 9 s.
        assert!(!lane.propose(SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert!(!lane.propose(4 * SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        // The candidate has now waited 8 s, more than the quiet period, but
        // the published value is 9 s old and the cooldown is 10 s.
        assert!(!lane.propose(9 * SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert!(lane.propose(10 * SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert_eq!(value(&lane), Some(CpuNeed::Idle));

        // Proposed 8 s after publication: the quiet period is what is left.
        let mut lane = Lane::new();
        assert!(lane.propose(0, Some(behavioural(CpuNeed::Interactive)), LONG_COOLDOWN));
        assert!(!lane.propose(8 * SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert!(!lane.propose(10 * SECOND + SECOND - 1, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert!(lane.propose(11 * SECOND, Some(behavioural(CpuNeed::Idle)), LONG_COOLDOWN));
        assert_eq!(value(&lane), Some(CpuNeed::Idle));
    }

    #[test]
    fn a_candidate_that_owes_nothing_is_published_at_once() {
        let no_quiet = Policy {
            quiet_us: 0,
            cooldown_us: 10 * SECOND,
        };
        let mut lane = Lane::new();
        assert!(lane.propose(0, Some(behavioural(CpuNeed::Interactive)), no_quiet));
        // The published value is still inside its cooldown.
        assert!(!lane.propose(5 * SECOND, Some(behavioural(CpuNeed::Idle)), no_quiet));
        assert!(lane.propose(10 * SECOND, Some(behavioural(CpuNeed::Idle)), no_quiet));

        // The cooldown is over and there is no quiet period.
        let mut lane = Lane::new();
        assert!(lane.propose(0, Some(behavioural(CpuNeed::Interactive)), no_quiet));
        assert!(lane.propose(12 * SECOND, Some(behavioural(CpuNeed::Idle)), no_quiet));
        assert!(!lane.is_pending());
        assert_eq!(value(&lane), Some(CpuNeed::Idle));
    }

    #[test]
    fn a_name_rule_takes_effect_at_once_and_leaves_after_the_quiet_period() {
        let mut lane = Lane::new();
        assert!(step(&mut lane, 0, Some(named(CpuNeed::Realtime))));
        // The name rule stops matching and behaviour takes over.
        assert!(!step(&mut lane, 1, Some(behavioural(CpuNeed::Throughput))));
        assert_eq!(value(&lane), Some(CpuNeed::Realtime));
        assert!(step(&mut lane, 4, Some(behavioural(CpuNeed::Throughput))));
        // It matches again before the quiet period of leaving is over.
        let mut lane = Lane::new();
        assert!(step(&mut lane, 0, Some(named(CpuNeed::Realtime))));
        step(&mut lane, 1, Some(behavioural(CpuNeed::Throughput)));
        assert!(!step(&mut lane, 3, Some(named(CpuNeed::Realtime))));
        assert!(!lane.is_pending());
        assert_eq!(value(&lane), Some(CpuNeed::Realtime));
    }

    #[test]
    fn the_source_follows_a_value_that_stays() {
        let mut lane = Lane::new();
        step(&mut lane, 0, Some(named(CpuNeed::Interactive)));
        let other = Proposal {
            origin: origin(EvidenceKind::Name, "io.kleinia.apps.games/gamemoderun"),
            ..named(CpuNeed::Interactive)
        };
        assert!(!step(&mut lane, 1, Some(other)));
        assert_eq!(
            lane.published().map(|published| published.origin.reference.clone()),
            Some("io.kleinia.apps.games/gamemoderun".to_owned())
        );
        assert_eq!(lane.published().map(|published| published.since), Some(0));
    }

    #[test]
    fn an_input_alternating_a_thousand_times_publishes_a_bounded_number_of_times() {
        // A workload hovering between single-core and multi-core behaviour.
        let mut lateral = Lane::new();
        let mut flips = usize::from(step(&mut lateral, 0, Some(behavioural(CpuNeed::Throughput))));
        for tick in 1..=1000 {
            let proposal = if tick % 2 == 0 {
                behavioural(CpuNeed::Idle)
            } else {
                behavioural(CpuNeed::Throughput)
            };
            if step(&mut lateral, tick, Some(proposal)) {
                flips += 1;
            }
        }
        assert_eq!(flips, 1, "an alternation faster than the quiet period never publishes");

        // Urgency lets the more urgent value in at once; it then stays.
        let mut urgent = Lane::new();
        let mut flips = usize::from(step(&mut urgent, 0, Some(behavioural(CpuNeed::Idle))));
        for tick in 1..=1000 {
            let proposal = if tick % 2 == 0 {
                behavioural(CpuNeed::Realtime)
            } else {
                behavioural(CpuNeed::Idle)
            };
            if step(&mut urgent, tick, Some(proposal)) {
                flips += 1;
            }
        }
        assert_eq!(flips, 2, "the entry into realtime and nothing else");
        assert_eq!(value(&urgent), Some(CpuNeed::Realtime));

        // The same for scenarios, which are all lateral to each other.
        let mut names = Lane::new();
        let mut flips = usize::from(step(&mut names, 0, Some(scenario("game"))));
        for tick in 1..=1000 {
            let name = if tick % 2 == 0 { "build" } else { "game" };
            if step(&mut names, tick, Some(scenario(name))) {
                flips += 1;
            }
        }
        assert_eq!(flips, 1);
    }

    #[test]
    fn scenario_names_are_lateral_and_only_appearing_is_an_upgrade() {
        let mut lane = Lane::new();
        // Nothing is published yet, so the first conclusion goes out at once.
        assert!(step(&mut lane, 0, Some(scenario("game"))));
        assert_eq!(lane.published().map(|published| published.value.clone()), Some("game".to_owned()));

        assert!(!step(&mut lane, 1, Some(scenario("video-call"))));
        assert!(!step(&mut lane, 3, Some(scenario("video-call"))));
        assert!(step(&mut lane, 4, Some(scenario("video-call"))));
        assert_eq!(lane.published().map(|published| published.value.clone()), Some("video-call".to_owned()));

        // Leaving waits, coming back does not.
        assert!(!step(&mut lane, 5, None));
        assert!(step(&mut lane, 8, None));
        assert!(step(&mut lane, 9, Some(scenario("game"))));
    }

    #[test]
    fn time_that_stands_still_never_publishes_a_waited_value() {
        let mut lane = Lane::new();
        step(&mut lane, 10, Some(behavioural(CpuNeed::Interactive)));
        for _ in 0..100 {
            assert!(!step(&mut lane, 10, Some(behavioural(CpuNeed::Idle))));
        }
        assert!(step(&mut lane, 13, Some(behavioural(CpuNeed::Idle))));
    }
}

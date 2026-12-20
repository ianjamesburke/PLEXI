//! The one consent guard and the evidence it issues (stints 1498, 1285).
//!
//! A decision that widens authority is applied only with a
//! [`DecisionEvidence`]. Its fields are private to this module, and the only
//! constructor outside tests is [`ConsentGuard::witness`]: the guard of the
//! surface showing that exact request, on fresh desktop input. It is not
//! `Clone` or serializable, it names one request and one choice, and the sink
//! that applies the decision consumes it. A gesture elsewhere (the palette,
//! an earlier frame, an assistant turn) has none to pass.

/// Proof the person chose `choice` on `request_id` at the surface showing it.
#[derive(Debug)]
pub struct DecisionEvidence {
    request_id: String,
    choice: String,
}

impl DecisionEvidence {
    /// Whether this evidence is for applying `choice` to `request_id`.
    pub fn covers(&self, request_id: &str, choice: &str) -> bool {
        self.request_id == request_id && self.choice == choice
    }

    /// This evidence, checked against the exact request and choice a sink is
    /// about to apply. The only way to get a [`CoveredDecision`].
    pub(crate) fn admit(
        &self,
        request_id: &str,
        choice: &str,
    ) -> Result<CoveredDecision<'_>, String> {
        if !self.covers(request_id, choice) {
            log::info!(
                "consent: refused {choice:?} on {request_id}: evidence is for {:?} on {}",
                self.choice,
                self.request_id
            );
            return Err("the decision was not made for this request".to_string());
        }
        Ok(CoveredDecision {
            evidence: std::marker::PhantomData,
        })
    }

    /// Evidence as a test fixture standing in for a click.
    #[cfg(test)]
    pub(crate) fn for_test(request_id: &str, choice: &str) -> Self {
        Self {
            request_id: request_id.to_string(),
            choice: choice.to_string(),
        }
    }
}

/// Evidence a sink has matched to the request and choice it is applying.
/// A grant row that says the person decided it is written only with this.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CoveredDecision<'a> {
    evidence: std::marker::PhantomData<&'a DecisionEvidence>,
}

/// One decision being asked of a [`ConsentGuard`].
pub(crate) struct ConsentDecision<'a> {
    /// The guard key of the request the surface is showing.
    pub displayed: u64,
    /// The record the decision applies to.
    pub target: &'a str,
    pub choice: &'a str,
    pub synthetic: bool,
}

/// Why a [`ConsentGuard`] issued no evidence (stint 1735).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsentRefusal {
    NotDisplayed,
    Synthetic,
}

impl std::fmt::Display for ConsentRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotDisplayed => "Ignored: this request is not the one on screen.",
            Self::Synthetic => "Ignored: only the person at the desktop can do this.",
        })
    }
}

/// What a decision surface shows when a decision did not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DecisionFailure {
    Refused(ConsentRefusal),
    Failed(String),
}

impl From<ConsentRefusal> for DecisionFailure {
    fn from(refusal: ConsentRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<String> for DecisionFailure {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for DecisionFailure {
    fn from(error: &str) -> Self {
        Self::Failed(error.to_string())
    }
}

impl std::fmt::Display for DecisionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Failed(error) => f.write_str(error),
        }
    }
}

/// The guard key of a request known by a string id.
pub(crate) fn consent_request_key(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// A fresh id keeps even identical consecutive requests distinct.
pub(crate) fn next_consent_request_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The input that first shows a request belongs to the previous surface.
/// Every fresh desktop decision after that presentation can count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConsentInput {
    pub opening: bool,
    pub synthetic: bool,
}

impl ConsentInput {
    pub(crate) fn admits(self) -> bool {
        !self.opening && !self.synthetic
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct ConsentGuard {
    request: Option<u64>,
    last_shown: Option<(u64, u64)>,
}

impl ConsentGuard {
    /// Bind a keyboard-owned overlay whose opener already consumed the gesture.
    pub(crate) fn focus(&mut self, request: u64) {
        self.request = Some(request);
        self.last_shown = None;
        log::info!("consent_guard: focused request {request}");
    }

    /// Discard input from the first paint, including after a hidden interval
    /// or a request change. No clock or scheduled repaint is involved.
    pub(crate) fn present(&mut self, request: u64, pass: u64, synthetic: bool) -> ConsentInput {
        let opening = self.last_shown != Some((request, pass.saturating_sub(1)));
        if opening {
            log::info!("consent_guard: displaying request {request}");
        }
        self.request = (!opening).then_some(request);
        self.last_shown = Some((request, pass));
        ConsentInput { opening, synthetic }
    }

    pub(crate) fn witness(
        &self,
        decision: ConsentDecision<'_>,
    ) -> Result<DecisionEvidence, ConsentRefusal> {
        let ConsentDecision { displayed, target, choice, synthetic } = decision;
        if self.request != Some(displayed) {
            log::info!("consent_guard: refused id={target} reason=NotDisplayed");
            return Err(ConsentRefusal::NotDisplayed);
        }
        if synthetic {
            log::info!("consent_guard: refused id={target} reason=Synthetic");
            return Err(ConsentRefusal::Synthetic);
        }
        log::info!("consent_guard: witnessed id={target}");
        Ok(DecisionEvidence {
            request_id: target.to_string(),
            choice: choice.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(displayed: u64, synthetic: bool) -> ConsentDecision<'static> {
        ConsentDecision { displayed, target: "req", choice: "Once", synthetic }
    }

    #[test]
    fn evidence_needs_the_displayed_request_and_real_input() {
        let mut guard = ConsentGuard::default();
        assert!(guard.witness(decision(7, false)).is_err(), "nothing shown");
        guard.focus(7);
        assert_eq!(guard.witness(decision(8, false)).unwrap_err(), ConsentRefusal::NotDisplayed);
        assert_eq!(guard.witness(decision(7, true)).unwrap_err(), ConsentRefusal::Synthetic);
        let evidence = guard.witness(decision(7, false)).unwrap();
        assert!(evidence.covers("req", "Once"));
        assert!(!evidence.covers("req", "Always"), "bound to the choice");
        assert!(!evidence.covers("other", "Once"), "bound to the request");
        assert!(evidence.admit("req", "Once").is_ok());
        assert!(evidence.admit("req", "Always").is_err(), "a sink cannot widen the choice");
        assert!(evidence.admit("other", "Once").is_err(), "a sink cannot retarget it");
    }

    #[test]
    fn opening_replacing_and_restoring_do_not_reuse_the_triggering_gesture() {
        let mut guard = ConsentGuard::default();
        assert!(!guard.present(7, 1, false).admits());
        assert!(guard.present(7, 2, false).admits());
        assert!(!guard.present(7, 3, true).admits());
        assert!(!guard.present(8, 4, false).admits());
        assert!(guard.witness(decision(7, false)).is_err());
        assert!(!guard.present(8, 9, false).admits());
        assert!(guard.present(8, 10, false).admits());
    }
}

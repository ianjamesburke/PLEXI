//! Spend admission for brokered AI calls (stint 1691).
//!
//! Every call takes a [`SpendReservation`] before dispatch. Admission reads
//! today's ledger and the holds of calls still running under one lock. A paid
//! call the ledger refused blocks every later call until it is recorded.
//!
//! Plexi sends no price or token ceiling with a request, so the worst case of
//! a plugin call is unknown until it finishes. A plugin call therefore holds
//! all that remains of its daily cap, and a second one waits its turn. A
//! single call can still cost more than was left when it started.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::config::AiConfig;
use crate::plexi_ai::ledger::{self, LedgerRow};

/// Brokered calls that may run at once across every pane and runtime.
pub const MAX_ACTIVE_CALLS: usize = 16;

/// Who a call is charged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// A plugin's own call. It holds the rest of the plugin's daily cap.
    Plugin,
    /// An Assistant or agent turn, which runs host tools over many rounds. It
    /// is checked against settled spend and holds no budget, so one long turn
    /// never refuses another, and a plugin's hold never refuses the person.
    HostTurn,
}

/// Why admission refused a call. [`Self::code`] is the stable prefix the
/// broker returns to its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpendDenial {
    /// The ledger cannot be read or written, so no cap can be enforced.
    LedgerUnavailable(String),
    /// An earlier paid call is unrecorded and the ledger still refuses it.
    AccountingFailed(String),
    /// A daily cap is reached.
    Exceeded(String),
    /// Calls still running hold the budget or every call slot.
    Busy(String),
}

impl SpendDenial {
    pub fn code(&self) -> &'static str {
        match self {
            Self::LedgerUnavailable(_) => "ledger_unavailable",
            Self::AccountingFailed(_) => "accounting_failed",
            Self::Exceeded(_) => "budget_exceeded",
            Self::Busy(_) => "ai_busy",
        }
    }
}

impl std::fmt::Display for SpendDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LedgerUnavailable(m)
            | Self::AccountingFailed(m)
            | Self::Exceeded(m)
            | Self::Busy(m) => f.write_str(m),
        }
    }
}

/// Admission state for one ledger file. Keyed by path so isolated test
/// profiles never share holds.
#[derive(Default)]
struct Admission {
    next_id: u64,
    holds: HashMap<u64, Hold>,
    /// Charges the ledger refused, in order.
    unrecorded: Vec<Charge>,
}

struct Hold {
    plugin_id: String,
    caller: Caller,
    usd: f64,
}

enum Charge {
    Row(Box<LedgerRow>),
    Cost { ts: String, cost_usd: f64 },
}

fn state() -> MutexGuard<'static, HashMap<PathBuf, Admission>> {
    static STATE: OnceLock<Mutex<HashMap<PathBuf, Admission>>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One running call's slot and held budget, released on drop.
#[must_use = "dropping a reservation releases its hold"]
pub struct SpendReservation {
    ledger: PathBuf,
    id: u64,
}

/// Admit one call from `plugin_id` under `config`'s caps, or refuse it.
pub fn reserve(
    plugin_id: &str,
    caller: Caller,
    config: &AiConfig,
) -> Result<SpendReservation, SpendDenial> {
    let path = ledger::ledger_path();
    let mut all = state();
    let admission = all.entry(path.clone()).or_default();

    admission.record_outstanding(&path)?;
    ledger::ensure_writable().map_err(SpendDenial::LedgerUnavailable)?;
    let spend = ledger::today_spend().map_err(SpendDenial::LedgerUnavailable)?;

    let global_cap = config.effective_global_daily_usd();
    let global_left = global_cap - spend.global_usd;
    // Written so a NaN cap refuses rather than comparing false and passing.
    if !matches!(
        global_left.partial_cmp(&0.0),
        Some(std::cmp::Ordering::Greater)
    ) {
        return Err(SpendDenial::Exceeded(format!(
            "global daily AI budget exceeded (${:.2} / ${global_cap:.2})",
            spend.global_usd
        )));
    }
    let plugin_cap = config.effective_per_plugin_daily_usd();
    let plugin_spend = spend.per_plugin.get(plugin_id).copied().unwrap_or(0.0);
    let plugin_left = plugin_cap - plugin_spend;
    if !matches!(
        plugin_left.partial_cmp(&0.0),
        Some(std::cmp::Ordering::Greater)
    ) {
        return Err(SpendDenial::Exceeded(format!(
            "per-plugin daily AI budget exceeded for '{plugin_id}' (${plugin_spend:.2} / ${plugin_cap:.2})"
        )));
    }

    if admission.holds.len() >= MAX_ACTIVE_CALLS {
        return Err(SpendDenial::Busy(format!(
            "{MAX_ACTIVE_CALLS} AI calls are already running; retry when one finishes"
        )));
    }
    let usd = match caller {
        Caller::HostTurn => 0.0,
        Caller::Plugin => {
            if admission
                .holds
                .values()
                .any(|hold| hold.caller == Caller::Plugin && hold.plugin_id == plugin_id)
            {
                return Err(SpendDenial::Busy(format!(
                    "'{plugin_id}' already has an AI call running and its cost is not known yet; retry when it finishes"
                )));
            }
            let held: f64 = admission.holds.values().map(|hold| hold.usd).sum();
            let hold = plugin_left.min(global_left - held);
            if hold <= 0.0 {
                return Err(SpendDenial::Busy(
                    "calls still running hold the rest of today's global AI budget; retry when one finishes"
                        .to_string(),
                ));
            }
            hold
        }
    };

    admission.next_id += 1;
    let id = admission.next_id;
    admission.holds.insert(
        id,
        Hold {
            plugin_id: plugin_id.to_string(),
            caller,
            usd,
        },
    );
    log::info!(
        "ai_spend[{plugin_id}]: admitted caller={caller:?} held=${usd:.4} plugin_spent=${plugin_spend:.4} global_spent=${:.4} active={}",
        spend.global_usd,
        admission.holds.len()
    );
    Ok(SpendReservation { ledger: path, id })
}

impl Admission {
    /// Write charges an earlier call could not. A failure keeps them queued
    /// and refuses admission.
    fn record_outstanding(&mut self, path: &std::path::Path) -> Result<(), SpendDenial> {
        while let Some(charge) = self.unrecorded.first() {
            let written = match charge {
                Charge::Row(row) => ledger::append_result(row),
                Charge::Cost { ts, cost_usd } => {
                    ledger::fill_cost(path, ts, *cost_usd).map(|_filled| ())
                }
            };
            written.map_err(|error| {
                SpendDenial::AccountingFailed(format!(
                    "{} AI charge(s) are not in the ledger and it still refuses them: {error}",
                    self.unrecorded.len()
                ))
            })?;
            self.unrecorded.remove(0);
            log::info!("ai_spend: recorded a charge the ledger had refused");
        }
        Ok(())
    }
}

impl SpendReservation {
    /// Write the call's ledger row. A priced row settles the hold under the
    /// same lock; an unpriced one keeps it until [`Self::settle`] or drop. On
    /// failure the row is queued and later admission is refused until it is
    /// written.
    pub fn record(&self, row: LedgerRow) -> Result<(), String> {
        let mut all = state();
        let admission = all.entry(self.ledger.clone()).or_default();
        if row.cost_usd.is_some() {
            admission.holds.remove(&self.id);
        }
        let written = ledger::append_result(&row);
        if written.is_err() {
            admission.unrecorded.push(Charge::Row(Box::new(row)));
        }
        written
    }

    /// Write the cost of the unpriced row stamped `ts`, then settle the hold.
    pub fn settle(self, ts: &str, cost_usd: f64) -> Result<(), String> {
        let mut all = state();
        let admission = all.entry(self.ledger.clone()).or_default();
        admission.holds.remove(&self.id);
        let queued = admission
            .unrecorded
            .iter_mut()
            .find_map(|charge| match charge {
                Charge::Row(row) if row.ts == ts => Some(row),
                _ => None,
            });
        if let Some(row) = queued {
            row.set_cost(cost_usd);
            return Err("the row itself is not in the ledger yet".to_string());
        }
        let written = ledger::fill_cost(&self.ledger, ts, cost_usd);
        if written.is_err() {
            admission.unrecorded.push(Charge::Cost {
                ts: ts.to_string(),
                cost_usd,
            });
        }
        // `self` drops after `all`: drop order is reverse of declaration, and
        // parameters outlive locals.
        written.map(|_filled| ())
    }

    /// A reservation that holds nothing, for tests below admission.
    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            ledger: ledger::ledger_path(),
            id: 0,
        }
    }
}

impl Drop for SpendReservation {
    fn drop(&mut self) {
        if let Some(admission) = state().get_mut(&self.ledger) {
            admission.holds.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(per_plugin: f64, global: f64) -> AiConfig {
        AiConfig {
            per_plugin_daily_usd: Some(per_plugin),
            global_daily_usd: Some(global),
            ..Default::default()
        }
    }

    fn isolated() -> (tempfile::TempDir, crate::config::TestProfileDirGuard) {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        (dir, guard)
    }

    fn plugin_denial(plugin_id: &str, config: &AiConfig) -> SpendDenial {
        reserve(plugin_id, Caller::Plugin, config)
            .err()
            .expect("the call must be refused")
    }

    #[test]
    fn zero_and_nan_caps_refuse() {
        let (_dir, _guard) = isolated();
        for (config, needle) in [
            (caps(1.0, 0.0), "global daily"),
            (caps(0.0, 100.0), "'app1'"),
            (caps(f64::NAN, 100.0), "'app1'"),
            (caps(1.0, f64::NAN), "global daily"),
        ] {
            let denial = plugin_denial("app1", &config);
            assert_eq!(denial.code(), "budget_exceeded");
            assert!(denial.to_string().contains(needle), "{denial}");
        }
    }

    #[test]
    fn plugin_calls_never_hold_more_than_the_global_cap_together() {
        let (_dir, _guard) = isolated();
        let config = caps(1.0, 1.5);
        let first = reserve("app1", Caller::Plugin, &config).unwrap();
        assert_eq!(plugin_denial("app1", &config).code(), "ai_busy");
        let _second = reserve("app2", Caller::Plugin, &config).unwrap();
        assert_eq!(plugin_denial("app3", &config).code(), "ai_busy");
        drop(first);
        let _third = reserve("app3", Caller::Plugin, &config).unwrap();
    }

    #[test]
    fn plugin_holds_never_refuse_a_host_turn() {
        let (_dir, _guard) = isolated();
        let config = caps(10.0, 10.0);
        let _plugin = reserve("app1", Caller::Plugin, &config).unwrap();
        let _one = reserve("assistant", Caller::HostTurn, &config).unwrap();
        let _two = reserve("assistant", Caller::HostTurn, &config).unwrap();
    }

    #[test]
    fn active_calls_are_bounded() {
        let (_dir, _guard) = isolated();
        let config = caps(1.0, 1000.0);
        let held: Vec<_> = (0..MAX_ACTIVE_CALLS)
            .map(|i| reserve(&format!("app{i}"), Caller::Plugin, &config).unwrap())
            .collect();
        assert_eq!(plugin_denial("one-more", &config).code(), "ai_busy");
        drop(held);
        let _held = reserve("one-more", Caller::Plugin, &config).unwrap();
    }

    /// An unpriced row keeps the hold until its cost lands. A cost the ledger
    /// refuses blocks every caller until it is written.
    #[cfg(unix)]
    #[test]
    fn an_unpriced_call_holds_its_budget_until_its_cost_is_in_the_ledger() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _guard) = isolated();
        let mode = |path: &std::path::Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let config = caps(1.0, 10.0);
        let unpriced = || {
            LedgerRow::with_attribution(
                "openrouter",
                crate::plexi_ai::backend::BillingModel::Metered,
                Some("app1".to_string()),
                None,
                None,
                None,
                None,
            )
        };

        // The cost cannot be written: a read-only profile refuses the rewrite.
        let call = reserve("app1", Caller::Plugin, &config).unwrap();
        let row = unpriced();
        let ts = row.ts.clone();
        call.record(row).unwrap();
        assert_eq!(plugin_denial("app1", &config).code(), "ai_busy");
        mode(dir.path(), 0o555);
        call.settle(&ts, 0.3).expect_err("the cost is not recorded");
        assert_eq!(plugin_denial("app2", &config).code(), "accounting_failed");
        mode(dir.path(), 0o755);
        let call = reserve("app1", Caller::Plugin, &config).unwrap();
        assert_eq!(ledger::today_spend().unwrap().per_plugin["app1"], 0.3);

        // The row itself is still queued when its cost arrives.
        let row = unpriced();
        let ts = row.ts.clone();
        mode(&ledger::ledger_path(), 0o444);
        call.record(row).expect_err("the row is not recorded");
        call.settle(&ts, 0.2).expect_err("nothing is recorded yet");
        mode(&ledger::ledger_path(), 0o644);
        let _next = reserve("app1", Caller::Plugin, &config).unwrap();
        assert_eq!(ledger::today_spend().unwrap().per_plugin["app1"], 0.5);
    }
}

//! Experiment flags for everything that is not part of the stable v1 surface.
//!
//! Every [`ReleaseFeature`] is an experiment: off by default on every channel,
//! including alpha, and turned on one at a time in the host-sealed policy
//! (`broker::host_policy`): `plexi experiments enable <name>` files a request
//! that a person approves in the Plexi window.
//! Channels decide update cadence and profile directory, never features.
//!
//! One table drives everything. [`ReleaseFeature::owned_paths`] lists the clap
//! paths an experiment owns, and `cli::help::gate_command` hides them from help
//! and completions, `exit_if_feature_disabled` refuses them at execution time,
//! and the channel skill strips the sections tagged with the experiment.
//!
//! Experiment data rule: an experiment owns its storage in its own versioned
//! location and never writes core state (config, layout, grants). There is no
//! migration code for experiments: on a format change, move the old data aside
//! and start fresh with a notice. Graduation to stable freezes the format.
//!
//! Experiment gate rule: a gate guards only the experiment's own surface,
//! never a shared servicing path that also does core work. An off experiment
//! preserves the established contract of every core command; it must not turn
//! that command into a different fallback behavior. Core plugin I/O must run with
//! every experiment off, including during hidden-window logic passes.
//!
//! No config file turns an experiment on (stint 1288). The host reads its own
//! sealed policy; any other process asks the running host and treats every
//! experiment as off when no host answers.

use std::collections::BTreeSet;
use std::sync::OnceLock;

mod catalog;
pub use catalog::{GatePath, ReleaseFeature};

/// Parse the `[experiments]` table into the enabled set. An unknown name is an
/// error naming every valid key.
pub fn parse_experiments(
    table: &std::collections::BTreeMap<String, bool>,
) -> Result<BTreeSet<ReleaseFeature>, String> {
    let mut enabled = BTreeSet::new();
    for (name, on) in table {
        let Some(feature) = ReleaseFeature::from_key(name) else {
            let valid: Vec<&str> = ReleaseFeature::ALL.iter().map(|f| f.key()).collect();
            return Err(format!(
                "unknown experiment `{name}` in [experiments]. Valid names: {}. Fix it in config.toml or run `plexi experiments disable {name}`.",
                valid.join(", ")
            ));
        };
        if *on {
            enabled.insert(feature);
        }
    }
    Ok(enabled)
}

#[cfg(test)]
thread_local! {
    static TEST_EXPERIMENTS: std::cell::RefCell<Option<BTreeSet<ReleaseFeature>>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard that clears the per-thread experiment override on drop.
#[cfg(test)]
pub struct TestExperimentsGuard;

#[cfg(test)]
impl Drop for TestExperimentsGuard {
    fn drop(&mut self) {
        TEST_EXPERIMENTS.with(|c| *c.borrow_mut() = None);
    }
}

/// Override the enabled experiments for the current test thread. The override
/// is thread-local, so a gate checked on a worker thread will not see it.
#[cfg(test)]
pub fn set_test_experiments(enabled: &[ReleaseFeature]) -> TestExperimentsGuard {
    TEST_EXPERIMENTS.with(|c| *c.borrow_mut() = Some(enabled.iter().copied().collect()));
    TestExperimentsGuard
}

pub fn feature_enabled(feature: ReleaseFeature) -> bool {
    #[cfg(test)]
    if let Some(set) = TEST_EXPERIMENTS.with(|c| c.borrow().clone()) {
        return set.contains(&feature);
    }
    match crate::broker::custody::host_process() {
        Ok(_) => host_profile_enabled(feature),
        Err(_) => host_reply().as_ref().is_ok_and(|set| set.contains(&feature)),
    }
}

/// The host reads its own sealed policy, live, so an approval applies at once.
fn host_profile_enabled(feature: ReleaseFeature) -> bool {
    // Tests never read a real profile: without an isolated one, all are off.
    #[cfg(test)]
    if crate::config::test_profile_dir_override().is_none() {
        return false;
    }
    crate::broker::host_policy::enabled(&crate::config::config_dir(), feature)
}

/// A process that is not the host asks the running host once. No host, or
/// no answer in time, means every experiment is off.
fn host_reply() -> &'static Result<BTreeSet<ReleaseFeature>, String> {
    static REPLY: OnceLock<Result<BTreeSet<ReleaseFeature>, String>> = OnceLock::new();
    REPLY.get_or_init(|| {
        #[cfg(test)]
        return Err("tests have no running host".to_string());
        #[cfg(not(test))]
        crate::cli::experiments::host_experiments().inspect_err(|error| {
            log::info!("release_gate: experiments unavailable, all off ({error})");
        })
    })
}

pub fn log_feature_blocked(feature: ReleaseFeature) {
    log::info!(
        "release_gate: blocked access to experiment {}; it is off",
        feature.key()
    );
}

pub fn feature_unavailable_message(feature: ReleaseFeature) -> String {
    log_feature_blocked(feature);
    feature_unavailable_text(feature)
}

/// The user-facing unavailable text without the block-log side effect,
/// naming the CLI of the running channel.
pub fn feature_unavailable_text(feature: ReleaseFeature) -> String {
    let text = experiment_text(feature, &crate::cli::setup::cli_name());
    match crate::broker::custody::host_process() {
        Err(_) if host_reply().is_err() => format!("{text} {HOST_DOWN}"),
        _ => text,
    }
}

/// The one-line notice when a command cannot reach the host for experiments.
pub const HOST_DOWN: &str =
    "Experiments are held by the running Plexi host; start Plexi to use one.";

/// How to turn `feature` on with the binary `bin`. States no profile's
/// current setting, so profile-independent help can show it.
pub fn experiment_text(feature: ReleaseFeature, bin: &str) -> String {
    format!(
        "{key} is an experiment: enable it with {command}, then restart the host.",
        key = feature.key(),
        command = enable_command(feature, bin)
    )
}

/// [`feature_unavailable_text`] cut to fit one list row.
pub fn feature_unavailable_short_text(feature: ReleaseFeature) -> String {
    let command = enable_command(feature, &crate::cli::setup::cli_name());
    let restart = if feature.requires_restart() {
        ", then restart"
    } else {
        ""
    };
    format!("Experiment off: {command}{restart}")
}

fn enable_command(feature: ReleaseFeature, bin: &str) -> String {
    format!("`{bin} experiments enable {}`", feature.key())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const CHANNELS: [Option<&str>; 6] = [
        None,
        Some("main"),
        Some("rc-010"),
        Some("beta"),
        Some("alpha"),
        Some("pr-2259"),
    ];

    #[test]
    fn every_experiment_is_off_by_default_on_every_channel() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        for channel in CHANNELS {
            let _channel = channel.map(crate::config::set_test_channel);
            for feature in ReleaseFeature::ALL {
                assert!(
                    !feature_enabled(*feature),
                    "{} must be off on {channel:?}",
                    feature.key()
                );
            }
        }
    }

    /// Stint 1288: a config line is not a switch on any channel.
    #[test]
    fn config_line_does_not_turn_a_feature_on() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        std::fs::write(
            profile.path().join("config.toml"),
            "[experiments]\nassistant = true\n",
        )
        .unwrap();
        for channel in CHANNELS {
            let _channel = channel.map(crate::config::set_test_channel);
            assert!(!feature_enabled(ReleaseFeature::Assistant), "{channel:?}");
        }
    }

    #[test]
    fn unknown_experiment_name_errors_with_the_valid_list() {
        let table = BTreeMap::from([("assistent".to_string(), true)]);
        let err = parse_experiments(&table).unwrap_err();
        assert!(err.contains("unknown experiment `assistent`"), "{err}");
        for feature in ReleaseFeature::ALL {
            assert!(err.contains(feature.key()), "{err}");
        }
    }

    #[test]
    fn keys_are_unique_and_round_trip() {
        let mut seen = BTreeSet::new();
        for feature in ReleaseFeature::ALL {
            assert!(
                seen.insert(feature.key()),
                "duplicate key {}",
                feature.key()
            );
            assert_eq!(ReleaseFeature::from_key(feature.key()), Some(*feature));
            assert!(!feature.description().is_empty());
        }
    }

    #[test]
    fn unavailable_text_names_the_enable_command() {
        let _channel = crate::config::set_test_channel("pr-3503");
        assert_eq!(
            feature_unavailable_text(ReleaseFeature::AgentsDashboard),
            "command_view is an experiment: enable it with `plexi-pr-3503 experiments enable command_view`, then restart the host."
        );
        let _channel = crate::config::set_test_channel("stable");
        assert_eq!(
            feature_unavailable_text(ReleaseFeature::AgentsDashboard),
            "command_view is an experiment: enable it with `plexi experiments enable command_view`, then restart the host."
        );
    }

    #[test]
    fn workspace_config_cannot_enable_experiments() {
        let profile = tempfile::tempdir().unwrap();
        let _profile = crate::config::set_test_profile_dir(profile.path().to_path_buf());
        let workspace = tempfile::tempdir().unwrap();
        let ws_cfg = crate::config::workspace_config_path(workspace.path());
        std::fs::create_dir_all(ws_cfg.parent().unwrap()).unwrap();
        std::fs::write(&ws_cfg, "[experiments]\nledger = true\n").unwrap();
        let _cfg = crate::config::PlexiConfig::load_with_workspace(Some(workspace.path()));
        assert!(!feature_enabled(ReleaseFeature::Ledger));
    }
}

//! `plexi experiments list|enable|disable`: the experiment set the running
//! host holds in its sealed policy (stint 1288). No command turns one on:
//! `enable` files a request that a person approves in the Plexi window.

use std::collections::BTreeSet;

use crate::release::ReleaseFeature;

/// Exit code for a filed enable awaiting a desktop click.
const EXIT_WAITING_FOR_APPROVAL: i32 = 2;
/// A gate check must never hang a command on a slow or absent host.
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn ask(op: &str, name: Option<&str>) -> Result<super::reply::HostReply, String> {
    super::request_reply_quiet(
        serde_json::json!({"type": "experiments", "op": op, "name": name}),
        "experiments",
        QUERY_TIMEOUT,
    )
}

/// Why the running host's experiment set is unknown.
#[derive(Debug)]
pub(crate) enum HostUnavailable {
    /// No host accepted the request.
    NotRunning,
    /// A host took the request but no usable answer came back in time.
    NoAnswer,
}

impl HostUnavailable {
    /// The one line a person reads instead of the experiment's own state.
    pub(crate) fn notice(&self) -> &'static str {
        match self {
            Self::NotRunning => {
                "Experiments are held by the running Plexi host; start Plexi to use one."
            }
            Self::NoAnswer => "Plexi did not answer the experiments check; try again.",
        }
    }
}

/// The enabled set from the running host. Any failure means none are on.
pub(crate) fn host_experiments() -> Result<BTreeSet<ReleaseFeature>, HostUnavailable> {
    let reply = ask("list", None).map_err(|error| {
        log::info!("experiments: no host took the list request ({error})");
        HostUnavailable::NotRunning
    })?;
    let unanswered = |detail: String| {
        log::info!("experiments: host did not answer the list request ({detail})");
        HostUnavailable::NoAnswer
    };
    let body = match reply {
        super::reply::HostReply::Payload(body) => body,
        super::reply::HostReply::Refused(refusal) => {
            return Err(unanswered(refusal.coded_reason()))
        }
        super::reply::HostReply::Transport(error) => return Err(unanswered(error.to_string())),
    };
    let value: serde_json::Value = serde_json::from_str(&body)
        .map_err(|error| unanswered(format!("host reply is not JSON: {error}")))?;
    Ok(parse_enabled(&value))
}

fn parse_enabled(value: &serde_json::Value) -> BTreeSet<ReleaseFeature> {
    value["enabled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str().and_then(ReleaseFeature::from_key))
        .collect()
}

/// Rows for `list`: feature plus whether the host has it on.
fn rows(enabled: &BTreeSet<ReleaseFeature>) -> Vec<(ReleaseFeature, bool)> {
    ReleaseFeature::ALL
        .iter()
        .map(|f| (*f, enabled.contains(f)))
        .collect()
}

pub fn experiments_list(json: bool) -> i32 {
    let enabled = match host_experiments() {
        Ok(enabled) => enabled,
        Err(error) => {
            log::info!("experiments: list unavailable ({error:?})");
            eprintln!("error: {}", error.notice());
            return 1;
        }
    };
    print_rows(&rows(&enabled), json);
    0
}

fn print_rows(rows: &[(ReleaseFeature, bool)], json: bool) {
    if json {
        let items: Vec<serde_json::Value> = rows
            .iter()
            .map(|(f, on)| {
                serde_json::json!({
                    "name": f.key(),
                    "enabled": on,
                    "requires_restart": f.requires_restart(),
                    "description": f.description(),
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(items));
        return;
    }
    let width = rows.iter().map(|(f, _)| f.key().len()).max().unwrap_or(0);
    println!("{:<width$}  STATE  RESTART  DESCRIPTION", "NAME");
    for (f, on) in rows {
        println!(
            "{:<width$}  {:<5}  {:<7}  {}",
            f.key(),
            if *on { "on" } else { "off" },
            if f.requires_restart() { "yes" } else { "no" },
            f.description()
        );
    }
}

pub fn experiments_set(name: &str, enable: bool) -> i32 {
    let verb = if enable { "enable" } else { "disable" };
    let Some(feature) = ReleaseFeature::from_key(name) else {
        let valid: Vec<&str> = ReleaseFeature::ALL.iter().map(|f| f.key()).collect();
        eprintln!(
            "error: experiments {verb}: unknown experiment `{name}`. Valid names: {}",
            valid.join(", ")
        );
        return 1;
    };
    log::info!("experiments: {verb} name={name} requested");
    let reply = match ask(verb, Some(name)) {
        Ok(reply) => reply,
        Err(error) => {
            log::info!("experiments: {verb} {name} not sent ({error})");
            eprintln!("error: {}", HostUnavailable::NotRunning.notice());
            return 1;
        }
    };
    match reply {
        super::reply::HostReply::Payload(_) => {
            println!("{name}: {}", if enable { "on" } else { "off" });
            println!("{}", follow_up(feature, &crate::cli::setup::cli_name()));
            0
        }
        super::reply::HostReply::Refused(refusal) if refusal.fields["status"] == "needs_you" => {
            log::info!(
                "experiments: enable {name} filed needs_you={}",
                refusal.fields["needs_you_id"]
            );
            println!("Request filed. Approve it in the Plexi window.");
            EXIT_WAITING_FOR_APPROVAL
        }
        super::reply::HostReply::Refused(refusal) => refusal.report(super::OutputMode::Text),
        super::reply::HostReply::Transport(error) => {
            log::info!("experiments: {verb} {name} unanswered ({error})");
            eprintln!(
                "error: experiments {verb} {name}: {}",
                HostUnavailable::NoAnswer.notice()
            );
            1
        }
    }
}

/// What to run after toggling `feature`, as commands of the binary `bin`.
fn follow_up(feature: ReleaseFeature, bin: &str) -> String {
    let restart = if feature.requires_restart() {
        format!("restart required: run `{bin} host restart`\n")
    } else {
        String::new()
    };
    format!(
        "{restart}Rerun `{bin} skill install --agent all` to refresh the installed agent skill."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn list_rows_follow_the_host_reply_not_config() {
        let reply = serde_json::json!({"ok": true, "enabled": ["ledger", "retired_name"]});
        let enabled = parse_enabled(&reply);
        assert_eq!(enabled, BTreeSet::from([ReleaseFeature::Ledger]));
        let rows = rows(&enabled);
        assert_eq!(rows.len(), ReleaseFeature::ALL.len());
        assert_eq!(rows.iter().filter(|(_, on)| *on).count(), 1);
    }

    #[test]
    fn enable_unknown_name_fails_before_any_request() {
        assert_eq!(experiments_set("assistent", true), 1);
        assert_eq!(experiments_set("relay", true), 1);
    }

    #[test]
    fn follow_up_commands_parse_and_name_the_channel_binary() {
        for (channel, bin) in [
            ("main", "plexi"),
            ("beta", "plexi-beta"),
            ("alpha", "plexi-alpha"),
            ("pr-1767", "plexi-pr-1767"),
        ] {
            let _channel = crate::config::set_test_channel(channel);
            for feature in ReleaseFeature::ALL {
                let text = follow_up(*feature, &crate::cli::setup::cli_name());
                let commands: Vec<&str> = text.split('`').skip(1).step_by(2).collect();
                assert_eq!(
                    commands.len(),
                    if feature.requires_restart() { 2 } else { 1 },
                    "{text}"
                );
                for command in commands {
                    let mut words = command.split_whitespace();
                    assert_eq!(words.next(), Some(bin), "{command}");
                    if let Err(e) =
                        crate::cli::args::Cli::try_parse_from(std::iter::once(bin).chain(words))
                    {
                        panic!("`{command}` does not run as written: {e}");
                    }
                }
            }
        }
    }
}

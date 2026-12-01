//! Cost ledger — one JSONL row per AI call, written to
//! `~/.plexi-alpha/ai-ledger.jsonl` (or the build-appropriate config dir).
//!
//! Daily caps are enforced in `plexi_ai::spend`, which reads [`today_spend`]
//! before every brokered call.
//!
//! Row format (cost_usd is null for subscription billing; client is null when
//! the run and `[ai] client` both leave it unset; wall_ms is omitted until a
//! run measures it). A token count is a positive number or the string
//! `"unknown"` — a missing or zero reading is never stored as `0`:
//! ```json
//! {"ts":"2026-04-16T12:00:00Z","backend":"openrouter","billing":"metered",
//!  "model":"anthropic/claude-haiku-4-5","input_tokens":234,"output_tokens":512,
//!  "cost_usd":0.0023,"cost_cents":0,"client":"narrative","kind":"output"}
//! ```

use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use crate::plexi_ai::backend::BillingModel;

/// Whether a run is host bookkeeping (`system`) or user-facing work (`output`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    System,
    #[default]
    Output,
}

impl RunKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "system" => Ok(Self::System),
            "output" => Ok(Self::Output),
            other => Err(format!("kind must be 'system' or 'output', got '{other}'")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Output => "output",
        }
    }
}

/// Tags stamped on one brokered run and its ledger row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTags {
    pub client: Option<String>,
    pub kind: RunKind,
}

impl RunTags {
    /// Per-run override wins when it is non-empty. Otherwise `config_client`
    /// (the workspace `[ai] client`) is the client. Kind defaults to `output`.
    pub fn resolve(
        override_client: Option<&str>,
        override_kind: Option<RunKind>,
        config_client: Option<&str>,
    ) -> Self {
        let client = nonempty(override_client).or_else(|| nonempty(config_client));
        Self {
            client,
            kind: override_kind.unwrap_or(RunKind::Output),
        }
    }
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Which tag `summary` groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryBy {
    Client,
    Kind,
}

impl SummaryBy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "client" => Ok(Self::Client),
            "kind" => Ok(Self::Kind),
            other => Err(format!("--by must be 'client' or 'kind', got '{other}'")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Kind => "kind",
        }
    }
}

/// One aggregated bucket from [`summary`].
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerSummaryGroup {
    pub key: Option<String>,
    pub runs: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub wall_ms: Option<u64>,
}

/// Result of `plexi ledger summary`.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerSummary {
    pub by: SummaryBy,
    pub since: Option<String>,
    pub groups: Vec<LedgerSummaryGroup>,
}

impl LedgerSummary {
    /// JSON object. Each group names its key `client` or `kind` to match `by`.
    pub fn to_value(&self) -> serde_json::Value {
        let name = self.by.as_str();
        let groups: Vec<serde_json::Value> = self
            .groups
            .iter()
            .map(|group| {
                serde_json::json!({
                    name: group.key,
                    "runs": group.runs,
                    "input_tokens": token_total_value(group.input_tokens),
                    "output_tokens": token_total_value(group.output_tokens),
                    "cost_usd": group.cost_usd,
                    "wall_ms": group.wall_ms,
                })
            })
            .collect();
        serde_json::json!({
            "by": name,
            "since": self.since,
            "groups": groups,
        })
    }
}

/// One ledger entry — matches the JSON shape written to disk.
///
/// `plugin_id` and `model` are populated for `ai.query` broker calls (#284) so
/// the cost ledger can attribute spend per-plugin and per-model.
#[derive(serde::Serialize)]
pub struct LedgerRow {
    pub ts: String,
    pub backend: String,
    pub billing: &'static str,
    /// Originating plugin id when the call came in via the `ai.query` broker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// Concrete model id resolved by the broker (e.g. "claude-haiku-4-5").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Prompt tokens. A positive count, or `None` when the provider did not
    /// report a usable count. Serialized as that number or the string
    /// `"unknown"`.
    #[serde(serialize_with = "serialize_token_count")]
    pub input_tokens: Option<u32>,
    /// Completion tokens. Same contract as [`Self::input_tokens`].
    #[serde(serialize_with = "serialize_token_count")]
    pub output_tokens: Option<u32>,
    pub cost_usd: Option<f64>,
    /// Cost in USD cents, rounded. `0` for subscription billing or unknown
    /// token counts. The issue (#284) requires this on every broker row.
    pub cost_cents: u64,
    /// Free-form project tag (`narrative`, `du`, `personal`). Null when neither
    /// the run nor `[ai] client` set one. Always serialized so a migrated row
    /// is distinguishable from a row that has not been migrated. An agent run
    /// copies `client_ref` here.
    pub client: Option<String>,
    /// `system` or `output`. Null only on rows migrated from before tags
    /// existed; new rows always set it (`output` when the run did not).
    pub kind: Option<RunKind>,
    /// Wall-clock time of the brokered turn, in milliseconds. Omitted when
    /// the row was written before wall time was tracked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// Agent run that this usage belongs to. Absent on assistant broker rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Head that owned the run (`agent:<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Client tag, or `internal/unallocated` when the run is not billable work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
}

impl LedgerRow {
    /// Construct a ledger row carrying `plugin_id` and concrete `model` — the
    /// shape the `ai.query` broker writes (#284, #383).
    ///
    /// `cost_usd` is the provider's `usage.cost` when the response included
    /// it. Pass `None` when that field was absent (the generation lookup may
    /// fill it later) or for subscription billing; `cost_cents` is `0` then.
    pub fn with_attribution(
        backend_name: &str,
        billing: BillingModel,
        plugin_id: Option<String>,
        model: Option<String>,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        cost_usd: Option<f64>,
    ) -> Self {
        let cost_usd = match billing {
            BillingModel::Metered => cost_usd,
            BillingModel::Subscription => None,
        };

        let cost_cents = cost_usd
            .map(|usd| (usd * 100.0).round().max(0.0) as u64)
            .unwrap_or(0);

        Self {
            ts: chrono::Utc::now().to_rfc3339(),
            backend: backend_name.to_string(),
            billing: match billing {
                BillingModel::Metered => "metered",
                BillingModel::Subscription => "subscription",
            },
            plugin_id,
            model,
            input_tokens: known_tokens(input_tokens),
            output_tokens: known_tokens(output_tokens),
            cost_usd,
            cost_cents,
            client: None,
            kind: Some(RunKind::Output),
            wall_ms: None,
            run_id: None,
            agent_id: None,
            client_ref: None,
            parent_run_id: None,
        }
    }

    /// A run row. Token counts are the usage reported for that run. A zero
    /// count is stored as unknown, the same contract as broker rows. Tags are
    /// the client and the work kind (`system` or `output`). `client_ref` is
    /// copied onto `client`.
    pub fn for_agent_run(
        run_id: &str,
        agent_id: &str,
        client_ref: &str,
        kind: &str,
        parent_run_id: Option<&str>,
        input_tokens: u32,
        output_tokens: u32,
    ) -> Self {
        let client_ref = client_ref.to_string();
        Self {
            ts: chrono::Utc::now().to_rfc3339(),
            backend: "agents".to_string(),
            billing: "metered",
            plugin_id: Some(agent_id.to_string()),
            model: None,
            input_tokens: known_tokens(Some(input_tokens)),
            output_tokens: known_tokens(Some(output_tokens)),
            cost_usd: None,
            cost_cents: 0,
            client: Some(client_ref.clone()),
            kind: Some(RunKind::parse(kind).unwrap_or(RunKind::Output)),
            wall_ms: None,
            run_id: Some(run_id.to_string()),
            agent_id: Some(agent_id.to_string()),
            client_ref: Some(client_ref),
            parent_run_id: parent_run_id.map(str::to_string),
        }
    }

    /// Price a row whose cost was unknown when it was built.
    pub fn set_cost(&mut self, cost_usd: f64) {
        self.cost_usd = Some(cost_usd);
        self.cost_cents = (cost_usd * 100.0).round().max(0.0) as u64;
    }

    /// Stamp the run's tags and measured wall time onto a row.
    pub fn tagged(mut self, tags: RunTags, wall_ms: Option<u64>) -> Self {
        self.client = tags.client;
        self.kind = Some(tags.kind);
        self.wall_ms = wall_ms;
        self
    }
}

fn ledger_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Append `row`, creating the ledger if needed. A missing ledger line is a
/// failure the caller must handle, never a silent zero.
pub fn append_result(row: &LedgerRow) -> Result<(), String> {
    let _guard = ledger_lock();
    let mut line =
        serde_json::to_string(row).map_err(|error| format!("failed to serialize row: {error}"))?;
    line.push('\n');
    let mut file = open_for_append()?;
    // A hand repair or a short write can leave the file without a final
    // newline. Two rows on one line are two rows no cap can read.
    let cut = ends_mid_line(&mut file)
        .map_err(|error| format!("failed to read {}: {error}", ledger_path().display()))?;
    if cut {
        log::warn!("ai ledger: the last line had no newline; starting a new line");
        line.insert(0, '\n');
    }
    file.write_all(line.as_bytes())
        .map_err(|error| format!("failed to write {}: {error}", ledger_path().display()))?;
    log::info!(
        "ai ledger: appended row input_tokens={} output_tokens={} client={} kind={} run_id={} agent_id={} client_ref={}",
        token_log(row.input_tokens),
        token_log(row.output_tokens),
        row.client.as_deref().unwrap_or("(none)"),
        row.kind.map(RunKind::as_str).unwrap_or("(none)"),
        row.run_id.as_deref().unwrap_or("-"),
        row.agent_id.as_deref().unwrap_or("-"),
        row.client_ref.as_deref().unwrap_or("-"),
    );
    Ok(())
}

fn ends_mid_line(file: &mut std::fs::File) -> std::io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    let mut last = [0];
    file.seek(std::io::SeekFrom::End(-1))?;
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

fn open_for_append() -> Result<std::fs::File, String> {
    // Checked before the file is created: a new ledger beside an old-name one
    // would silently orphan its history.
    if let Some(error) = retired_ledger_error() {
        log::error!("plexi_ai ledger: {error}");
        return Err(error);
    }
    let path = ledger_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create dir {}: {error}", parent.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("failed to open {}: {error}", path.display()))
}

/// Whether the ledger would accept a row now. Creates it if it is missing.
pub fn ensure_writable() -> Result<(), String> {
    let _guard = ledger_lock();
    open_for_append().map(|_file| ())
}

/// File name of the AI ledger in the channel profile.
const LEDGER_FILE: &str = "ai-ledger.jsonl";

/// The ledger's name before Plexi 0.1.7 (April 2026). Its rename shim is deleted
/// (stint 1312); a ledger still under this name is reported, never moved.
const RETIRED_LEDGER_FILE: &str = "agent-ledger.jsonl";

pub(crate) fn ledger_path() -> PathBuf {
    crate::config::config_dir().join(LEDGER_FILE)
}

/// The error for a ledger still under its pre-0.1.7 name with no current
/// ledger beside it, or `None`. Reads only.
pub fn retired_ledger_error() -> Option<String> {
    let config_dir = crate::config::config_dir();
    let old_path = config_dir.join(RETIRED_LEDGER_FILE);
    let new_path = config_dir.join(LEDGER_FILE);
    (old_path.exists() && !new_path.exists()).then(|| {
        format!(
            "AI ledger {} uses the name from before Plexi 0.1.7 (April 2026), which Plexi no \
             longer migrates. It was left unchanged. Until it is moved, AI requests are refused \
             and no usage is recorded. Fix: Rename it to {} to keep its history, or delete it.",
            old_path.display(),
            new_path.display()
        )
    })
}

/// Whether the ledger holds the row for agent run `run_id` (stint 1441). A
/// run without its row was never charged, so it must not be handed back as
/// an idempotent success. Errors when the ledger cannot be read, including an
/// old-name ledger that blocks recording.
pub fn has_agent_run_row(run_id: &str) -> Result<bool, String> {
    let _guard = ledger_lock();
    if let Some(error) = retired_ledger_error() {
        return Err(error);
    }
    let path = ledger_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    Ok(text.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|row| {
                row.get("run_id")
                    .and_then(|v| v.as_str())
                    .map(|id| id == run_id)
            })
            .unwrap_or(false)
    }))
}

/// Fill `cost_usd` on the row whose `ts` matches, when that field is still
/// null. Other lines are left byte-for-byte. Returns whether a row was
/// patched; a row that already has a cost is left alone. An I/O failure is an
/// error, so a known cost is never lost silently.
pub fn fill_cost(path: &Path, ts: &str, cost_usd: f64) -> Result<bool, String> {
    if !cost_usd.is_finite() || cost_usd < 0.0 {
        log::warn!("plexi_ai ledger: refusing to fill non-finite cost {cost_usd}");
        return Ok(false);
    }
    let _guard = ledger_lock();
    let data = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let mut changed = false;
    let mut out = String::with_capacity(data.len() + 16);
    for line in data.split_inclusive('\n') {
        if !changed {
            if let Some(patched) = patch_null_cost_line(line, ts, cost_usd) {
                out.push_str(&patched);
                changed = true;
                continue;
            }
        }
        out.push_str(line);
    }
    if !changed {
        log::info!("ai ledger: no null-cost row matched ts={ts}");
        return Ok(false);
    }
    let tmp = path.with_extension("jsonl.cost");
    std::fs::write(&tmp, &out)
        .map_err(|error| format!("failed to write {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed to replace {}: {error}", path.display())
    })?;
    log::info!("ai ledger: filled cost_usd={cost_usd} on row ts={ts}");
    Ok(true)
}

/// Replace a null `cost_usd` on the line with this `ts`. `None` when the
/// line is a different row, already priced, or not the compact shape the
/// ledger writer emits.
fn patch_null_cost_line(line: &str, ts: &str, cost_usd: f64) -> Option<String> {
    let (body, newline) = line
        .strip_suffix('\n')
        .map(|body| (body, true))
        .unwrap_or((line, false));
    if body.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if value.get("ts").and_then(|v| v.as_str()) != Some(ts) {
        return None;
    }
    if !value.get("cost_usd").is_some_and(|v| v.is_null()) {
        return None;
    }
    let needle = "\"cost_usd\":null,\"cost_cents\":0";
    if !body.contains(needle) {
        log::warn!("plexi_ai ledger: null-cost row ts={ts} was not in the compact writer shape");
        return None;
    }
    let cost_json = serde_json::to_string(&cost_usd).ok()?;
    let cents = (cost_usd * 100.0).round().max(0.0) as u64;
    let mut updated = body.replacen(
        needle,
        &format!("\"cost_usd\":{cost_json},\"cost_cents\":{cents}"),
        1,
    );
    if newline {
        updated.push('\n');
    }
    Some(updated)
}

/// Aggregate ledger rows. Missing tag keys count as null. Token, cost, and
/// wall totals are null when no row in the group recorded that field.
/// `since` is a `YYYY-MM-DD` or RFC3339 lower bound compared against `ts`.
pub fn summary(by: SummaryBy, since: Option<&str>) -> Result<LedgerSummary, String> {
    if let Some(since) = since {
        validate_since(since)?;
    }
    if let Some(error) = retired_ledger_error() {
        return Err(error);
    }
    let path = ledger_path();
    let data = match std::fs::read_to_string(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(format!("failed to read AI ledger {}: {e}", path.display()));
        }
    };

    let mut groups: Vec<LedgerSummaryGroup> = Vec::new();
    for line in data.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(e) => {
                log::warn!("plexi_ai ledger: skipping malformed line during summary: {e}");
                continue;
            }
        };
        let ts = value.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(since) = since {
            if ts.as_bytes() < since.as_bytes() {
                continue;
            }
        }
        let key = match by {
            SummaryBy::Client => tag_key(&value, "client"),
            SummaryBy::Kind => tag_key(&value, "kind"),
        };
        let idx = groups
            .iter()
            .position(|group| group.key == key)
            .unwrap_or_else(|| {
                groups.push(LedgerSummaryGroup {
                    key,
                    runs: 0,
                    input_tokens: None,
                    output_tokens: None,
                    cost_usd: None,
                    wall_ms: None,
                });
                groups.len() - 1
            });
        let group = &mut groups[idx];
        group.runs = group.runs.saturating_add(1);
        add_u64(
            &mut group.input_tokens,
            json_token_count(value.get("input_tokens")),
        );
        add_u64(
            &mut group.output_tokens,
            json_token_count(value.get("output_tokens")),
        );
        if let Some(cost) = value.get("cost_usd").and_then(serde_json::Value::as_f64) {
            group.cost_usd = Some(group.cost_usd.unwrap_or(0.0) + cost);
        }
        add_u64(&mut group.wall_ms, json_u64(value.get("wall_ms")));
    }
    groups.sort_by(|left, right| match (&left.key, &right.key) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(left), Some(right)) => left.cmp(right),
    });
    log::info!(
        "ai ledger: summary by={} since={} groups={}",
        by.as_str(),
        since.unwrap_or(""),
        groups.len()
    );
    Ok(LedgerSummary {
        by,
        since: since.map(str::to_string),
        groups,
    })
}

fn validate_since(since: &str) -> Result<(), String> {
    let bytes = since.as_bytes();
    let date_ok = bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && (bytes.len() == 10 || bytes[10] == b'T' || bytes[10] == b' ');
    if date_ok {
        Ok(())
    } else {
        Err(format!(
            "--since must be YYYY-MM-DD or an RFC3339 timestamp, got '{since}'"
        ))
    }
}

fn tag_key(value: &serde_json::Value, field: &str) -> Option<String> {
    match value.get(field) {
        Some(serde_json::Value::String(text)) => nonempty(Some(text)),
        _ => None,
    }
}

/// A measured token count. `"unknown"`, JSON null, a missing field, and
/// numeric `0` do not add into a group total. Wall time uses [`json_u64`]
/// because a measured `0` is a real duration.
fn json_token_count(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    let count = match value {
        serde_json::Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n as u64)
        }),
        serde_json::Value::String(text) if text == "unknown" => None,
        _ => None,
    };
    count.filter(|count| *count > 0)
}

fn token_total_value(value: Option<u64>) -> serde_json::Value {
    match value {
        Some(count) if count > 0 => serde_json::Value::from(count),
        _ => serde_json::Value::String("unknown".to_string()),
    }
}

/// Positive counts stay numbers. `None` and `Some(0)` are the literal
/// `"unknown"` so a row never persists a zero token count.
fn known_tokens(value: Option<u32>) -> Option<u32> {
    match value {
        Some(count) if count > 0 => Some(count),
        _ => None,
    }
}

fn serialize_token_count<S: serde::Serializer>(
    value: &Option<u32>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(count) if *count > 0 => serializer.serialize_u32(*count),
        _ => serializer.serialize_str("unknown"),
    }
}

fn token_log(value: Option<u32>) -> String {
    match value {
        Some(count) if count > 0 => count.to_string(),
        _ => "unknown".to_string(),
    }
}

fn json_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n as u64)
    })
}

fn add_u64(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

// ── Budget enforcement ────────────────────────────────────────────────────────

/// Summary of AI spend for a single calendar day (UTC).
pub struct DailySpend {
    /// Total spend across all plugins today, in USD.
    pub global_usd: f64,
    /// Per-plugin spend today, keyed by plugin_id, in USD.
    pub per_plugin: HashMap<String, f64>,
}

/// Read today's ledger and compute total spend. O(n) scan, run at every spend
/// admission. A missing ledger is zero spend. Anything that leaves today's
/// total unknown is an error, so the caller refuses to spend: a read failure,
/// or a damaged line that could be one of today's rows. Rows are in append
/// order, so a damaged line before a row from an earlier day is not.
pub fn today_spend() -> Result<DailySpend, String> {
    let today = chrono::Utc::now().date_naive();
    let path = ledger_path();
    let mut spend = DailySpend {
        global_usd: 0.0,
        per_plugin: HashMap::new(),
    };
    let data = match std::fs::read_to_string(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(spend),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };

    let mut damaged_line: Option<usize> = None;
    for (index, line) in data.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((day, plugin_id, cost)) = spend_of_line(line) else {
            damaged_line.get_or_insert(index + 1);
            continue;
        };
        if day < today {
            damaged_line = None;
        } else if day == today {
            spend.global_usd += cost;
            if let Some(plugin_id) = plugin_id {
                *spend.per_plugin.entry(plugin_id).or_insert(0.0) += cost;
            }
        }
    }
    match damaged_line {
        Some(line) => Err(format!(
            "line {line} of {} is damaged, so today's AI spend is unknown. Fix: repair or remove that line.",
            path.display()
        )),
        None => Ok(spend),
    }
}

/// The UTC day, plugin and cost of one ledger line, or `None` when the line
/// cannot be accounted for. An unpriced row costs zero.
fn spend_of_line(line: &str) -> Option<(chrono::NaiveDate, Option<String>, f64)> {
    let row: serde_json::Value = serde_json::from_str(line).ok()?;
    let ts = chrono::DateTime::parse_from_rfc3339(row.get("ts")?.as_str()?).ok()?;
    let cost = match row.get("cost_usd") {
        None | Some(serde_json::Value::Null) => 0.0,
        Some(value) => value.as_f64().filter(|cost| *cost >= 0.0)?,
    };
    let plugin_id = row
        .get("plugin_id")
        .and_then(|id| id.as_str())
        .map(str::to_string);
    Some((ts.with_timezone(&chrono::Utc).date_naive(), plugin_id, cost))
}

#[cfg(test)]
mod ledger_tests {
    //! Wire-shape tests for the v3.3 broker ledger row (#284, #383).
    use super::*;

    #[test]
    fn ai_query_appends_agent_turn_to_ledger_row_shape() {
        let cost_usd: f64 = 0.0049;
        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("test-app".to_string()),
            Some("anthropic/claude-haiku-4-5".to_string()),
            Some(1_000),
            Some(2_000),
            Some(0.05), // $0.05 → 5 cents
        );

        assert_eq!(row.plugin_id.as_deref(), Some("test-app"));
        assert_eq!(row.model.as_deref(), Some("anthropic/claude-haiku-4-5"));
        assert_eq!(row.input_tokens, Some(1_000));
        assert_eq!(row.output_tokens, Some(2_000));
        assert_eq!(row.cost_cents, 5, "cost_cents must be 5 for $0.05 input");
        assert_eq!(row.billing, "metered");

        let line = serde_json::to_string(&row).expect("serialise ledger row");
        for needle in [
            r#""backend":"openrouter""#,
            r#""plugin_id":"test-app""#,
            r#""model":"anthropic/claude-haiku-4-5""#,
            r#""input_tokens":1000"#,
            r#""output_tokens":2000"#,
            r#""cost_cents":"#,
        ] {
            assert!(
                line.contains(needle),
                "ledger row missing `{needle}`: {line}"
            );
        }

        let _ = cost_usd;
    }

    #[test]
    fn missing_cost_produces_zero_cents() {
        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("test-app".to_string()),
            Some("anthropic/claude-haiku-4-5".to_string()),
            Some(100),
            Some(200),
            None,
        );
        assert_eq!(row.cost_cents, 0, "missing cost must produce cost_cents=0");
        assert!(
            row.cost_usd.is_none(),
            "missing cost must produce null cost_usd"
        );
    }

    #[test]
    fn row_without_attribution_omits_plugin_id_and_model() {
        let row = LedgerRow::with_attribution(
            "ollama",
            BillingModel::Subscription,
            None,
            None,
            None,
            None,
            None,
        );
        let line = serde_json::to_string(&row).expect("serialise");
        assert!(
            !line.contains("\"plugin_id\""),
            "row must not include plugin_id when None: {line}"
        );
        assert!(
            !line.contains("\"model\""),
            "row must not include model when None: {line}"
        );
        assert!(
            line.contains(r#""cost_cents":0"#),
            "subscription row must report cost_cents=0: {line}"
        );
    }

    #[test]
    fn today_spend_is_zero_on_a_missing_ledger() {
        let (_dir, _guard) = isolated_ledger();
        assert_eq!(today_spend().unwrap().global_usd, 0.0);
    }

    /// A damaged line may hide one of today's charges, unless a later row
    /// proves it belongs to an earlier day.
    #[test]
    fn a_damaged_line_that_could_be_todays_charge_makes_spend_unknown() {
        let (_dir, _guard) = isolated_ledger();
        let old = r#"{"ts":"2026-04-09T12:00:00Z","cost_usd":5.0}"#;
        let now = chrono::Utc::now().to_rfc3339();
        let today = format!(r#"{{"ts":"{now}","plugin_id":"app1","cost_usd":0.25}}"#);
        std::fs::write(ledger_file(), format!("not json\n{old}\n{today}\n")).unwrap();
        let spend = today_spend().expect("the damaged line predates an old row");
        assert_eq!(spend.global_usd, 0.25);
        assert_eq!(spend.per_plugin["app1"], 0.25);
        for damaged in [
            &today[..today.len() - 4],
            r#"{"cost_usd":0.1}"#,
            &format!(r#"{{"ts":"{now}","cost_usd":-1.0}}"#),
            &format!(r#"{{"ts":"{now}","cost_usd":"lots"}}"#),
        ] {
            std::fs::write(ledger_file(), format!("{old}\n{damaged}\n{today}\n")).unwrap();
            let error = today_spend().err().expect("spend is unknown");
            assert!(error.contains("line 2 of"), "{damaged}: {error}");
        }
    }

    fn isolated_ledger() -> (tempfile::TempDir, crate::config::TestProfileDirGuard) {
        let dir = tempfile::TempDir::new().expect("temp profile dir");
        let guard = crate::config::set_test_profile_dir(dir.path().to_path_buf());
        (dir, guard)
    }

    fn ledger_file() -> std::path::PathBuf {
        crate::config::config_dir().join("ai-ledger.jsonl")
    }

    /// A row appended after an unterminated line starts its own line, so
    /// neither charge is lost.
    #[test]
    fn a_row_after_a_line_without_a_newline_starts_its_own_line() {
        let (_dir, _guard) = isolated_ledger();
        let now = chrono::Utc::now().to_rfc3339();
        let repaired = format!(r#"{{"ts":"{now}","plugin_id":"app1","cost_usd":0.25}}"#);
        let row = || {
            LedgerRow::with_attribution(
                "openrouter",
                BillingModel::Metered,
                Some("app1".to_string()),
                None,
                None,
                None,
                Some(0.5),
            )
        };
        std::fs::write(ledger_file(), &repaired).unwrap();
        append_result(&row()).unwrap();
        append_result(&row()).unwrap();
        let text = std::fs::read_to_string(ledger_file()).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(!text.contains("\n\n"), "{text}");
        assert_eq!(today_spend().unwrap().per_plugin["app1"], 1.25);
    }

    #[test]
    fn run_tags_persist_on_the_ledger_row() {
        let (_dir, _guard) = isolated_ledger();
        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            Some(194),
            Some(12),
            Some(0.5),
        )
        .tagged(
            RunTags {
                client: Some("narrative".to_string()),
                kind: RunKind::Output,
            },
            Some(1500),
        );
        append_result(&row).unwrap();
        let text = std::fs::read_to_string(ledger_file()).expect("ledger");
        let value: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(value["client"], "narrative");
        assert_eq!(value["kind"], "output");
        assert_eq!(value["input_tokens"], 194);
        assert_eq!(value["output_tokens"], 12);
        assert_eq!(value["cost_usd"], 0.5);
        assert_eq!(value["wall_ms"], 1500);
        assert_eq!(value["cost_cents"], 50);
    }

    #[test]
    fn run_tag_defaults_apply() {
        let from_config = RunTags::resolve(None, None, Some("narrative"));
        assert_eq!(from_config.client.as_deref(), Some("narrative"));
        assert_eq!(from_config.kind, RunKind::Output);

        let overridden = RunTags::resolve(Some(" du "), Some(RunKind::System), Some("narrative"));
        assert_eq!(overridden.client.as_deref(), Some("du"));
        assert_eq!(overridden.kind, RunKind::System);

        let blank = RunTags::resolve(Some("  "), None, Some("personal"));
        assert_eq!(blank.client.as_deref(), Some("personal"));
        assert_eq!(blank.kind, RunKind::Output);

        let unset = RunTags::resolve(None, None, None);
        assert!(unset.client.is_none());
        assert_eq!(unset.kind, RunKind::Output);

        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(row.client.is_none());
        assert_eq!(row.kind, Some(RunKind::Output));
        assert!(row.wall_ms.is_none());

        let mut base = crate::config::AiConfig {
            client: Some("narrative".to_string()),
            ..Default::default()
        };
        base.overlay(crate::config::AiConfig::default());
        assert_eq!(base.client.as_deref(), Some("narrative"));
        let mut incoming = crate::config::AiConfig::default();
        incoming.client = Some("du".to_string());
        base.overlay(incoming);
        assert_eq!(
            RunTags::resolve(None, None, base.client.as_deref())
                .client
                .as_deref(),
            Some("du")
        );
        assert!(SummaryBy::parse("client").is_ok());
        assert!(SummaryBy::parse("kind").is_ok());
        assert!(SummaryBy::parse("app").is_err());
    }

    #[test]
    fn summary_aggregates_by_client_and_honors_since() {
        let (_dir, _guard) = isolated_ledger();
        let lines = [
            r#"{"ts":"2025-12-31T23:00:00Z","backend":"openrouter","billing":"metered","input_tokens":9,"output_tokens":9,"cost_usd":9.0,"cost_cents":900,"client":"personal","kind":"output","wall_ms":9}"#,
            r#"{"ts":"2026-01-01T00:00:00Z","backend":"openrouter","billing":"metered","input_tokens":10,"output_tokens":4,"cost_usd":0.25,"cost_cents":25,"client":"narrative","kind":"output","wall_ms":100}"#,
            r#"{"ts":"2026-01-02T00:00:00Z","backend":"openrouter","billing":"metered","input_tokens":5,"output_tokens":1,"cost_usd":0.5,"cost_cents":50,"client":"narrative","kind":"output","wall_ms":50}"#,
            r#"{"ts":"2026-01-02T01:00:00Z","backend":"openrouter","billing":"metered","input_tokens":null,"output_tokens":null,"cost_usd":0.25,"cost_cents":25,"client":"du","kind":"system"}"#,
            r#"{"ts":"2026-01-03T00:00:00Z","backend":"openrouter","billing":"metered","input_tokens":3,"output_tokens":1,"cost_usd":0.25,"cost_cents":25,"client":null,"kind":null}"#,
        ];
        std::fs::write(ledger_file(), lines.join("\n") + "\n").unwrap();

        let report = summary(SummaryBy::Client, Some("2026-01-01")).expect("summary");
        assert_eq!(report.groups.len(), 3);
        let du = &report.groups[0];
        assert_eq!(du.key.as_deref(), Some("du"));
        assert_eq!(du.runs, 1);
        assert!(du.input_tokens.is_none());
        assert!(du.output_tokens.is_none());
        assert_eq!(du.cost_usd, Some(0.25));
        assert!(du.wall_ms.is_none(), "untracked wall time stays null");
        let narrative = &report.groups[1];
        assert_eq!(narrative.key.as_deref(), Some("narrative"));
        assert_eq!(narrative.runs, 2);
        assert_eq!(narrative.input_tokens, Some(15));
        assert_eq!(narrative.output_tokens, Some(5));
        assert_eq!(narrative.cost_usd, Some(0.75));
        assert_eq!(narrative.wall_ms, Some(150));
        let untagged = &report.groups[2];
        assert!(untagged.key.is_none());
        assert_eq!(untagged.runs, 1);
        assert_eq!(untagged.input_tokens, Some(3));

        let value = report.to_value();
        assert_eq!(value["by"], "client");
        assert_eq!(value["since"], "2026-01-01");
        assert_eq!(value["groups"][1]["client"], "narrative");
        assert_eq!(value["groups"][1]["runs"], 2);
        assert_eq!(value["groups"][1]["input_tokens"], 15);
        assert_eq!(value["groups"][0]["input_tokens"], "unknown");
        assert_eq!(value["groups"][0]["output_tokens"], "unknown");
        assert_eq!(value["groups"][0]["wall_ms"], serde_json::Value::Null);

        let by_kind = summary(SummaryBy::Kind, Some("2026-01-01")).expect("kind summary");
        assert_eq!(by_kind.groups[0].key.as_deref(), Some("output"));
        assert_eq!(by_kind.groups[0].runs, 2);
        assert_eq!(by_kind.groups[1].key.as_deref(), Some("system"));
        assert_eq!(by_kind.groups[1].runs, 1);
        assert!(by_kind.groups[2].key.is_none());
        assert!(summary(SummaryBy::Client, Some("yesterday")).is_err());
    }

    /// Stint 1312: the `agent-ledger.jsonl` rename is deleted. A ledger still
    /// under the old name, with no current ledger beside it, stops appends and
    /// summaries with an error naming both files and the fix. Nothing renames
    /// or rewrites it, and no new ledger is started that would orphan it.
    #[test]
    fn pre_october_ledger_name_is_a_loud_error_and_is_never_moved() {
        let (_dir, _guard) = isolated_ledger();
        let old = crate::config::config_dir().join("agent-ledger.jsonl");
        let original = "{\"ts\":\"2026-09-01T00:00:00Z\",\"backend\":\"openrouter\",\"cost_usd\":0.5,\"cost_cents\":50}\n";
        std::fs::write(&old, original).unwrap();
        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            None,
            None,
            Some(1),
            Some(1),
            Some(0.1),
        );

        let appended = append_result(&row).expect_err("an old-name ledger must stop the append");
        let summarized = match summary(SummaryBy::Client, None) {
            Ok(report) => panic!("an old-name ledger must stop the summary: {report:?}"),
            Err(error) => error,
        };
        let budget = crate::plexi_ai::spend::reserve(
            "app1",
            crate::plexi_ai::spend::Caller::Plugin,
            &crate::config::AiConfig::default(),
        )
        .err()
        .expect("an unmetered ledger must refuse AI calls");
        assert_eq!(budget.code(), "ledger_unavailable");
        for message in [appended, summarized, budget.to_string()] {
            assert!(message.contains(&old.display().to_string()), "{message}");
            assert!(
                message.contains(&ledger_file().display().to_string()),
                "{message}"
            );
            assert!(message.contains("left unchanged"), "{message}");
            assert!(message.contains("AI requests are refused"), "{message}");
            assert!(message.contains("before Plexi 0.1.7"), "{message}");
            assert!(
                message.contains("Rename"),
                "the fix names the rename: {message}"
            );
        }
        assert_eq!(std::fs::read_to_string(&old).unwrap(), original);
        assert!(
            !ledger_file().exists(),
            "no new ledger may orphan the old one"
        );
    }

    /// Stint 1312: the null-tag rewrite is deleted. A row written before run
    /// tags existed is read as it is: a missing `client` or `kind` counts as
    /// null, and neither a summary nor an append rewrites an earlier line.
    #[test]
    fn untagged_rows_count_as_null_and_are_never_rewritten() {
        let (_dir, _guard) = isolated_ledger();
        let original = "\
{\"ts\":\"2026-04-16T12:00:00Z\",\"backend\":\"openrouter\",\"billing\":\"metered\",\"input_tokens\":234,\"output_tokens\":512,\"cost_usd\":0.5,\"cost_cents\":50}\n";
        std::fs::write(ledger_file(), original).unwrap();

        let report = summary(SummaryBy::Client, None).expect("summary");
        assert_eq!(report.groups.len(), 1, "{report:?}");
        assert!(report.groups[0].key.is_none(), "{report:?}");
        assert_eq!(report.groups[0].runs, 1);
        assert_eq!(report.groups[0].input_tokens, Some(234));
        assert_eq!(std::fs::read_to_string(ledger_file()).unwrap(), original);

        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            None,
            None,
            Some(1),
            Some(1),
            Some(0.1),
        );
        append_result(&row).expect("append");
        let text = std::fs::read_to_string(ledger_file()).unwrap();
        assert!(
            text.starts_with(original),
            "an append must leave earlier lines byte for byte: {text}"
        );
    }

    #[test]
    fn fill_cost_patches_only_the_matching_null_row() {
        let (_dir, _guard) = isolated_ledger();
        let missing = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            Some(3463),
            Some(14),
            None,
        );
        let priced = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            Some(10),
            Some(4),
            Some(0.5),
        );
        append_result(&missing).unwrap();
        append_result(&priced).unwrap();
        let before = std::fs::read_to_string(ledger_file()).unwrap();
        let priced_line = before.lines().nth(1).unwrap().to_string();
        assert!(fill_cost(&ledger_file(), &missing.ts, 0.021).unwrap());
        let after = std::fs::read_to_string(ledger_file()).unwrap();
        let mut lines = after.lines();
        let filled = lines.next().unwrap();
        assert!(
            filled.contains(r#""input_tokens":3463"#)
                && filled.contains(r#""output_tokens":14"#)
                && filled.contains(r#""cost_usd":0.021"#)
                && filled.contains(r#""cost_cents":2"#),
            "null cost must be filled in place: {filled}"
        );
        assert_eq!(
            lines.next().unwrap(),
            priced_line,
            "a row that already has a cost must keep its bytes"
        );
        assert!(!fill_cost(&ledger_file(), &missing.ts, 9.0).unwrap());
        assert_eq!(std::fs::read_to_string(ledger_file()).unwrap(), after);
    }

    #[test]
    fn zero_token_counts_serialize_as_unknown_and_do_not_sum() {
        let row = LedgerRow::with_attribution(
            "openrouter",
            BillingModel::Metered,
            Some("assistant".to_string()),
            Some("xiaomi/mimo-v2.5".to_string()),
            Some(0),
            Some(0),
            None,
        );
        assert!(row.input_tokens.is_none());
        assert!(row.output_tokens.is_none());
        let line = serde_json::to_string(&row).expect("serialise");
        assert!(
            line.contains(r#""input_tokens":"unknown""#)
                && line.contains(r#""output_tokens":"unknown""#),
            "a zero count must be the literal unknown: {line}"
        );
        assert!(
            !line.contains(r#""input_tokens":0"#) && !line.contains(r#""input_tokens":null"#),
            "a row must not persist a zero or null token count: {line}"
        );

        let (_dir, _guard) = isolated_ledger();
        let lines = [
            r#"{"ts":"2026-02-01T00:00:00Z","backend":"openrouter","billing":"metered","input_tokens":10,"output_tokens":4,"cost_usd":0.1,"cost_cents":10,"client":"narrative","kind":"output","wall_ms":0}"#,
            r#"{"ts":"2026-02-01T01:00:00Z","backend":"openrouter","billing":"metered","input_tokens":"unknown","output_tokens":"unknown","cost_usd":0.1,"cost_cents":10,"client":"narrative","kind":"output"}"#,
            r#"{"ts":"2026-02-01T02:00:00Z","backend":"openrouter","billing":"metered","input_tokens":0,"output_tokens":0,"cost_usd":0.1,"cost_cents":10,"client":"narrative","kind":"output"}"#,
            r#"{"ts":"2026-02-01T03:00:00Z","backend":"openrouter","billing":"metered","input_tokens":"unknown","output_tokens":"unknown","cost_usd":null,"cost_cents":0,"client":"du","kind":"output"}"#,
        ];
        std::fs::write(ledger_file(), lines.join("\n") + "\n").unwrap();
        let report = summary(SummaryBy::Client, None).expect("summary");
        let narrative = report
            .groups
            .iter()
            .find(|group| group.key.as_deref() == Some("narrative"))
            .expect("narrative");
        assert_eq!(narrative.runs, 3);
        assert_eq!(narrative.input_tokens, Some(10));
        assert_eq!(narrative.output_tokens, Some(4));
        assert_eq!(
            narrative.wall_ms,
            Some(0),
            "a measured wall time of 0 is a duration"
        );
        let du = report
            .groups
            .iter()
            .find(|group| group.key.as_deref() == Some("du"))
            .expect("du");
        assert_eq!(du.runs, 1);
        assert!(du.input_tokens.is_none());
        assert!(du.output_tokens.is_none());
        let value = report.to_value();
        let du_json = value["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|group| group["client"] == "du")
            .unwrap();
        assert_eq!(du_json["input_tokens"], "unknown");
        assert_eq!(du_json["output_tokens"], "unknown");
    }
}

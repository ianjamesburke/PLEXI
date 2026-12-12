//! Picker reducer: the one state machine behind every picker surface.
//!
//! Pure and egui-free. `HostModel` holds one [`PickerState`] per [`PickerId`];
//! [`PickerCommand`]s go in through `HostAction::Picker` and
//! [`PickerEffect`]s come out through `HostEffect::Picker`. Sources (host code
//! outside the model) answer `Query` with rows; `Activate` is resolved by the
//! stop's source, never here. Design: `docs/palette-picker.md`.
//!
//! Rules this module enforces:
//! - No key command edits the query. Only `QueryEdited`, sent by the text
//!   field, changes it.
//! - Selection is a row key, never an index. It follows the row across
//!   re-ranks; when the selected row disappears nothing is selected until the
//!   person moves.
//! - Rows from an older generation are dropped. Switching stops keeps the
//!   query and re-emits `Query`.
//! - Every command binds where it sits in the input stream: a pointer hit to
//!   the stamp of the rows it was painted from, a key to the state the
//!   commands before it left. An Enter waiting on its query's answer is
//!   frozen once and runs at most once.
//! - Actions never run here.
//! - A row with fields collects them before it activates: Enter moves into
//!   them, field edits never touch the query, and Back returns to the rows
//!   (or closes a form opened on its own). The last Enter asks the row's
//!   runner to check the values; a refusal stays in the form with its
//!   reason, and only an accepted form activates.
//! - A preview answer for a row that is no longer selected is dropped.
//! - An answer is cut to its best `MAX_SOURCE_ROWS` rows after ranking.

/// Which picker a command addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PickerId {
    /// The Cmd+P palette.
    Palette,
}

impl PickerId {
    fn stops(self) -> &'static [Stop] {
        match self {
            PickerId::Palette => PALETTE_STOPS,
        }
    }
}

/// How a stop orders the rows its source returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankingPreset {
    /// Pinned rows first. Every group stays one contiguous run so a header
    /// sits on its own rows. An empty query keeps group order and source
    /// order inside a group. A typed query orders groups by their best
    /// member's score (group order breaks ties), then rows by score, so a
    /// direct match in a later group is never buried under an incidental
    /// match in an earlier one.
    Grouped,
    /// Filename match rank, then match score, usage (picks, then latest
    /// pick), and newest modified. An empty query scores nothing, so usage leads.
    Usage,
    /// Match tier (`group_rank`) first, then score where the source sets one,
    /// then waiting on you, then most recent interaction.
    Attention,
}

/// The order `RankingPreset::Usage` sorts by, as a key: lower sorts first.
/// A source that must cut its answer to `MAX_SOURCE_ROWS` cuts by this same
/// key, so the reducer and the source never disagree on the top rows.
pub fn usage_rank_key(
    file_match: Option<FileMatchRank>,
    score: Option<i64>,
    usage: Option<UsageEntry>,
    modified: Option<u64>,
) -> impl Ord {
    use std::cmp::Reverse;
    (
        Reverse(file_match),
        Reverse(score),
        Reverse(usage.map(|u| (u.count, u.last_pick))),
        Reverse(modified),
    )
}

/// How a query matches the filename, before recency and usage are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileMatchRank {
    exact_name_or_stem: bool,
    basename_tier: u8,
    depth: std::cmp::Reverse<usize>,
    unmatched_prefix_tail: std::cmp::Reverse<usize>,
}

impl FileMatchRank {
    pub fn new(
        exact_name_or_stem: bool,
        basename_tier: u8,
        depth: usize,
        unmatched_prefix_tail: usize,
    ) -> Self {
        Self {
            exact_name_or_stem,
            basename_tier,
            depth: std::cmp::Reverse(depth),
            unmatched_prefix_tail: std::cmp::Reverse(unmatched_prefix_tail),
        }
    }
}

/// How often and how lately the person picked a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageEntry {
    pub count: u32,
    pub last_pick: u64,
}

/// Which pictograph a stop wears in the search box's scope icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopIcon {
    Commands,
    Files,
    Agents,
}

/// One stop of a picker: data defined in code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    pub id: &'static str,
    pub icon: StopIcon,
    /// Scope name: the icon's tooltip and accessible name, and the Tab hint.
    pub label: &'static str,
    /// Source that answers this stop's `Query`.
    pub source: &'static str,
    pub ranking: RankingPreset,
    /// Text field placeholder.
    pub placeholder: &'static str,
    /// Shown when an answer has no rows.
    pub empty_text: &'static str,
    /// Shown while an answer is [`Coverage::Partial`].
    pub progress_text: &'static str,
    /// The stop shows the selected row's preview beside the results.
    pub preview: bool,
}

/// Source id of the palette's Commands stop.
pub const COMMANDS_SOURCE: &str = "commands";

/// Source id of the palette's Files stop.
pub const FILES_SOURCE: &str = "files";

/// Source id of the palette's Agents stop.
pub const AGENTS_SOURCE: &str = "agents";

/// The palette's stops, in Tab order.
pub const PALETTE_STOPS: &[Stop] = &[
    Stop {
        id: "commands",
        icon: StopIcon::Commands,
        label: "Commands",
        source: COMMANDS_SOURCE,
        ranking: RankingPreset::Grouped,
        placeholder: "Jump to context or launch plugin...",
        empty_text: "No matching contexts or plugins",
        progress_text: "Loading\u{2026}",
        preview: false,
    },
    Stop {
        id: "files",
        icon: StopIcon::Files,
        label: "Files",
        source: FILES_SOURCE,
        ranking: RankingPreset::Usage,
        placeholder: "Find a file in this context...",
        empty_text: "No matching files",
        progress_text: "Indexing files\u{2026}",
        preview: true,
    },
    Stop {
        id: AGENTS_SOURCE,
        icon: StopIcon::Agents,
        label: "Agents",
        source: AGENTS_SOURCE,
        ranking: RankingPreset::Attention,
        placeholder: "Search agents...",
        empty_text: "No matching agents",
        progress_text: "Loading agents\u{2026}",
        preview: true,
    },
];

/// The most rows one answer shows; ranking decides which.
pub const MAX_SOURCE_ROWS: usize = 250;

/// A row's identity: `<source id>:<stable id>`, split on the first `:`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RowKey(String);

impl RowKey {
    pub fn new(source: &str, stable_id: &str) -> Self {
        Self(format!("{source}:{stable_id}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn source(&self) -> &str {
        self.0.split_once(':').map_or(self.0.as_str(), |(s, _)| s)
    }

    /// The id within its source; tests read activations by it.
    pub fn stable_id(&self) -> &str {
        self.0.split_once(':').map_or("", |(_, id)| id)
    }
}

/// One thing a row can do. The first action of a row is Enter's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowAction {
    pub id: &'static str,
    pub label: &'static str,
    pub chord: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttentionRank {
    pub waiting_on_you: bool,
    pub last_interaction_at: u64,
}

/// A result row. Holds no egui types or host enums.
#[derive(Debug, Clone, PartialEq)]
pub struct PickerRow {
    pub key: RowKey,
    pub title: String,
    pub secondary: String,
    pub chips: Vec<&'static str>,
    /// Section header text; rows of one group are kept contiguous.
    pub group: &'static str,
    /// Group order: lower first.
    pub group_rank: u32,
    /// Match score from `search::score_candidate`, higher is better. `None`
    /// for an empty query or a row that matched without a score.
    pub score: Option<i64>,
    /// Filename and depth preferences used by the Files stop.
    pub file_match: Option<FileMatchRank>,
    /// Pinned rows lead the list whatever the query.
    pub pinned: bool,
    /// When set the row stays listed, shows the reason and refuses Enter.
    pub unavailable: Option<std::borrow::Cow<'static, str>>,
    pub actions: Vec<RowAction>,
    pub attention: Option<AttentionRank>,
    /// How often and how lately this row was picked (`RankingPreset::Usage`).
    pub usage: Option<UsageEntry>,
    /// Last modification, unix seconds (`RankingPreset::Usage`).
    pub modified: Option<u64>,
    /// What the preview half shows for this row, on a stop with a preview.
    pub preview: Option<PreviewRef>,
    /// Ready content from the source's snapshot, refreshed even when selection stays on this row.
    pub inline_preview: Option<PreviewBody>,
    /// The arguments Enter collects, in order, before the row's first
    /// action runs with them. Empty runs at once.
    pub fields: Vec<PickerField>,
}

/// One argument a row collects before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerField {
    pub label: String,
    /// Tab asks the row's runner to complete the value
    /// (`PickerEffect::CompleteField`) instead of moving to the next field.
    pub completes: bool,
}

impl PickerField {
    pub fn text(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            completes: false,
        }
    }

    pub fn completing(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            completes: true,
        }
    }
}

/// A row's preview reference: the kind its source loads. The painter draws
/// by kind and never guesses from a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewRef {
    Text,
    Image,
    /// No preview, with the one dim line that says why.
    Unsupported(&'static str),
}

impl PreviewBody {
    /// Text with no syntax color.
    #[must_use]
    pub fn plain_text(text: String, truncated: bool) -> Self {
        Self::Text {
            text,
            truncated,
            language: None,
            spans: Vec::new(),
        }
    }
}

/// A loaded preview. An image's pixels stay with the host that uploaded
/// them; the reducer keeps only what it needs to lay them out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewBody {
    Text {
        text: String,
        truncated: bool,
        /// The syntax the worker highlighted with; `None` is plain text.
        language: Option<&'static str>,
        /// Spans per `\n`-split line of `text`; empty is plain.
        spans: Vec<Vec<crate::highlight::HighlightSpan>>,
    },
    Image {
        width: u32,
        height: u32,
    },
    /// One dim line in place of a body: binary, too large, timed out, or a
    /// failed read.
    Note(String),
}

/// The preview of one row: loading, or what loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewStatus {
    Loading,
    Ready(PreviewBody),
}

/// The snapshot a presented row belongs to. `generation` names the open
/// session, stop and committed query; `revision` names one actionable answer
/// within it. A pointer hit carries the stamp of the rows it was painted
/// from, so it can never act on rows the person did not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub generation: u64,
    pub revision: u64,
}

/// One arrow (or Cmd+J/K) press. Moves are kept one by one: clamping makes
/// Up, Down differ from a summed delta of zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Up,
    Down,
}

/// A presented row under the pointer, bound when the pointer event was hit
/// tested against what the person saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub stamp: Stamp,
    pub key: RowKey,
}

/// Provenance of the input that requested an activation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    #[default]
    Human,
    Synthetic(Option<u64>),
}

impl InputOrigin {
    /// The origin of an action two inputs took part in, such as a form one
    /// input opened and another submitted. Either input being injected is
    /// enough to narrow it, as a view's open is narrowed when either of its
    /// two frames was injected: it is a person's only when both were, and
    /// acts for a pane only when every injected input reached that pane.
    pub fn joined(self, other: Self) -> Self {
        match (self, other) {
            (Self::Human, origin) | (origin, Self::Human) => origin,
            (Self::Synthetic(a), Self::Synthetic(b)) => Self::Synthetic(a.filter(|_| a == b)),
        }
    }
}

/// Input and owned arguments captured before a picker activation can wait
/// for a source answer.
///
/// `C` is the host's capture of the focused pane's root, carried untouched.
#[derive(Clone, PartialEq, Eq)]
pub struct ActivationInput<C> {
    pub origin: InputOrigin,
    pub pane_root: Option<C>,
    /// The row's field values, in field order. Filled by the reducer when a
    /// form completes; empty for a row without fields.
    pub args: Vec<String>,
}

impl<C> Default for ActivationInput<C> {
    fn default() -> Self {
        Self {
            origin: InputOrigin::default(),
            pane_root: None,
            args: Vec::new(),
        }
    }
}

impl<C> std::fmt::Debug for ActivationInput<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActivationInput")
            .field("origin", &self.origin)
            .field("has_pane_root", &self.pane_root.is_some())
            // Values are the person's input: counted, never logged.
            .field("args", &self.args.len())
            .finish()
    }
}

/// How much of what a source could list its answer covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coverage {
    /// The source is still working: another answer follows.
    Partial,
    Complete,
    /// The source finished, but stopped at a limit and left items out.
    Capped,
    /// The source failed. Any rows shown are cached.
    Failed(String),
}

impl Coverage {
    /// A source without limits: `Complete` once `done`.
    pub fn when(done: bool) -> Self {
        if done {
            Self::Complete
        } else {
            Self::Partial
        }
    }
}

/// Commands are applied one at a time, in input order; each binds to the
/// state the commands before it left.
#[derive(Debug, Clone, PartialEq)]
pub enum PickerCommand<C> {
    /// Open on `stop` with an initial query.
    Open {
        stop: &'static str,
        query: String,
    },
    Close,
    NextStop,
    PrevStop,
    SetStop(&'static str),
    /// The field's committed text changed. Sent only by the text field.
    QueryEdited(String),
    Move(Step),
    Hover(Hit),
    /// Enter: the selected row's first action, now or once the current
    /// query is answered.
    Accept(Option<&'static str>, ActivationInput<C>),
    ShowActions,
    Back,
    ClickAction(Hit, u64, &'static str, ActivationInput<C>),
    /// Pointer click on a presented row: select it and accept it.
    Click(Hit, ActivationInput<C>),
    /// Another surface took input above the open picker: an Enter it froze
    /// was meant for the rows the person saw, never for later ones.
    Yield,
    /// A source's answer to `PickerEffect::Query`.
    Rows {
        generation: u64,
        rows: Vec<PickerRow>,
        coverage: Coverage,
    },
    /// A source's answer to `PickerEffect::LoadPreview`.
    Preview {
        row: RowKey,
        body: PreviewBody,
    },
    /// Open on `stop` straight into `row`'s fields, with no query: a form a
    /// menu or key asked for. The row is the only one; Back closes.
    OpenForm {
        stop: &'static str,
        row: Box<PickerRow>,
    },
    /// The runner's answer to `PickerEffect::CheckForm`: accepted values
    /// activate the row; a refusal stays in the form with its reason.
    FormChecked(Result<(), String>),
    /// The runner's answer to `PickerEffect::CompleteField`: field `field`
    /// becomes `to`, if it still reads `from`.
    FieldCompleted {
        field: usize,
        from: String,
        to: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerEffect<C> {
    /// Ask the stop's source for rows.
    Query {
        source: &'static str,
        text: String,
        generation: u64,
    },
    /// Run `action` on `row` of the answer `stamp` names. Emitted before
    /// `Closed`, so the caller takes the row's target out of that answer
    /// before close cleanup releases it.
    Activate {
        stamp: Stamp,
        row: RowKey,
        action: &'static str,
        input: ActivationInput<C>,
    },
    /// Load the preview of `row`, selected on a stop with a preview.
    LoadPreview {
        row: RowKey,
        kind: PreviewRef,
    },
    /// The last field's Enter: check `values` for `action` on `row` and
    /// answer `PickerCommand::FormChecked`. Nothing runs until accepted.
    CheckForm {
        stamp: Stamp,
        row: RowKey,
        action: &'static str,
        values: Vec<String>,
    },
    /// Tab in a completing field: answer `PickerCommand::FieldCompleted`
    /// with `values[field]` completed, or nothing when there is no match.
    CompleteField {
        stamp: Stamp,
        row: RowKey,
        action: &'static str,
        field: usize,
        values: Vec<String>,
    },
    /// Enter reached a row marked unavailable: show `reason` as a notice.
    /// Nothing runs and the picker stays open.
    Unavailable {
        reason: std::borrow::Cow<'static, str>,
    },
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    /// No answer for this query yet: select the first row once rows arrive,
    /// then apply these arrows in order.
    Initial(Vec<Step>),
    Key(RowKey),
    /// The selected row went away: nothing selected until the person moves.
    Cleared,
}

/// An Enter that arrived before its query was fully answered. Frozen once;
/// later input cannot rewrite it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingEnter {
    /// A partial answer showed this row selected.
    Key { key: RowKey, action: &'static str },
    /// No row existed yet: the initial-selection rule plus the arrows that
    /// preceded Enter. The one case without a concrete row id.
    Initial(Vec<Step>),
}

#[derive(Debug, Clone)]
struct ActionsStep {
    filter: String,
    selected: Option<&'static str>,
    opening: u64,
}

/// What the one text field edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldOwner {
    Query,
    ActionFilter,
    /// The form field at this index.
    Argument(usize),
}

/// The fields of the row Enter moved into, collected before it activates.
#[derive(Debug, Clone)]
pub struct PickerForm {
    key: RowKey,
    action: &'static str,
    fields: Vec<PickerField>,
    values: Vec<String>,
    focused: usize,
    /// Why the runner refused the values last submitted; cleared by an edit.
    error: Option<String>,
    /// Opened by `OpenForm`, with no query behind it: Back closes.
    alone: bool,
}

impl PickerForm {
    fn new(key: RowKey, action: &'static str, fields: Vec<PickerField>, alone: bool) -> Self {
        Self {
            key,
            action,
            values: vec![String::new(); fields.len()],
            fields,
            focused: 0,
            error: None,
            alone,
        }
    }

    pub fn fields(&self) -> &[PickerField] {
        &self.fields
    }

    pub fn values(&self) -> &[String] {
        &self.values
    }

    pub fn focused(&self) -> usize {
        self.focused
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Opened on its own (a menu or key), not from a typed query.
    pub fn alone(&self) -> bool {
        self.alone
    }

    /// Tab completes the focused field.
    pub fn focused_completes(&self) -> bool {
        self.fields[self.focused].completes
    }

    fn step(&mut self, step: Step) {
        self.focused = clamped(self.focused, step, self.fields.len());
    }
}

#[derive(Debug, Clone)]
pub struct PickerState<C> {
    stops: &'static [Stop],
    active: usize,
    open: bool,
    query: String,
    actions: Option<ActionsStep>,
    form: Option<PickerForm>,
    /// The last field's Enter, waiting on `FormChecked`. An edit or Back
    /// drops it, so a late answer activates nothing.
    submitting: Option<ActivationInput<C>>,
    /// Selection at Cmd+Enter, kept until the current query settles.
    pending_actions: Option<Selection>,
    /// The presented rows. While a new query loads they are the previous
    /// answer's, still carrying `rows_stamp`, and no longer actionable.
    rows: Vec<PickerRow>,
    rows_stamp: Stamp,
    selection: Selection,
    generation: u64,
    next_revision: u64,
    /// The current generation has an answer (`rows` belong to it).
    answered: bool,
    loading: bool,
    /// Coverage of the presented rows; like them, the previous answer's
    /// while a new query loads. `None` until the stop's first answer.
    coverage: Option<Coverage>,
    pending: Option<(PendingEnter, ActivationInput<C>)>,
    /// Bumped when the keyboard moves the selection, so the results painter
    /// scrolls the selected row into view exactly once.
    reveal: u64,
    /// The preview of the last row selected on a preview stop. It is kept
    /// while a new query loads, so reselecting that row loads nothing.
    preview: Option<(RowKey, PreviewStatus)>,
    /// Why the last activation was refused, with the selection and query it
    /// was refused at: shown until either changes or the picker closes.
    notice: Option<(std::borrow::Cow<'static, str>, Option<RowKey>, String)>,
}

impl<C: Clone + Eq + std::fmt::Debug> PickerState<C> {
    pub fn new(stops: &'static [Stop]) -> Self {
        assert!(!stops.is_empty(), "a picker needs at least one stop");
        Self {
            stops,
            active: 0,
            open: false,
            query: String::new(),
            actions: None,
            form: None,
            submitting: None,
            pending_actions: None,
            rows: Vec::new(),
            rows_stamp: Stamp {
                generation: 0,
                revision: 0,
            },
            selection: Selection::Initial(Vec::new()),
            generation: 0,
            next_revision: 1,
            answered: false,
            loading: false,
            coverage: None,
            pending: None,
            reveal: 0,
            preview: None,
            notice: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn stops(&self) -> &'static [Stop] {
        self.stops
    }

    pub fn active_stop(&self) -> &'static Stop {
        &self.stops[self.active]
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn showing_actions(&self) -> bool {
        self.actions.is_some()
    }

    pub fn actions_opening(&self) -> Option<u64> {
        self.actions.as_ref().map(|step| step.opening)
    }

    pub fn form(&self) -> Option<&PickerForm> {
        self.form.as_ref()
    }

    pub fn field_owner(&self) -> FieldOwner {
        match (&self.form, &self.actions) {
            (Some(form), _) => FieldOwner::Argument(form.focused),
            (None, Some(_)) => FieldOwner::ActionFilter,
            (None, None) => FieldOwner::Query,
        }
    }

    pub fn field_text(&self) -> &str {
        match (&self.form, &self.actions) {
            (Some(form), _) => &form.values[form.focused],
            (None, Some(step)) => &step.filter,
            (None, None) => &self.query,
        }
    }

    pub fn selected_row(&self) -> Option<&PickerRow> {
        let key = self.selected()?;
        self.rows.iter().find(|row| row.key == *key)
    }

    pub fn visible_actions(&self) -> Vec<&RowAction> {
        let Some(step) = &self.actions else {
            return Vec::new();
        };
        let filter = step.filter.to_lowercase();
        self.selected_row()
            .into_iter()
            .filter(|row| row.unavailable.is_none())
            .flat_map(|row| &row.actions)
            .filter(|action| action.label.to_lowercase().contains(&filter))
            .collect()
    }

    pub fn selected_action(&self) -> Option<&RowAction> {
        let selected = self.actions.as_ref()?.selected?;
        self.visible_actions()
            .into_iter()
            .find(|action| action.id == selected)
    }

    pub fn rows(&self) -> &[PickerRow] {
        &self.rows
    }

    /// The stamp of the presented rows, for the painter's hit map.
    pub fn rows_stamp(&self) -> Stamp {
        self.rows_stamp
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// The source of the presented rows was still working when it answered.
    pub fn is_partial(&self) -> bool {
        self.coverage == Some(Coverage::Partial)
    }

    /// The source of the presented rows left items out at a limit.
    pub fn is_capped(&self) -> bool {
        self.coverage == Some(Coverage::Capped)
    }

    pub fn source_error(&self) -> Option<&str> {
        match &self.coverage {
            Some(Coverage::Failed(reason)) => Some(reason),
            _ => None,
        }
    }

    pub fn reveal_epoch(&self) -> u64 {
        self.reveal
    }

    /// The selected row's preview. `None` when the stop has no preview or
    /// nothing is selected.
    pub fn preview(&self) -> Option<&PreviewStatus> {
        let selected = self.selected()?;
        self.preview
            .as_ref()
            .filter(|(key, _)| key == selected)
            .map(|(_, status)| status)
    }

    /// Why the last activation was refused, while the selection and query
    /// it was refused at stand.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_ref().map(|(reason, _, _)| reason.as_ref())
    }

    pub fn selected(&self) -> Option<&RowKey> {
        match &self.selection {
            Selection::Key(key) => Some(key),
            Selection::Initial(_) | Selection::Cleared => None,
        }
    }

    pub fn apply(&mut self, command: PickerCommand<C>) -> Vec<PickerEffect<C>> {
        let mut effects = self.apply_command(command);
        if self.notice.as_ref().is_some_and(|(_, selected, query)| {
            !self.open || selected.as_ref() != self.selected() || *query != self.query
        }) {
            self.notice = None;
        }
        // Before `Activate` and `Closed` would be wrong: a closing picker
        // loads nothing, and `sync_preview` sees it closed.
        if let Some(load) = self.sync_preview() {
            effects.push(load);
        }
        effects
    }

    /// Follow the selection with the preview: a newly selected row on a
    /// preview stop asks its source for its preview, once.
    fn sync_preview(&mut self) -> Option<PickerEffect<C>> {
        if !self.open || !self.active_stop().preview {
            self.preview = None;
            return None;
        }
        let row = self.selected_row()?;
        let key = row.key.clone();
        if let Some(body) = &row.inline_preview {
            if !matches!(
                &self.preview,
                Some((shown, PreviewStatus::Ready(current))) if shown == &key && current == body
            ) {
                self.preview = Some((key, PreviewStatus::Ready(body.clone())));
            }
            return None;
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|(shown, _)| *shown == key)
        {
            return None;
        }
        let (status, load) = match row.preview {
            Some(kind @ (PreviewRef::Text | PreviewRef::Image)) => (
                PreviewStatus::Loading,
                Some(PickerEffect::LoadPreview {
                    row: key.clone(),
                    kind,
                }),
            ),
            Some(PreviewRef::Unsupported(reason)) => (
                PreviewStatus::Ready(PreviewBody::Note(reason.to_owned())),
                None,
            ),
            None => (
                PreviewStatus::Ready(PreviewBody::Note("No preview".to_owned())),
                None,
            ),
        };
        self.preview = Some((key, status));
        load
    }

    fn apply_command(&mut self, command: PickerCommand<C>) -> Vec<PickerEffect<C>> {
        match command {
            PickerCommand::Open { stop, query } => {
                let Some(index) = self.stops.iter().position(|s| s.id == stop) else {
                    log::warn!("picker: open refused, unknown stop '{stop}'");
                    return Vec::new();
                };
                self.open = true;
                self.active = index;
                self.query = query;
                self.actions = None;
                self.form = None;
                self.submitting = None;
                self.rows.clear();
                self.coverage = None;
                self.reveal += 1;
                log::info!("picker: opened on stop '{stop}'");
                vec![self.requery()]
            }
            PickerCommand::Close => self.close(),
            PickerCommand::OpenForm { stop, row } => self.open_form(stop, *row),
            PickerCommand::FormChecked(result) => self.form_checked(result),
            PickerCommand::FieldCompleted { field, from, to } => {
                match &mut self.form {
                    Some(form) if form.values.get(field) == Some(&from) => {
                        log::info!("picker: field {field} completed");
                        form.values[field] = to;
                        form.error = None;
                        self.submitting = None;
                    }
                    _ => log::debug!("picker: dropped a completion for a field since edited"),
                }
                Vec::new()
            }
            PickerCommand::NextStop
                if self.form.as_ref().is_some_and(|f| f.focused_completes()) =>
            {
                self.complete_field()
            }
            PickerCommand::NextStop | PickerCommand::PrevStop if self.form.is_some() => {
                let step = match command {
                    PickerCommand::NextStop => Step::Down,
                    _ => Step::Up,
                };
                if let Some(form) = &mut self.form {
                    form.step(step);
                }
                Vec::new()
            }
            PickerCommand::NextStop => self.switch_stop((self.active + 1) % self.stops.len()),
            PickerCommand::PrevStop => {
                self.switch_stop((self.active + self.stops.len() - 1) % self.stops.len())
            }
            PickerCommand::SetStop(stop) => self
                .stops
                .iter()
                .position(|s| s.id == stop)
                .map_or_else(Vec::new, |index| self.switch_stop(index)),
            PickerCommand::ShowActions => {
                self.show_actions();
                Vec::new()
            }
            PickerCommand::Back if self.form.as_ref().is_some_and(PickerForm::alone) => {
                log::info!("picker: left a form opened on its own; closed");
                self.close()
            }
            PickerCommand::Back if self.form.take().is_some() => {
                self.submitting = None;
                log::info!("picker: left the fields, query kept");
                self.reveal += 1;
                Vec::new()
            }
            PickerCommand::Back => {
                let was_waiting = self.pending_actions.take().is_some();
                if self.actions.take().is_some() || was_waiting {
                    log::info!("picker: returned to results");
                    self.reveal += 1;
                    Vec::new()
                } else {
                    self.close()
                }
            }
            PickerCommand::QueryEdited(text) => {
                if let Some(form) = &mut self.form {
                    if form.values[form.focused] != text {
                        form.values[form.focused] = text;
                        form.error = None;
                        self.submitting = None;
                    }
                    return Vec::new();
                }
                if let Some(step) = &mut self.actions {
                    if step.filter != text {
                        step.filter = text;
                        let selected = self.visible_actions().first().map(|action| action.id);
                        if let Some(step) = &mut self.actions {
                            step.selected = selected;
                        }
                        self.reveal += 1;
                    }
                    return Vec::new();
                }
                if !self.open || text == self.query {
                    return Vec::new();
                }
                self.query = text;
                self.reveal += 1;
                vec![self.requery()]
            }
            PickerCommand::Move(step) => {
                if let Some(form) = &mut self.form {
                    form.step(step);
                } else if self.showing_actions() {
                    self.move_action_selection(step);
                } else if self.open {
                    self.move_selection(step);
                }
                Vec::new()
            }
            PickerCommand::Hover(hit) => {
                if let Some(key) = self.result_hit(hit) {
                    self.selection = Selection::Key(key);
                }
                Vec::new()
            }
            PickerCommand::Accept(_, input) if self.form.is_some() => self.accept_field(input),
            PickerCommand::Accept(Some(action), input) => self.accept_action(action, input),
            PickerCommand::Accept(None, input) => {
                if self.showing_actions() {
                    self.selected_action()
                        .map(|action| action.id)
                        .map_or_else(Vec::new, |id| self.accept_action(id, input))
                } else {
                    self.accept_enter(input)
                }
            }
            PickerCommand::ClickAction(hit, opening, action, input) => {
                if self.actions_opening() == Some(opening)
                    && self.selected() == Some(&hit.key)
                    && self.current_hit(hit).is_some()
                {
                    self.accept_action(action, input)
                } else {
                    Vec::new()
                }
            }
            PickerCommand::Yield => {
                self.pending_actions = None;
                if self.pending.take().is_some() {
                    log::info!("picker: pending Enter cancelled; input moved to another surface");
                }
                Vec::new()
            }
            PickerCommand::Click(hit, input) => {
                if self.pending.is_some() {
                    log::debug!("picker: click ignored, an Enter is pending");
                    return Vec::new();
                }
                let Some(key) = self.result_hit(hit) else {
                    return Vec::new();
                };
                self.selection = Selection::Key(key.clone());
                self.activate(&key, None, input)
            }
            PickerCommand::Rows {
                generation,
                rows,
                coverage,
            } => self.answer(generation, rows, coverage),
            PickerCommand::Preview { row, body } => {
                match &mut self.preview {
                    Some((key, status @ PreviewStatus::Loading)) if *key == row => {
                        *status = PreviewStatus::Ready(body);
                    }
                    _ => log::debug!("picker: dropped a preview for a row no longer selected"),
                }
                Vec::new()
            }
        }
    }

    fn close(&mut self) -> Vec<PickerEffect<C>> {
        if !self.open {
            return Vec::new();
        }
        self.open = false;
        self.query.clear();
        self.actions = None;
        self.form = None;
        self.submitting = None;
        self.pending_actions = None;
        self.rows.clear();
        self.coverage = None;
        self.selection = Selection::Initial(Vec::new());
        self.loading = false;
        self.answered = false;
        self.pending = None;
        self.preview = None;
        // Answers and hits still in flight for this session are stale.
        self.generation += 1;
        log::info!("picker: closed");
        vec![PickerEffect::Closed]
    }

    fn switch_stop(&mut self, index: usize) -> Vec<PickerEffect<C>> {
        if !self.open
            || self.showing_actions()
            || self.form.is_some()
            || self.pending_actions.is_some()
            || index == self.active
        {
            return Vec::new();
        }
        self.active = index;
        self.rows.clear();
        self.coverage = None;
        self.reveal += 1;
        log::info!("picker: stop '{}'", self.active_stop().id);
        vec![self.requery()]
    }

    /// Start a new generation for the active stop and the current query. The
    /// previous rows stay presented with their own stamp but stop being
    /// actionable; a pending Enter is cancelled.
    fn requery(&mut self) -> PickerEffect<C> {
        self.generation += 1;
        self.loading = true;
        self.answered = false;
        self.pending_actions = None;
        if self.pending.take().is_some() {
            log::info!("picker: pending Enter cancelled by a new query");
        }
        self.selection = Selection::Initial(Vec::new());
        PickerEffect::Query {
            source: self.active_stop().source,
            text: self.query.clone(),
            generation: self.generation,
        }
    }

    fn result_hit(&self, hit: Hit) -> Option<RowKey> {
        if self.showing_actions() || self.form.is_some() {
            return None;
        }
        self.current_hit(hit)
    }

    /// The key of a hit on the current answer, or `None` for a stale hit.
    fn current_hit(&self, hit: Hit) -> Option<RowKey> {
        if !self.open || !self.answered || hit.stamp != self.rows_stamp {
            log::debug!(
                "picker: dropped a pointer hit on {:?} (current {:?}, answered {})",
                hit.stamp,
                self.rows_stamp,
                self.answered
            );
            return None;
        }
        self.rows
            .iter()
            .any(|row| row.key == hit.key)
            .then_some(hit.key)
    }

    fn answer(
        &mut self,
        generation: u64,
        rows: Vec<PickerRow>,
        coverage: Coverage,
    ) -> Vec<PickerEffect<C>> {
        if self.form.as_ref().is_some_and(PickerForm::alone) {
            log::debug!("picker: a form opened on its own takes no rows");
            return Vec::new();
        }
        if !self.open || generation != self.generation {
            log::debug!(
                "picker: dropped rows of generation {generation} (current {})",
                self.generation
            );
            return Vec::new();
        }
        let mut ranked = rank(self.active_stop().ranking, &self.query, rows);
        if ranked.len() > MAX_SOURCE_ROWS {
            log::info!(
                "picker: showing the best {MAX_SOURCE_ROWS} of {} rows from '{}'",
                ranked.len(),
                self.active_stop().source
            );
            ranked.truncate(MAX_SOURCE_ROWS);
        }
        if !self.answered || identity(&ranked) != identity(&self.rows) {
            self.rows_stamp = Stamp {
                generation,
                revision: self.next_revision,
            };
            self.next_revision += 1;
        }
        self.rows = ranked;
        self.answered = true;
        if coverage != Coverage::Complete && self.coverage.as_ref() != Some(&coverage) {
            log::info!(
                "picker: '{}' rows are {coverage:?}",
                self.active_stop().source
            );
        }
        let done = coverage != Coverage::Partial;
        self.coverage = Some(coverage);
        self.loading = !done;
        self.reconcile_selection();
        if self.selected().is_none() {
            self.actions = None;
        }
        let form_row = self.form.as_ref().and_then(|form| {
            self.rows
                .iter()
                .find(|row| row.key == form.key && row.unavailable.is_none())
        });
        if self.form.is_some()
            && form_row
                .is_none_or(|row| Some(&row.fields) != self.form.as_ref().map(|form| &form.fields))
        {
            log::info!("picker: the row with open fields changed; fields closed");
            self.form = None;
            self.submitting = None;
        }
        if done {
            if let Some(selection) = self.pending_actions.take() {
                let key = match selection {
                    Selection::Key(key) => Some(key),
                    Selection::Initial(moves) => {
                        index_after(&self.rows, &moves).map(|i| self.rows[i].key.clone())
                    }
                    Selection::Cleared => None,
                };
                if let Some(key) = key {
                    self.show_actions_for(key);
                }
            }
            if let Some((pending, input)) = self.pending.take() {
                return self.resolve_pending(pending, input);
            }
        }
        Vec::new()
    }

    fn resolve_pending(
        &mut self,
        pending: PendingEnter,
        input: ActivationInput<C>,
    ) -> Vec<PickerEffect<C>> {
        let target = match pending {
            PendingEnter::Key { key, action } => Some((key, Some(action))),
            PendingEnter::Initial(moves) => {
                index_after(&self.rows, &moves).map(|i| (self.rows[i].key.clone(), None))
            }
        };
        match target {
            Some((key, action)) => {
                if action.is_some_and(|frozen| {
                    self.rows
                        .iter()
                        .find(|row| row.key == key)
                        .and_then(|row| row.actions.first())
                        .map(|action| action.id)
                        != Some(frozen)
                }) {
                    log::info!("picker: pending Enter's action no longer first on its row");
                    Vec::new()
                } else {
                    self.activate(&key, action, input)
                }
            }
            None => {
                log::info!("picker: pending Enter found no row in the completed answer");
                Vec::new()
            }
        }
    }

    fn reconcile_selection(&mut self) {
        match &self.selection {
            Selection::Initial(moves) => {
                if let Some(index) = index_after(&self.rows, moves) {
                    self.selection = Selection::Key(self.rows[index].key.clone());
                }
            }
            Selection::Key(key) => {
                if !self.rows.iter().any(|row| row.key == *key) {
                    self.selection = Selection::Cleared;
                }
            }
            Selection::Cleared => {}
        }
    }

    fn move_selection(&mut self, step: Step) {
        self.reveal += 1;
        if !self.answered || self.rows.is_empty() {
            if let Selection::Initial(moves) = &mut self.selection {
                moves.push(step);
            }
            return;
        }
        let current = self
            .selected()
            .and_then(|key| self.rows.iter().position(|row| row.key == *key));
        let Some(next) = selection_after_step(current, step, self.rows.len()) else {
            return;
        };
        self.selection = Selection::Key(self.rows[next].key.clone());
    }

    fn show_actions(&mut self) {
        if !self.open
            || self.showing_actions()
            || self.form.is_some()
            || self.pending.is_some()
            || self.pending_actions.is_some()
        {
            return;
        }
        if self.loading {
            if self.selection != Selection::Cleared {
                log::info!("picker: Actions waits for the completed answer");
                self.pending_actions = Some(self.selection.clone());
            }
        } else if let Some(key) = self.selected().cloned() {
            self.show_actions_for(key);
        }
    }

    fn show_actions_for(&mut self, key: RowKey) {
        let Some(first) = self
            .rows
            .iter()
            .find(|row| row.key == key)
            .filter(|row| row.unavailable.is_none())
            .and_then(|row| row.actions.first())
            .map(|action| action.id)
        else {
            log::info!("picker: requested row is gone or has no available actions");
            return;
        };
        self.selection = Selection::Key(key);
        self.reveal += 1;
        self.actions = Some(ActionsStep {
            selected: Some(first),
            opening: self.reveal,
            filter: String::new(),
        });
        log::info!("picker: opened actions on '{}'", self.active_stop().id);
    }

    fn move_action_selection(&mut self, step: Step) {
        let actions = self.visible_actions();
        if actions.is_empty() {
            return;
        }
        let current = self.actions.as_ref().and_then(|step| step.selected);
        let index = actions
            .iter()
            .position(|action| Some(action.id) == current)
            .map_or(0, |index| clamped(index, step, actions.len()));
        let id = actions[index].id;
        if let Some(step) = &mut self.actions {
            step.selected = Some(id);
            self.reveal += 1;
        }
    }

    fn accept_enter(&mut self, input: ActivationInput<C>) -> Vec<PickerEffect<C>> {
        if !self.open || self.pending_actions.is_some() {
            return Vec::new();
        }
        if self.pending.is_some() {
            log::debug!("picker: repeated Enter ignored, one is pending");
            return Vec::new();
        }
        if self.answered && !self.loading {
            return match self.selection.clone() {
                Selection::Key(key) => self.activate(&key, None, input),
                Selection::Initial(_) | Selection::Cleared => Vec::new(),
            };
        }
        self.pending = match &self.selection {
            Selection::Key(key) => self
                .rows
                .iter()
                .find(|row| row.key == *key)
                .and_then(|row| row.actions.first())
                .map(|action| PendingEnter::Key {
                    key: key.clone(),
                    action: action.id,
                }),
            Selection::Initial(moves) => Some(PendingEnter::Initial(moves.clone())),
            Selection::Cleared => None,
        }
        .map(|pending| (pending, input));
        if self.pending.is_some() {
            log::info!(
                "picker: Enter waits for generation {} to finish",
                self.generation
            );
        }
        Vec::new()
    }

    fn accept_action(
        &mut self,
        id: &'static str,
        input: ActivationInput<C>,
    ) -> Vec<PickerEffect<C>> {
        if self.visible_actions().iter().any(|action| action.id == id) {
            if let Some(key) = self.selected().cloned() {
                return self.activate(&key, Some(id), input);
            }
        }
        Vec::new()
    }

    /// Enter in a form: the next field, or activate with every value.
    /// Enter in a form: the next field, or ask the runner to check every
    /// value. The row activates only once `FormChecked` accepts them.
    fn accept_field(&mut self, input: ActivationInput<C>) -> Vec<PickerEffect<C>> {
        let Some(form) = &mut self.form else {
            return Vec::new();
        };
        if form.focused + 1 < form.fields.len() {
            form.focused += 1;
            return Vec::new();
        }
        if self.submitting.is_some() {
            log::debug!("picker: Enter ignored, the form is being checked");
            return Vec::new();
        }
        form.error = None;
        let effect = PickerEffect::CheckForm {
            stamp: self.rows_stamp,
            row: form.key.clone(),
            action: form.action,
            values: form.values.clone(),
        };
        log::info!(
            "picker: checking {} value(s) on source '{}'",
            form.values.len(),
            form.key.source()
        );
        self.submitting = Some(input);
        vec![effect]
    }

    fn form_checked(&mut self, result: Result<(), String>) -> Vec<PickerEffect<C>> {
        let Some(mut input) = self.submitting.take() else {
            log::debug!("picker: dropped a check for a form since edited or closed");
            return Vec::new();
        };
        match result {
            Ok(()) => {
                let Some(form) = self.form.take() else {
                    return Vec::new();
                };
                input.args = form.values;
                log::info!(
                    "picker: fields complete on source '{}' ({} value(s))",
                    form.key.source(),
                    input.args.len()
                );
                self.fire(&form.key, Some(form.action), input)
            }
            Err(reason) => {
                if let Some(form) = &mut self.form {
                    log::info!(
                        "picker: the runner refused the values on source '{}'",
                        form.key.source()
                    );
                    form.error = Some(reason);
                }
                Vec::new()
            }
        }
    }

    /// Tab in a completing field: ask the runner for its completion.
    fn complete_field(&self) -> Vec<PickerEffect<C>> {
        let Some(form) = &self.form else {
            return Vec::new();
        };
        vec![PickerEffect::CompleteField {
            stamp: self.rows_stamp,
            row: form.key.clone(),
            action: form.action,
            field: form.focused,
            values: form.values.clone(),
        }]
    }

    /// `OpenForm`: open on `stop` with `row` as the only row and its fields
    /// focused. No query runs while the form is open.
    fn open_form(&mut self, stop: &'static str, row: PickerRow) -> Vec<PickerEffect<C>> {
        let Some(index) = self.stops.iter().position(|s| s.id == stop) else {
            log::warn!("picker: form refused, unknown stop '{stop}'");
            return Vec::new();
        };
        let Some(action) = row.actions.first().map(|action| action.id) else {
            log::warn!("picker: form refused, the row has no action");
            return Vec::new();
        };
        if row.fields.is_empty() || row.unavailable.is_some() {
            log::warn!("picker: form refused, the row has no fields or is unavailable");
            return Vec::new();
        }
        let mut effects = Vec::new();
        if self.open {
            effects.extend(self.close());
        }
        self.open = true;
        self.active = index;
        self.query.clear();
        self.actions = None;
        self.pending_actions = None;
        self.pending = None;
        self.generation += 1;
        self.rows_stamp = Stamp {
            generation: self.generation,
            revision: self.next_revision,
        };
        self.next_revision += 1;
        self.answered = true;
        self.loading = false;
        self.coverage = Some(Coverage::Complete);
        self.selection = Selection::Key(row.key.clone());
        self.form = Some(PickerForm::new(
            row.key.clone(),
            action,
            row.fields.clone(),
            true,
        ));
        self.submitting = None;
        self.reveal += 1;
        log::info!(
            "picker: opened on stop '{stop}' straight into {} field(s) of source '{}'",
            row.fields.len(),
            row.key.source()
        );
        self.rows = vec![row];
        effects
    }

    /// Activate an action by id, or the row's first action for Enter. Enter
    /// on a row with fields moves into them instead.
    fn activate(
        &mut self,
        key: &RowKey,
        action: Option<&'static str>,
        input: ActivationInput<C>,
    ) -> Vec<PickerEffect<C>> {
        let first = self
            .rows
            .iter()
            .find(|row| row.key == *key)
            .filter(|row| row.unavailable.is_none() && !row.fields.is_empty())
            .and_then(|row| Some((row.actions.first()?.id, row.fields.clone())));
        if let Some((first, fields)) = first {
            if action.is_none_or(|id| id == first) {
                log::info!(
                    "picker: collecting {} field(s) on source '{}'",
                    fields.len(),
                    key.source()
                );
                self.selection = Selection::Key(key.clone());
                self.actions = None;
                self.reveal += 1;
                self.form = Some(PickerForm::new(key.clone(), first, fields, false));
                self.submitting = None;
                return Vec::new();
            }
        }
        self.fire(key, action, input)
    }

    fn fire(
        &mut self,
        key: &RowKey,
        action: Option<&'static str>,
        input: ActivationInput<C>,
    ) -> Vec<PickerEffect<C>> {
        let Some(row) = self.rows.iter().find(|row| row.key == *key) else {
            log::info!("picker: activation found no row for its key");
            return Vec::new();
        };
        if let Some(reason) = &row.unavailable {
            log::info!("picker: refused unavailable row ({reason})");
            let reason = reason.clone();
            // A click selects the row it refuses, so the notice names the selected row.
            self.selection = Selection::Key(key.clone());
            self.notice = Some((reason.clone(), Some(key.clone()), self.query.clone()));
            return vec![PickerEffect::Unavailable { reason }];
        }
        let chosen = match action {
            Some(id) => row.actions.iter().find(|action| action.id == id),
            None => row.actions.first(),
        };
        let Some(action) = chosen.map(|action| action.id) else {
            log::warn!("picker: row has no matching action");
            return Vec::new();
        };
        log::info!(
            "picker: activate source '{}' action '{action}'",
            key.source()
        );
        let mut effects = vec![PickerEffect::Activate {
            stamp: self.rows_stamp,
            row: key.clone(),
            action,
            input,
        }];
        effects.extend(self.close());
        effects
    }
}

fn clamped(index: usize, step: Step, len: usize) -> usize {
    match step {
        Step::Up => index.saturating_sub(1),
        Step::Down => (index + 1).min(len - 1),
    }
}

/// A move from cleared selection lands on the first available row.
pub fn selection_after_step(current: Option<usize>, step: Step, len: usize) -> Option<usize> {
    (len > 0).then(|| current.map_or(0, |index| clamped(index, step, len)))
}

/// The row the initial selection (the first row) reaches after `moves`.
/// `None` for no rows.
fn index_after(rows: &[PickerRow], moves: &[Step]) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    Some(
        moves
            .iter()
            .fold(0, |index, step| clamped(index, *step, rows.len())),
    )
}

/// What makes an answer actionable: membership, order, availability and
/// action identity. Labels, scores and pips are cosmetic.
fn identity(rows: &[PickerRow]) -> Vec<(&RowKey, bool, Vec<&'static str>)> {
    rows.iter()
        .map(|row| {
            (
                &row.key,
                row.unavailable.is_some(),
                row.actions.iter().map(|a| a.id).collect(),
            )
        })
        .collect()
}

fn rank(preset: RankingPreset, query: &str, mut rows: Vec<PickerRow>) -> Vec<PickerRow> {
    match preset {
        RankingPreset::Attention => {
            rows.sort_by(|a, b| {
                a.group_rank
                    .cmp(&b.group_rank)
                    .then_with(|| b.score.cmp(&a.score))
                    .then_with(|| b.attention.cmp(&a.attention))
                    .then_with(|| a.title.cmp(&b.title))
            });
            rows
        }
        RankingPreset::Grouped => {
            // Lower sorts first; a row without a score ranks after every
            // scored row of its group.
            let row_rank = |row: &PickerRow| row.score.map_or(i64::MAX, |s| -s);
            if query.trim().is_empty() {
                rows.sort_by_key(|row| (!row.pinned, row.group_rank));
                return rows;
            }
            // Pinned rows lead regardless, so they never lift their group.
            let mut best: std::collections::HashMap<u32, i64> = std::collections::HashMap::new();
            for row in rows.iter().filter(|row| !row.pinned) {
                let entry = best.entry(row.group_rank).or_insert(i64::MAX);
                *entry = (*entry).min(row_rank(row));
            }
            rows.sort_by_cached_key(|row| {
                (
                    !row.pinned,
                    best.get(&row.group_rank).copied().unwrap_or(i64::MAX),
                    row.group_rank,
                    row_rank(row),
                )
            });
            rows
        }
        RankingPreset::Usage => {
            rows.sort_by_cached_key(|row| {
                usage_rank_key(row.file_match, row.score, row.usage, row.modified)
            });
            rows
        }
    }
}

/// The per-picker store `HostModel` keeps.
#[derive(Debug)]
pub struct Pickers<C> {
    states: std::collections::HashMap<PickerId, PickerState<C>>,
}

impl<C> Default for Pickers<C> {
    fn default() -> Self {
        Self {
            states: Default::default(),
        }
    }
}

impl<C: Clone + Eq + std::fmt::Debug> Pickers<C> {
    pub fn get(&self, id: PickerId) -> Option<&PickerState<C>> {
        self.states.get(&id)
    }

    pub fn apply(&mut self, id: PickerId, command: PickerCommand<C>) -> Vec<PickerEffect<C>> {
        self.states
            .entry(id)
            .or_insert_with(|| PickerState::new(id.stops()))
            .apply(command)
    }
}

#[cfg(test)]
mod tests;

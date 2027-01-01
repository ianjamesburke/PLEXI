#[cfg(unix)]
mod pane_pty;
mod paste;
#[cfg(all(test, unix))]
mod close_tests;
#[cfg(unix)]
mod lifecycle;
#[cfg(unix)]
pub use lifecycle::{shutdown_panes, ShutdownOutcome, LOG_TARGET as PANE_LIFECYCLE_LOG_TARGET};
#[cfg(all(unix, any(test, feature = "testing")))]
pub use lifecycle::testing as pane_close_testing;
pub mod settings;
pub mod tap;

use crate::types::Size;
use alacritty_terminal::event::{
    Event, EventListener, Notify, OnResize, WindowSize,
};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::{Dimensions, Indexed, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{
    Selection, SelectionRange, SelectionType as AlacrittySelectionType,
};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{
    self,
    cell::{Cell, Flags as CellFlags},
    test::TermSize,
    viewport_to_point, Term, TermMode,
};
use alacritty_terminal::vte::ansi::{CursorShape, Rgb};
#[cfg(not(unix))]
use alacritty_terminal::tty;
use alacritty_terminal::Grid;
use egui::Modifiers;
use settings::BackendSettings;
use std::borrow::Cow;
use std::cmp::min;
use std::collections::HashMap;
use std::io::Result;
use std::ops::{Index, RangeInclusive};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub type TerminalMode = TermMode;
pub type SelectionType = AlacrittySelectionType;

/// Kernel wait status observed for the PTY child process when it exits.
///
/// Kept distinct from provider-reported lifecycle hooks: `Code` and `Signal`
/// are kernel observations from the child reaper, while `Unknown` explicitly
/// represents a synthetic or unobserved exit without defaulting to `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyExitStatus {
    Code(i32),
    Signal(i32),
    Unknown,
}

/// Unix drains on exit: a child's last bytes can be readable only after its
/// exit is seen, and one bounded read takes what it wrote before exiting. A
/// close (`Msg::Shutdown`) never drains. ConPTY keeps alacritty's default.
const DRAIN_ON_EXIT: bool = cfg!(unix);

/// Fails a construction step on purpose in tests; nothing elsewhere.
fn failpoint(step: &'static str) -> Result<()> {
    #[cfg(all(test, unix))]
    if close_tests::FAIL_AT.with(|at| at.get()) == Some(step) {
        return Err(std::io::Error::other(format!("injected failure at {step}")));
    }
    let _ = step;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Title(String),
    ResetTitle,
    Bell,
    Wakeup,
    MouseCursorDirty,
    CursorBlinkingChange,
    ChildExit(i32),
    Exit(PtyExitStatus),
}


/// See [`TerminalBackend::visible_text_fingerprint`]. Reads the active
/// screen, not the scrolled-back view, and ignores colours and attributes.
fn text_fingerprint<T>(term: &Term<T>) -> u64 {
    use std::hash::{Hash, Hasher};
    let grid = term.grid();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    grid.history_size().hash(&mut hasher);
    term.mode().contains(TermMode::ALT_SCREEN).hash(&mut hasher);
    for line in 0..grid.screen_lines() as i32 {
        let row = &grid[Line(line)];
        for column in 0..grid.columns() {
            row[Column(column)].c.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn terminal_config() -> term::Config {
    term::Config {
        kitty_keyboard: true,
        ..Default::default()
    }
}

#[derive(Debug, Clone)]
pub enum BackendCommand {
    Write(Vec<u8>),
    /// Clipboard paste. Encoded against the live terminal mode (bracketed
    /// paste, mode 2004) and written to the PTY as one contiguous frame.
    Paste(String),
    Scroll(i32),
    ScrollToTop,
    ScrollToBottom,
    SelectStart(SelectionType, f32, f32),
    SelectUpdate(f32, f32),
    ClearSelection,
    ProcessLink(LinkAction, Point),
    MouseReport(MouseButton, Modifiers, Point, bool),
}

#[derive(Debug, Clone)]
pub enum MouseMode {
    Sgr,
    Normal(bool),
}

impl From<TermMode> for MouseMode {
    fn from(term_mode: TermMode) -> Self {
        if term_mode.contains(TermMode::SGR_MOUSE) {
            MouseMode::Sgr
        } else if term_mode.contains(TermMode::UTF8_MOUSE) {
            MouseMode::Normal(true)
        } else {
            MouseMode::Normal(false)
        }
    }
}

#[derive(Debug, Clone)]
pub enum MouseButton {
    LeftButton = 0,
    MiddleButton = 1,
    RightButton = 2,
    LeftMove = 32,
    MiddleMove = 33,
    RightMove = 34,
    NoneMove = 35,
    ScrollUp = 64,
    ScrollDown = 65,
    Other = 99,
}

#[derive(Debug, Clone)]
pub enum LinkAction {
    Clear,
    Hover,
    Open,
}

/// How long a desired size must hold still before it is committed. Longer
/// than the gap between live-resize steps at 60 Hz or faster, so it elapses
/// only once a drag pauses or ends.
pub const RESIZE_SETTLE: Duration = Duration::from_millis(50);

/// Longest a desired size may wait for a commit while it keeps changing, so
/// the grid tracks a long drag instead of freezing at its pre-drag size.
pub const RESIZE_MAX_HOLD: Duration = Duration::from_millis(130);

/// The delay to hand `request_repaint_after` for a size due in `due_in`.
/// egui subtracts the predicted frame time from every delay, so a size due now
/// must still ask for a pass one frame out, or it becomes an immediate repaint
/// at the same size.
pub fn resize_wake_delay(due_in: Duration, predicted_dt: f32) -> Duration {
    let frame = Duration::from_secs_f32(predicted_dt);
    due_in.max(frame) + frame
}

/// Where a held size stands at a given instant. See
/// [`TerminalBackend::held_resize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldResize {
    /// Not due yet; due after this long unless the size changes.
    Waiting(Duration),
    /// The size stopped changing, or this is the terminal's first layout.
    Settled,
    /// Still changing and held for [`RESIZE_MAX_HOLD`]. The host commits one
    /// such terminal per pass, the one with the oldest `held_since`.
    OverHeld { held_since: Instant },
}

impl HeldResize {
    fn due_in(self) -> Duration {
        match self {
            Self::Waiting(delay) => delay,
            Self::Settled | Self::OverHeld { .. } => Duration::ZERO,
        }
    }
}

/// The cell grid a layout implies. Cell dimensions are part of it because a
/// font-size change reflows the shell exactly like a pane-size change does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResizeGeometry {
    lines: u16,
    cols: u16,
    cell_height: u16,
    cell_width: u16,
}

impl ResizeGeometry {
    /// `None` for a layout that yields no rows or no columns — a zero-sized or
    /// not-yet-laid-out pane, which the shell must never be told about.
    fn derive(layout_size: Size, font_size: Size) -> Option<Self> {
        let lines = (layout_size.height / font_size.height.floor()) as u16;
        let cols = (layout_size.width / font_size.width.floor()) as u16;
        if lines == 0 || cols == 0 {
            return None;
        }
        Some(Self {
            lines,
            cols,
            cell_height: font_size.height as u16,
            cell_width: font_size.width as u16,
        })
    }

    fn of(size: &TerminalSize) -> Self {
        Self {
            lines: size.num_lines,
            cols: size.num_cols,
            cell_height: size.cell_height,
            cell_width: size.cell_width,
        }
    }
}

/// The size the layout wants and the terminal does not have yet.
#[derive(Debug, Clone, Copy)]
struct PendingResize {
    geometry: ResizeGeometry,
    /// The pixel layout, which must hold still too: a slow drag keeps the
    /// same cell grid for several frames while the pane is still moving, and
    /// committing on that grid match reflows mid-drag (stint 1224).
    layout_size: Size,
    /// When the desired size last changed. A repeat observation of the same
    /// size does not move it, so extra passes cannot make a size look settled.
    changed_at: Instant,
    /// When this size first differed from the committed one.
    held_since: Instant,
}

impl PendingResize {
    fn status(&self, first_layout: bool, now: Instant) -> HeldResize {
        if first_layout {
            return HeldResize::Settled;
        }
        let settle = RESIZE_SETTLE
            .saturating_sub(now.saturating_duration_since(self.changed_at));
        if settle.is_zero() {
            return HeldResize::Settled;
        }
        let hold = RESIZE_MAX_HOLD
            .saturating_sub(now.saturating_duration_since(self.held_since));
        if hold.is_zero() {
            return HeldResize::OverHeld {
                held_since: self.held_since,
            };
        }
        HeldResize::Waiting(settle.min(hold))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TerminalSize {
    pub cell_width: u16,
    pub cell_height: u16,
    num_cols: u16,
    num_lines: u16,
    layout_size: Size,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            cell_width: 1,
            cell_height: 1,
            num_cols: 80,
            num_lines: 50,
            layout_size: Size::default(),
        }
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.num_lines as usize
    }

    fn columns(&self) -> usize {
        self.num_cols as usize
    }

    fn last_column(&self) -> Column {
        Column(self.num_cols as usize - 1)
    }

    fn bottommost_line(&self) -> Line {
        Line(self.num_lines as i32 - 1)
    }
}

impl From<TerminalSize> for WindowSize {
    fn from(size: TerminalSize) -> Self {
        Self {
            num_lines: size.num_lines,
            num_cols: size.num_cols,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        }
    }
}

pub struct TerminalBackend {
    pub id: u64,
    pub url_regex: RegexSearch,
    term: Arc<FairMutex<Term<EventProxy>>>,
    size: TerminalSize,
    shared_size: Arc<Mutex<TerminalSize>>,
    notifier: Notifier,
    last_content: RenderableContent,
    child_pid: u32,
    /// The pane's launch, owned by the lifecycle worker. Dropping this asks
    /// the worker to close it (`lifecycle`).
    #[cfg(unix)]
    _launch: lifecycle::LaunchKey,
    /// The master, for foreground queries, until the pty closes it.
    #[cfg(unix)]
    foreground: pane_pty::Foreground,
    pub lines_written: AtomicU64,
    /// Capture accounting and the last atomic grid snapshot. Full-screen TUIs
    /// redraw the alternate screen in place, so cursor-row movement alone
    /// cannot account for every update.
    capture_state: Mutex<CaptureState>,
    max_scroll_limit: usize,
    /// Diagnostic tap on the exact byte stream handed to the PTY writer.
    /// `None` in production (zero overhead); a test calls [`Self::enable_input_tap`]
    /// to record every byte `write` sends, so host integration tests can assert
    /// that a keystroke (Tab → `0x09`, Escape → `0x1b`, …) actually reached the
    /// terminal — without depending on a live child process echoing it back.
    /// Mirrors the cross-crate observation rationale of [`crate::diag`].
    input_tap: Mutex<Option<Vec<u8>>>,
    /// Number of grid reflows actually committed to the PTY and the alacritty
    /// grid. Observable so the resize-debounce regression test can assert a
    /// multi-frame drag coalesces instead of reflowing once per frame.
    resize_commits: u64,
    /// Key holds of the program in this PTY. Owned here, not by the view, so
    /// the host can end them when the pane loses the keyboard whether or not
    /// it is rendered (`release_held_keys`).
    pub(crate) keyboard: crate::keyboard::KeyboardEncoder,
    /// The size the layout wants, until the host commits it.
    pending_resize: Option<PendingResize>,
    /// When a resize last reached the PTY.
    last_resize_commit_at: Option<Instant>,
}

#[derive(Default)]
struct CaptureState {
    prev_produced: usize,
    oldest_row: String,
    grid_snapshot: Vec<String>,
    redraw_delta: Option<(u64, u64, Vec<String>)>,
}

impl TerminalBackend {
    pub fn new(
        id: u64,
        app_context: egui::Context,
        pty_event_proxy_sender: Sender<(u64, PtyEvent)>,
        settings: BackendSettings,
    ) -> Result<Self> {
        let dynamic_colors = settings.dynamic_colors.clone();
        let config = terminal_config();
        let terminal_size = TerminalSize::default();
        let (event_sender, event_receiver) = mpsc::channel();
        let event_proxy = EventProxy(event_sender);
        let mut term = Term::new(config, &terminal_size, event_proxy.clone());
        let mut initial_grid = GridSnapshot::default();
        initial_grid.update_from(term.grid());
        let initial_content = RenderableContent {
            grid: initial_grid,
            selectable_range: None,
            terminal_mode: *term.mode(),
            terminal_size,
            cursor: term.grid_mut().cursor_cell().clone(),
            hovered_hyperlink: None,
            cursor_visible: term.mode().contains(TermMode::SHOW_CURSOR),
            cursor_shape: term.cursor_style().shape,
        };
        let term = Arc::new(FairMutex::new(term));
        let reaped_exit_status: Arc<Mutex<Option<PtyExitStatus>>> =
            Arc::new(Mutex::new(None));
        #[cfg(unix)]
        let (pty, launch) = pane_pty::prepare(
            id,
            settings,
            terminal_size.into(),
            {
                let proxy = event_proxy.clone();
                Box::new(move |bytes: Vec<u8>| {
                    proxy.send_event(Event::PtyWrite(
                        String::from_utf8_lossy(&bytes).into_owned(),
                    ));
                })
            },
            reaped_exit_status.clone(),
        )?;
        #[cfg(unix)]
        let foreground = launch.foreground.clone();
        #[cfg(not(unix))]
        let (pty, child_pid) = {
            // The command line is one string there. cmd reads the rest of it
            // as written; every other shell undoes the standard quoting.
            let is_cmd = std::path::Path::new(&settings.shell)
                .file_stem()
                .is_some_and(|name| name.eq_ignore_ascii_case("cmd"));
            let shell = if settings.shell.contains(' ') {
                format!("\"{}\"", settings.shell)
            } else {
                settings.shell
            };
            let options = tty::Options {
                shell: Some(tty::Shell::new(shell, settings.args)),
                escape_args: !is_cmd,
                working_directory: settings.working_directory,
                env: settings.env,
                ..tty::Options::default()
            };
            let inner = tty::new(&options, terminal_size.into(), id)?;
            // The host tells a pane's own commands from outside ones by this
            // pid. Other pid consumers (lsof / pgrep / busy detection) are
            // Unix-gated in shell.rs.
            let child_pid = inner.child_watcher().pid().map_or(0, |pid| pid.get());
            let proxy = event_proxy.clone();
            let reply = Box::new(move |bytes: Vec<u8>| {
                proxy.send_event(Event::PtyWrite(
                    String::from_utf8_lossy(&bytes).into_owned(),
                ));
            });
            let reader =
                tap::TapReader::new(PtyOutput(inner), settings.byte_tap, reply);
            (ReapingPty { reader, exit_status: reaped_exit_status.clone() }, child_pid)
        };
        // No shell exists until the reader runs (`pane_pty`): a failure
        // before that drops `pty` here, which closes its masters and waits
        // for nothing.
        failpoint("poller")?;
        let pty_event_loop = EventLoop::new(
            term.clone(),
            event_proxy,
            pty,
            DRAIN_ON_EXIT,
            false,
        )?;
        let event_loop_sender = pty_event_loop.channel();
        #[cfg(unix)]
        let reader = event_loop_sender.clone();
        let notifier = Notifier(event_loop_sender.clone());
        let event_notifier = Notifier(event_loop_sender);
        let url_regex = RegexSearch::new(r#"(ipfs:|ipns:|magnet:|mailto:|gemini://|gopher://|https://|http://|news:|file://|git://|ssh:|ftp://)[^\u{0000}-\u{001F}\u{007F}-\u{009F}<>"\s{-}\^⟨⟩`]+"#).unwrap();
        let shared_size = Arc::new(Mutex::new(terminal_size));
        // Weak, not Arc: the `Term` owns an `EventProxy` sender for the very
        // channel this thread reads. A strong handle here would keep that
        // sender alive forever, and alacritty sends no `Event::Exit` on
        // `Msg::Shutdown`, so the thread and the whole scrollback grid would
        // outlive the pane (stint 1651).
        let event_term = Arc::downgrade(&term);
        let shared_size_clone = shared_size.clone();
        // The subscription starts before the reader, so a failure to start
        // it leaves no reader behind (the unstarted loop drops here).
        failpoint("subscription")?;
        let _pty_event_subscription = std::thread::Builder::new()
            .name(format!("pty_event_subscription_{}", id))
            .spawn(move || {
                // The channel closes once every sender is gone: the `Term`
                // (dropped with the backend and the PTY event loop), the event
                // loop's proxy and the tap callback (both dropped when the
                // loop exits on `Msg::Shutdown`).
                while let Ok(event) = event_receiver.recv() {
                    let pty_event = match event {
                        Event::ColorRequest(index, formatter) => {
                            let color = event_term.upgrade().and_then(|term| {
                                resolve_dynamic_color(
                                    &term,
                                    &dynamic_colors,
                                    index,
                                )
                            });
                            if let Some(color) = color {
                                event_notifier
                                    .notify(formatter(color).into_bytes());
                            }
                            continue;
                        }
                        // Write responses directly back to the PTY so programs like fzf
                        // that query cursor position (ESC[6n) or text-area size don't hang.
                        Event::PtyWrite(text) => {
                            event_notifier.notify(text.into_bytes());
                            continue;
                        }
                        Event::TextAreaSizeRequest(formatter) => {
                            let size = *shared_size_clone.lock().unwrap();
                            event_notifier
                                .notify(formatter(size.into()).into_bytes());
                            continue;
                        }
                        Event::ClipboardStore(_, _)
                        | Event::ClipboardLoad(_, _) => continue,
                        Event::ChildExit(code) => PtyEvent::ChildExit(code),
                        Event::Title(title) => PtyEvent::Title(title),
                        Event::ResetTitle => PtyEvent::ResetTitle,
                        Event::Bell => PtyEvent::Bell,
                        Event::Wakeup => PtyEvent::Wakeup,
                        Event::MouseCursorDirty => PtyEvent::MouseCursorDirty,
                        Event::CursorBlinkingChange => {
                            PtyEvent::CursorBlinkingChange
                        }
                        Event::Exit => {
                            let status = reaped_exit_status
                                .lock()
                                .unwrap()
                                .unwrap_or(PtyExitStatus::Unknown);
                            PtyEvent::Exit(status)
                        }
                    };
                    let is_exit = matches!(pty_event, PtyEvent::Exit(_));
                    // If the receiver is gone (app shutting down) just exit.
                    if pty_event_proxy_sender.send((id, pty_event)).is_err() {
                        break;
                    }
                    crate::diag::diag_note("terminal_pty_output");
                    app_context.clone().request_repaint();
                    if is_exit {
                        break;
                    }
                }
                log::info!("egui_term: pty_event_subscription_{id} exited");
            })?;
        // A launcher thread starts alacritty's reader, so a failure to
        // create threads is an error here rather than a panic on this
        // thread. If alacritty's own spawn panics on the launcher, the loop
        // drops there and the registration report below never comes.
        // Unix only: there the registration report proves the reader runs.
        #[cfg(unix)]
        {
            let start_reader = move || drop(pty_event_loop.spawn());
            match failpoint("launcher") {
                Ok(()) => std::thread::Builder::new()
                    .name(format!("pty-launch-{id}"))
                    .spawn(start_reader)
                    .map(drop)?,
                Err(error) => return Err(error),
            }
        }
        #[cfg(not(unix))]
        let _pty_event_loop_thread = pty_event_loop.spawn();
        // The reader is running. Spawn the shell once its registration is
        // known; on any failure, shut the reader down: it drops the pty.
        #[cfg(unix)]
        let (launch, child_pid) = launch.spawn(reader).inspect_err(|_| {
            let _ = notifier.0.send(Msg::Shutdown);
        })?;

        Ok(Self {
            id,
            url_regex,
            term: term.clone(),
            size: terminal_size,
            shared_size,
            notifier,
            last_content: initial_content,
            child_pid,
            #[cfg(unix)]
            _launch: launch,
            #[cfg(unix)]
            foreground,
            lines_written: AtomicU64::new(0),
            capture_state: Mutex::new(CaptureState::default()),
            max_scroll_limit: 10_000,
            input_tap: Mutex::new(None),
            resize_commits: 0,
            keyboard: crate::keyboard::KeyboardEncoder::default(),
            pending_resize: None,
            last_resize_commit_at: None,
        })
    }

    pub fn process_command(&mut self, cmd: BackendCommand) {
        let term = self.term.clone();
        let mut term = term.lock();
        match cmd {
            BackendCommand::Write(input) => {
                self.write(input);
                term.scroll_display(Scroll::Bottom);
            },
            BackendCommand::Paste(text) => {
                let bracketed = term.mode().contains(TermMode::BRACKETED_PASTE);
                let frame = paste::encode_paste(&text, bracketed);
                log::info!(
                    "terminal paste: bracketed={bracketed} input_bytes={} written_bytes={}",
                    text.len(),
                    frame.len()
                );
                self.write(frame);
                term.scroll_display(Scroll::Bottom);
            },
            BackendCommand::Scroll(delta) => {
                self.scroll(&mut term, delta);
            },
            BackendCommand::ScrollToTop => {
                log::info!("terminal scroll: jump to top");
                term.grid_mut().scroll_display(Scroll::Top);
            },
            BackendCommand::ScrollToBottom => {
                log::info!("terminal scroll: jump to bottom");
                term.grid_mut().scroll_display(Scroll::Bottom);
            },
            BackendCommand::SelectStart(selection_type, x, y) => {
                self.start_selection(&mut term, selection_type, x, y);
            },
            BackendCommand::SelectUpdate(x, y) => {
                self.update_selection(&mut term, x, y);
            },
            BackendCommand::ClearSelection => {
                term.selection = None;
            },
            BackendCommand::ProcessLink(link_action, point) => {
                self.process_link_action(&term, link_action, point);
            },
            BackendCommand::MouseReport(button, modifiers, point, pressed) => {
                self.process_mouse_report(button, modifiers, point, pressed);
            },
        };
    }

    pub fn selection_point(
        x: f32,
        y: f32,
        terminal_size: &TerminalSize,
        display_offset: usize,
    ) -> Point {
        // Pointer coordinates and committed cell dimensions are logical
        // points. The renderer rounds final cell edges, not the grid pitch:
        // rounding the pitch here accumulates drift at fractional UI scales
        // and disagrees with the half-cell boundary used by selection_side.
        let col = (x / terminal_size.cell_width as f32) as usize;
        let col = min(Column(col), Column(terminal_size.num_cols as usize - 1));

        let line = (y / terminal_size.cell_height as f32) as usize;
        let line = min(line, terminal_size.num_lines as usize - 1);

        viewport_to_point(display_offset, Point::new(line, col))
    }

    pub fn selectable_content(&self) -> String {
        let mut result = String::new();
        // The snapshot only holds the visible viewport, so read the live
        // grid — a selection that starts in scrollback but ends at the live
        // view would otherwise silently drop all cells above the visible top.
        // This runs on user action (copy), never per frame.
        if let Some(range) = self.last_content.selectable_range {
            let term = self.term.lock();
            let grid = term.grid();
            // The range was captured at the last sync; the grid may have
            // scrolled or shrunk since. Clamp to current bounds so indexing
            // cannot panic.
            let start = clamp_point(grid, range.start);
            let end = clamp_point(grid, range.end);
            // iter_from excludes the start point, so grab the first character
            // explicitly before the loop — same pattern used in open_link().
            result.push(grid.index(start).c);
            let mut prev_line: Option<Line> = Some(start.line);
            let last_col = grid.last_column();
            for indexed in grid.iter_from(start) {
                if indexed.point > end {
                    break;
                }
                if range.contains(indexed.point) {
                    if let Some(prev) = prev_line {
                        if prev != indexed.point.line {
                            // Only insert a newline if the previous row was NOT
                            // soft-wrapped (WRAPLINE flag on its last cell).
                            let was_wrapped = grid[prev][last_col]
                                .flags
                                .contains(CellFlags::WRAPLINE);
                            // Trim trailing spaces from the completed line
                            let trimmed_len =
                                result.trim_end_matches(' ').len();
                            result.truncate(trimmed_len);
                            if !was_wrapped {
                                result.push('\n');
                            }
                        }
                    }
                    result.push(indexed.c);
                    prev_line = Some(indexed.point.line);
                }
            }
            // Trim trailing spaces from the last line
            let trimmed_len = result.trim_end_matches(' ').len();
            result.truncate(trimmed_len);
        }
        result
    }

    pub fn sync(&mut self) -> &RenderableContent {
        let term = self.term.clone();
        let mut terminal = term.lock();
        let selectable_range = match &terminal.selection {
            Some(s) => s.to_range(&terminal),
            None => None,
        };

        // Full-screen TUIs (e.g. Claude Code) use `ALT_SCREEN`.
        //
        // In that mode we must ensure Plexi's scrollback is empty.
        // If we only clear on ALT_SCREEN exit, any scrollback frames that
        // accumulated *during* the session can still get exposed when the
        // user scrolls up.
        let was_alt_screen = self
            .last_content
            .terminal_mode
            .contains(TermMode::ALT_SCREEN);
        let is_alt_screen = terminal.mode().contains(TermMode::ALT_SCREEN);
        if !was_alt_screen && is_alt_screen {
            // Drop any stale history and reset display offset.
            terminal.grid_mut().clear_history();
        }

        let cursor = terminal.grid_mut().cursor_cell().clone();
        self.last_content.grid.update_from(terminal.grid());
        self.last_content.selectable_range = selectable_range;
        self.last_content.cursor = cursor.clone();
        let keyboard_mode =
            *terminal.mode() & TermMode::KITTY_KEYBOARD_PROTOCOL;
        if keyboard_mode
            != self.last_content.terminal_mode
                & TermMode::KITTY_KEYBOARD_PROTOCOL
        {
            log::info!(
                "terminal {} keyboard protocol: {:?}",
                self.id,
                keyboard_mode
            );
        }
        self.last_content.terminal_mode = *terminal.mode();
        self.last_content.terminal_size = self.size;
        self.last_content.cursor_visible =
            terminal.mode().contains(TermMode::SHOW_CURSOR);
        self.last_content.cursor_shape = terminal.cursor_style().shape;
        self.last_content()
    }

    pub fn last_content(&self) -> &RenderableContent {
        &self.last_content
    }

    /// Input precedes painting, and the PTY can negotiate after the last
    /// rendered snapshot. Encode against the current parser state.
    pub(crate) fn keyboard_mode(&self) -> TermMode {
        *self.term.lock().mode() & TermMode::KITTY_KEYBOARD_PROTOCOL
    }

    /// Ends every key hold, for when this terminal stops owning the keyboard
    /// (window blurred, focus moved, overlay opened, pane hidden): it will
    /// never receive those physical releases. Writes the release reports the
    /// program asked for as a plain write, so the viewport does not jump.
    pub fn release_held_keys(&mut self) {
        if !self.keyboard.is_holding() {
            return;
        }
        let releases = self.keyboard.release_held(self.keyboard_mode());
        if !releases.is_empty() {
            log::info!(
                "kitty keyboard: pane {} lost the keyboard mid-hold; sent {} bytes of key releases",
                self.id,
                releases.len()
            );
            self.write(releases);
        }
    }

    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }

    /// The launch key the lifecycle worker knows this pane's shell by.
    #[cfg(all(unix, any(test, feature = "testing")))]
    pub fn launch_key(&self) -> u64 {
        self._launch.key()
    }

    /// Process-group id currently in the foreground of this PTY, via
    /// `tcgetpgrp` on the master. `None` once the pty is closed (the shell
    /// exited or the pane closed), when the query fails, or off Unix.
    pub fn foreground_pid(&self) -> Option<i32> {
        #[cfg(unix)]
        {
            let master = self.foreground.read().unwrap_or_else(|e| e.into_inner());
            let pgid = unsafe { libc::tcgetpgrp((*master)?) };
            (pgid > 0).then_some(pgid)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Advance `lines_written` to account for newly written terminal lines.
    ///
    /// Stint 0385: grid *capacity* (`total = screen_lines + history_size`)
    /// only grows once scrollback has engaged. A fresh pane with fewer real
    /// lines than the viewport height has `history_size == 0` and a constant
    /// `screen_lines`, so `total` never changes while the cursor advances
    /// through blank rows already counted in `screen_lines` — every line
    /// written during that entire early-pane regime went undetected, and
    /// `--from-cursor <n>` returned an empty delta no matter how much new
    /// output arrived. `history_size + cursor.line` is the actual absolute
    /// count of lines produced (it advances on every linefeed, whether the
    /// cursor is still moving down inside the screen or already at the
    /// bottom and pushing rows into history), so use that instead.
    ///
    /// Always updates `prev_produced` — including on terminal resize-down or
    /// a redraw that moves the cursor back up (e.g. full-screen clear) — so
    /// the next call correctly counts lines written after the jump instead
    /// of re-counting a spurious negative-then-positive swing.
    fn advance_cursor(
        &self,
        grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>,
        screen_lines: usize,
        history_size: usize,
        is_alt_screen: bool,
    ) {
        use alacritty_terminal::index::{Column, Line};
        let mut state = self.capture_state.lock().unwrap();
        let previous_cursor = self.lines_written.load(Ordering::Relaxed);
        let cursor_line = grid.cursor.point.line.0.max(0) as usize;
        let produced = history_size + cursor_line;
        let advanced_by_stream = produced > state.prev_produced;
        if advanced_by_stream {
            let delta = produced - state.prev_produced;
            self.lines_written
                .fetch_add(delta as u64, Ordering::Relaxed);
        }
        // Always update prev_produced — handles resize and cursor jumps correctly.
        state.prev_produced = produced;
        // Saturation: history at max means oldest rows may scroll off without
        // changing `total`. Detect one scrolled line per call via row comparison.
        if history_size > 0 && history_size == self.max_scroll_limit {
            let oldest: String = {
                let row = &grid[Line(-(history_size as i32))];
                (0..grid.columns()).map(|c| row[Column(c)].c).collect()
            };
            if state.oldest_row != oldest {
                self.lines_written.fetch_add(1, Ordering::Relaxed);
                state.oldest_row = oldest;
            }
        }

        // Screen rows only: the alternate screen has no history, and entering
        // it compares against the screen it replaced.
        let snapshot = Self::capture_lines_from_grid(grid, screen_lines);
        if is_alt_screen && !state.grid_snapshot.is_empty() && snapshot != state.grid_snapshot {
            let changed: Vec<String> = snapshot
                .iter()
                .zip(&state.grid_snapshot)
                .filter(|(current, previous)| current != previous)
                .map(|(current, _)| current.clone())
                .collect();
            if !changed.is_empty() {
                let stream_cursor = self.lines_written.load(Ordering::Relaxed);
                let redraw_cursor = previous_cursor.saturating_add(changed.len() as u64);
                let new_cursor = stream_cursor.max(redraw_cursor);
                self.lines_written.store(new_cursor, Ordering::Relaxed);
                state.redraw_delta =
                    Some((previous_cursor, new_cursor, changed));
            }
        } else {
            state.redraw_delta = None;
        }
        state.grid_snapshot = snapshot;
    }

    fn capture_lines_from_grid(
        grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>,
        n: usize,
    ) -> Vec<String> {
        use alacritty_terminal::index::Line;
        if n == 0 {
            return Vec::new();
        }
        let screen_lines = grid.screen_lines();
        let history_size = grid.history_size();
        let total = screen_lines + history_size;
        let take = n.min(total);
        let first = screen_lines as i32 - take as i32;
        let last = screen_lines as i32 - 1;
        (first..=last)
            .map(|line_idx| Self::row_text(grid, Line(line_idx)))
            .collect()
    }

    fn row_text(
        grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>,
        line: alacritty_terminal::index::Line,
    ) -> String {
        use alacritty_terminal::index::Column;
        #[cfg(test)]
        tests::ROWS_READ.with(|rows| rows.set(rows.get() + 1));
        let row = &grid[line];
        let mut s: String = (0..grid.columns())
            .map(|col_idx| row[Column(col_idx)].c)
            .collect();
        s.truncate(s.trim_end().len());
        s
    }

    /// The last `n` rows of the whole buffer, ignoring trailing blank rows.
    /// Walks up from the bottom: this runs per frame under the term lock.
    fn capture_last_content_lines(
        grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>,
        n: usize,
    ) -> Vec<String> {
        use alacritty_terminal::index::Line;
        let top = -(grid.history_size() as i32);
        let mut lines: Vec<String> = (top..grid.screen_lines() as i32)
            .rev()
            .map(|line_idx| Self::row_text(grid, Line(line_idx)))
            .skip_while(|line| line.is_empty())
            .take(n)
            .collect();
        lines.reverse();
        lines
    }

    /// Read the last `n` lines from the PTY scrollback buffer.
    ///
    /// Returns a `Vec<String>` of at most `n` entries, ordered oldest → newest.
    /// Each string has trailing whitespace stripped. Read-only — does not affect
    /// PTY state or scrollback position.
    pub fn capture_lines(&self, n: usize) -> Vec<String> {
        if n == 0 {
            return Vec::new();
        }
        let term = self.term.lock();
        Self::capture_last_content_lines(term.grid(), n)
    }

    /// Read the last `n` lines and the current cursor in one atomic snapshot.
    ///
    /// Avoids the TOCTOU between calling `capture_lines` and reading
    /// `lines_written` separately — both values are derived from the same
    /// term lock.
    pub fn capture_lines_with_cursor(&self, n: usize) -> (Vec<String>, u64) {
        let term = self.term.lock();
        let grid = term.grid();
        let screen_lines = grid.screen_lines();
        let history_size = grid.history_size();
        let is_alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        self.advance_cursor(grid, screen_lines, history_size, is_alt_screen);
        let lw = self.lines_written.load(Ordering::Relaxed);
        let captured = Self::capture_last_content_lines(grid, n);
        (captured, lw)
    }

    /// Read lines written after `cursor` from the PTY scrollback buffer.
    ///
    /// Returns `(lines, new_cursor, missed)`:
    /// - `lines`: content since cursor, ordered oldest → newest
    /// - `new_cursor`: opaque value — pass back as `cursor` on next call
    /// - `missed`: true if lines scrolled off between reads (cursor too old)
    ///
    /// When `cursor == 0`, returns all available buffer content.
    pub fn capture_lines_since(&self, cursor: u64) -> (Vec<String>, u64, bool) {
        let term = self.term.lock();
        let grid = term.grid();
        let screen_lines = grid.screen_lines();
        let history_size = grid.history_size();
        let total = screen_lines + history_size;
        let is_alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        self.advance_cursor(grid, screen_lines, history_size, is_alt_screen);
        let lines_written = self.lines_written.load(Ordering::Relaxed);
        if lines_written == 0 {
            return (Vec::new(), 0, false);
        }
        if let Some((_, new_cursor, lines)) = self
            .capture_state
            .lock()
            .unwrap()
            .redraw_delta
            .as_ref()
            .filter(|(redraw_cursor, _, _)| *redraw_cursor == cursor)
        {
            return (lines.clone(), *new_cursor, false);
        }
        if is_alt_screen && cursor > 0 && cursor < lines_written {
            // Alternate-screen redraws do not enter scrollback. If another
            // capture consumer advanced the snapshot beyond this cursor, the
            // exact delta is no longer reconstructable; return the full
            // visible frame and say so instead of silently reporting a
            // scrollback-shaped partial delta.
            return (
                Self::capture_last_content_lines(grid, total),
                lines_written,
                true,
            );
        }

        let oldest_available = lines_written.saturating_sub(total as u64);
        let missed = cursor > 0 && cursor < oldest_available;
        let start = if missed || cursor == 0 {
            0
        } else {
            (cursor.saturating_sub(oldest_available)) as usize
        };
        let lines_to_take = total.saturating_sub(start);

        let captured = if lines_to_take == 0 {
            Vec::new()
        } else {
            Self::capture_lines_from_grid(grid, lines_to_take)
        };

        (captured, lines_written, missed)
    }

    fn process_link_action(
        &mut self,
        terminal: &Term<EventProxy>,
        link_action: LinkAction,
        point: Point,
    ) {
        match link_action {
            LinkAction::Hover => {
                self.last_content.hovered_hyperlink = self.regex_match_at(
                    terminal,
                    point,
                    &mut self.url_regex.clone(),
                );
            },
            LinkAction::Clear => {
                self.last_content.hovered_hyperlink = None;
            },
            LinkAction::Open => {
                self.open_link(terminal);
            },
        };
    }

    /// `terminal` is passed in because the caller (`process_command`) already
    /// holds the term lock — `FairMutex` is not reentrant, so locking here
    /// would deadlock.
    fn open_link(&self, terminal: &Term<EventProxy>) {
        if let Some(range) = &self.last_content.hovered_hyperlink {
            let grid = terminal.grid();
            // The hover range was captured against an earlier grid state;
            // clamp so indexing cannot panic if the grid scrolled since.
            let start = clamp_point(grid, *range.start());
            let end = clamp_point(grid, *range.end());

            // For multi-row URLs the range spans blank padding cells at the
            // end of each wrapped row. Filter to URL-valid chars only so those
            // spaces do not corrupt the reconstructed URL string.
            let first_c = grid.index(start).c;
            let mut url = String::new();
            if is_url_char(first_c) {
                url.push(first_c);
            }
            for indexed in grid.iter_from(start) {
                if is_url_char(indexed.c) {
                    url.push(indexed.c);
                }
                if indexed.point >= end {
                    break;
                }
            }

            let url = url
                .trim_end_matches(|c| {
                    matches!(c, '.' | ',' | ')' | ';' | ':' | '!' | '?')
                })
                .to_string();
            log::info!(
                "egui_term: open_link url={:?} rows={}..={}",
                url,
                start.line,
                end.line
            );
            if let Err(e) = open::that(&url) {
                log::warn!("egui_term: failed to open link {:?}: {}", url, e);
            }
        }
    }

    fn process_mouse_report(
        &self,
        button: MouseButton,
        modifiers: Modifiers,
        point: Point,
        pressed: bool,
    ) {
        let mut mods = 0;
        if modifiers.contains(Modifiers::SHIFT) {
            mods += 4;
        }
        if modifiers.contains(Modifiers::ALT) {
            mods += 8;
        }
        if modifiers.contains(Modifiers::COMMAND) {
            mods += 16;
        }

        match MouseMode::from(self.last_content().terminal_mode) {
            MouseMode::Sgr => {
                self.sgr_mouse_report(point, button as u8 + mods, pressed)
            },
            MouseMode::Normal(is_utf8) => {
                if pressed {
                    self.normal_mouse_report(
                        point,
                        button as u8 + mods,
                        is_utf8,
                    )
                } else {
                    self.normal_mouse_report(point, 3 + mods, is_utf8)
                }
            },
        }
    }

    fn sgr_mouse_report(&self, point: Point, button: u8, pressed: bool) {
        let c = if pressed { 'M' } else { 'm' };

        let msg = format!(
            "\x1b[<{};{};{}{}",
            button,
            point.column + 1,
            point.line + 1,
            c
        );

        self.write(msg.into_bytes());
    }

    fn normal_mouse_report(&self, point: Point, button: u8, is_utf8: bool) {
        let Point { line, column } = point;
        let max_point = if is_utf8 { 2015 } else { 223 };

        if line >= max_point || column >= max_point {
            return;
        }

        let mut msg = vec![b'\x1b', b'[', b'M', 32 + button];

        let mouse_pos_encode = |pos: usize| -> Vec<u8> {
            let pos = 32 + 1 + pos;
            let first = 0xC0 + pos / 64;
            let second = 0x80 + (pos & 63);
            vec![first as u8, second as u8]
        };

        if is_utf8 && column >= Column(95) {
            msg.append(&mut mouse_pos_encode(column.0));
        } else {
            msg.push(32 + 1 + column.0 as u8);
        }

        if is_utf8 && line >= 95 {
            msg.append(&mut mouse_pos_encode(line.0 as usize));
        } else {
            msg.push(32 + 1 + line.0 as u8);
        }

        self.write(msg);
    }

    fn start_selection(
        &mut self,
        terminal: &mut Term<EventProxy>,
        selection_type: SelectionType,
        x: f32,
        y: f32,
    ) {
        let location = Self::selection_point(x, y, &self.size, terminal.grid().display_offset());
        log::info!(
            "terminal_selection: start pane={} cell={}x{} point={:?} type={:?}",
            self.id,
            self.size.cell_width,
            self.size.cell_height,
            location,
            selection_type
        );
        terminal.selection = Some(Selection::new(
            selection_type,
            location,
            Self::selection_side(x, &self.size),
        ));
    }

    fn update_selection(&mut self, terminal: &mut Term<EventProxy>, x: f32, y: f32) {
        let display_offset = terminal.grid().display_offset();
        if let Some(ref mut selection) = terminal.selection {
            let location = Self::selection_point(x, y, &self.size, display_offset);
            selection.update(location, Self::selection_side(x, &self.size));
        }
    }

    fn selection_side(x: f32, size: &TerminalSize) -> Side {
        let width = size.cell_width as f32;
        // Beyond the grid, stay at the outer edge of the clamped cell rather
        // than wrapping the side back to Left in unused pane space.
        if x >= width * size.num_cols as f32 || x.max(0.0) % width >= width / 2.0 {
            Side::Right
        } else {
            Side::Left
        }
    }

    /// Record the size this frame's layout wants. Paint only reports: the
    /// commit happens in the host's logic pass, on [`Self::held_resize`].
    pub fn observe_layout(
        &mut self,
        layout_size: Size,
        font_size: Size,
        now: Instant,
    ) {
        let Some(geometry) = ResizeGeometry::derive(layout_size, font_size)
        else {
            // Degenerate layout (zero rows or columns): there is no grid to
            // give the shell, and a pending one would be equally meaningless.
            self.pending_resize = None;
            return;
        };

        if geometry == ResizeGeometry::of(&self.size) {
            // Sub-pixel layout drift with an identical cell grid: record it,
            // but the shell's view of the world has not changed.
            self.pending_resize = None;
            self.size.layout_size = layout_size;
            return;
        }

        self.pending_resize = Some(match self.pending_resize {
            Some(pending)
                if pending.geometry == geometry
                    && pending.layout_size == layout_size =>
            {
                pending
            },
            Some(pending) => PendingResize {
                geometry,
                layout_size,
                changed_at: now,
                held_since: pending.held_since,
            },
            None => PendingResize {
                geometry,
                layout_size,
                changed_at: now,
                held_since: now,
            },
        });
    }

    /// Where the held size stands at `now`; `None` when nothing is held.
    pub fn held_resize(&self, now: Instant) -> Option<HeldResize> {
        self.pending_resize
            .map(|pending| pending.status(self.resize_commits == 0, now))
    }

    /// How long until the held size is due; `None` when nothing is held.
    pub fn resize_due_in(&self, now: Instant) -> Option<Duration> {
        self.held_resize(now).map(HeldResize::due_in)
    }

    /// Commit the held size: the only path to `SIGWINCH`. `clock` is read
    /// once this terminal's lock is held, so the quiet window its program's
    /// redraw falls in starts when the resize actually reaches it, however
    /// long earlier reflows or the lock took. Returns whether a resize was
    /// committed.
    pub fn commit_held_resize(
        &mut self,
        clock: impl FnOnce() -> Instant,
    ) -> bool {
        let Some(pending) = self.pending_resize.take() else {
            return false;
        };
        let term = self.term.clone();
        let mut term = term.lock();
        let now = clock();
        log::info!(
            "terminal {} resize commit: {}x{} cells, held {}ms",
            self.id,
            pending.geometry.cols,
            pending.geometry.lines,
            now.saturating_duration_since(pending.held_since).as_millis(),
        );
        self.commit_resize(&mut term, pending.layout_size, pending.geometry, now);
        true
    }

    /// When a resize last reached the PTY.
    pub fn last_resize_commit_at(&self) -> Option<Instant> {
        self.last_resize_commit_at
    }

    fn commit_resize(
        &mut self,
        terminal: &mut Term<EventProxy>,
        layout_size: Size,
        geometry: ResizeGeometry,
        now: Instant,
    ) {
        self.size = TerminalSize {
            layout_size,
            cell_height: geometry.cell_height,
            cell_width: geometry.cell_width,
            num_lines: geometry.lines,
            num_cols: geometry.cols,
        };
        *self.shared_size.lock().unwrap() = self.size;
        self.resize_commits += 1;
        self.last_resize_commit_at = Some(now);

        self.notifier.on_resize(self.size.into());
        terminal.resize(TermSize::new(
            geometry.cols as usize,
            geometry.lines as usize,
        ));
        terminal.scroll_display(Scroll::Bottom);
    }

    /// A hash of the text on screen, how much has scrolled into history and
    /// which screen is shown. Output that rewrites the screen to the same text
    /// (a timer repaint, an invisible escape sequence) leaves it unchanged.
    pub fn visible_text_fingerprint(&self) -> u64 {
        text_fingerprint(&self.term.lock())
    }

    /// How many grid reflows (PTY `SIGWINCH` + alacritty reflow) this terminal
    /// has committed. Monotonic for the life of the backend.
    pub fn resize_commits(&self) -> u64 {
        self.resize_commits
    }

    /// Width in pixels of one cell of the committed grid.
    pub fn committed_cell_width(&self) -> u16 {
        self.size.cell_width
    }

    /// The grid geometry the PTY was last told about, as `(cols, lines)`.
    pub fn committed_grid(&self) -> (u16, u16) {
        (self.size.num_cols, self.size.num_lines)
    }

    fn write<I: Into<Cow<'static, [u8]>>>(&self, input: I) {
        let bytes: Cow<'static, [u8]> = input.into();
        if let Ok(mut tap) = self.input_tap.lock() {
            if let Some(buf) = tap.as_mut() {
                buf.extend_from_slice(&bytes);
            }
        }
        self.notifier.notify(bytes);
    }

    /// Start recording every byte handed to the PTY writer. Diagnostic/test
    /// only — production never enables the tap. Idempotent; re-enabling clears
    /// the buffer.
    pub fn enable_input_tap(&self) {
        if let Ok(mut tap) = self.input_tap.lock() {
            *tap = Some(Vec::new());
        }
    }

    /// Take and clear the bytes recorded since [`Self::enable_input_tap`].
    /// Returns empty if the tap was never enabled.
    pub fn take_input_tap(&self) -> Vec<u8> {
        self.input_tap
            .lock()
            .ok()
            .and_then(|mut tap| tap.as_mut().map(std::mem::take))
            .unwrap_or_default()
    }

    fn scroll(&mut self, terminal: &mut Term<EventProxy>, delta_value: i32) {
        if delta_value != 0 {
            let scroll = Scroll::Delta(delta_value);
            if terminal
                .mode()
                .contains(TermMode::ALTERNATE_SCROLL | TermMode::ALT_SCREEN)
            {
                let line_cmd = if delta_value > 0 { b'A' } else { b'B' };
                let mut content = vec![];

                for _ in 0..delta_value.abs() {
                    content.push(0x1b);
                    content.push(b'O');
                    content.push(line_cmd);
                }

                self.notifier.notify(content);
            } else {
                terminal.grid_mut().scroll_display(scroll);
            }
        }
    }

    /// Search the full scrollback + screen for all matches of the given regex.
    /// Returns a Vec of Match ranges ordered top-to-bottom.
    pub fn search_scrollback(&self, regex: &mut RegexSearch) -> Vec<Match> {
        let term = self.term.lock();
        let history_size = term.grid().history_size() as i32;
        let screen_lines = term.grid().screen_lines() as i32;
        let start_line = Line(-(history_size));
        let end_line = Line(screen_lines - 1);
        let start = Point::new(start_line, Column(0));
        let end = Point::new(end_line, term.last_column());
        RegexIter::new(start, end, Direction::Right, &term, regex).collect()
    }

    /// Scroll the display so that the given line (in absolute grid coordinates)
    /// is visible in the viewport. Returns the new display_offset.
    pub fn scroll_to_line(&mut self, target_line: Line) -> usize {
        let term = self.term.clone();
        let mut term = term.lock();
        let history_size = term.grid().history_size() as i32;
        // target_line is in grid coords: negative = scrollback, 0..screen_lines = screen
        // display_offset is how many lines above bottom we are scrolled
        // line 0 is at display_offset=0, line -(history_size) is at display_offset=history_size
        let desired_offset = (-target_line.0).max(0) as usize;
        let desired_offset = desired_offset.min(history_size as usize);
        // Scroll to bottom first, then up by desired_offset
        term.grid_mut().scroll_display(Scroll::Bottom);
        if desired_offset > 0 {
            term.grid_mut()
                .scroll_display(Scroll::Delta(desired_offset as i32));
        }
        term.grid().display_offset()
    }

    /// Based on alacritty/src/display/hint.rs > regex_match_at
    /// Retrieve the match, if the specified point is inside the content matching the regex.
    ///
    /// If the match terminates at the right edge of a row that is NOT marked
    /// `WRAPLINE` (i.e. a client-wrapped row produced by tools like Claude Code,
    /// git, bat, etc. that emit a literal `\n` at their own `$COLUMNS` boundary),
    /// extend the match across the visual wrap so URLs stay clickable as a
    /// single unit. See `extend_url_match_across_client_wraps`.
    fn regex_match_at(
        &self,
        terminal: &Term<EventProxy>,
        point: Point,
        regex: &mut RegexSearch,
    ) -> Option<Match> {
        let m = visible_regex_match_iter(terminal, regex)
            .find(|rm| rm.contains(&point))?;
        Some(extend_url_match_across_client_wraps(terminal, m))
    }
}

/// Return true if `c` is in the URL character set used by `url_regex` —
/// i.e. it would be accepted by `[^\u{0000}-\u{001F}\u{007F}-\u{009F}<>"\s{-}\^⟨⟩\`]`.
/// Keep this in exact sync with the regex in `TerminalBackend::new`.
///
/// Note: inside a regex character class, `{-}` parses as the inclusive range
/// `{` (U+007B) .. `}` (U+007D), which covers `{`, `|`, `}` — NOT a literal
/// `-`. That is why plain hyphens ARE valid URL chars (e.g. `foo-bar.com`).
/// Clamp a point captured against an earlier grid state to the current
/// grid's indexable bounds: line within [-history_size, screen_lines) and
/// column within [0, last_column]. Indexing an out-of-bounds point panics.
fn clamp_point(grid: &Grid<Cell>, point: Point) -> Point {
    let top = Line(-(grid.history_size() as i32));
    let bottom = Line(grid.screen_lines() as i32 - 1);
    Point::new(
        point.line.max(top).min(bottom),
        min(point.column, grid.last_column()),
    )
}

fn is_url_char(c: char) -> bool {
    // C0 / DEL / C1 control ranges.
    if ('\u{0000}'..='\u{001F}').contains(&c)
        || ('\u{007F}'..='\u{009F}').contains(&c)
    {
        return false;
    }
    // Explicit terminators from the regex char class.
    // `{-}` in the class is the range `{`..=`}` = `{`, `|`, `}`.
    if matches!(c, '<' | '>' | '"' | '{' | '|' | '}' | '^' | '⟨' | '⟩' | '`')
    {
        return false;
    }
    // All whitespace (regex `\s`).
    if c.is_whitespace() {
        return false;
    }
    true
}

/// Extend a URL match across a line-wrap boundary.
///
/// Two wrap kinds are handled:
///
/// * **WRAPLINE (alacritty soft-wrap)** — the terminal itself wrapped the line
///   because it ran out of columns. The last cell of the row carries
///   `CellFlags::WRAPLINE`. Alacritty's `RegexIter` may or may not follow this
///   boundary depending on version; we handle it explicitly for safety.
///
/// * **Client-wrap** — a CLI tool (git, cargo, bat, Claude Code, …) wrapped the
///   line itself by emitting a literal `\n`, possibly before filling the full
///   row width. The cell at `end` does NOT have `WRAPLINE` set, and cells
///   between `end` and `last_column` are blank padding.
///
/// In both cases we peek at column 0 of the next row. If it holds a URL-valid
/// character the match is extended rightward along that row until the first
/// non-URL character. The loop continues until the URL genuinely ends
/// mid-row or the bottom of the grid is reached.
///
/// The heuristic is conservative: a false negative leaves a URL unclickable
/// (identical to prior behaviour), while a false positive would attach
/// unrelated text to the URL.
fn extend_url_match_across_client_wraps(
    terminal: &Term<EventProxy>,
    m: Match,
) -> Match {
    let grid = terminal.grid();
    let last_col = terminal.last_column();
    let bottom = terminal.bottommost_line();

    let start = *m.start();
    let mut end = *m.end();

    loop {
        let end_cell: &Cell = &grid[end];
        let is_wrapline = end_cell.flags.contains(CellFlags::WRAPLINE);

        if !is_wrapline {
            // Client-wrap: the tool emitted `\n` before (or at) the right
            // edge, leaving cells from end.column+1 through last_col as blank
            // padding. Only bridge when the URL fills at least 25 % of the
            // terminal width — this accepts tool-wrapped URLs in terminals up
            // to ~4× the tool's wrap width while rejecting short prose URLs
            // like `Visit https://example.com\nNext step` where bridging would
            // corrupt the opened URL.
            if end.column.0.saturating_mul(4) < last_col.0 {
                break;
            }
            let trailing_all_spaces = ((end.column.0 + 1)..=last_col.0)
                .all(|c| grid[Point::new(end.line, Column(c))].c == ' ');
            if !trailing_all_spaces {
                break;
            }
        }

        // Don't walk past the last visible/scrollback row we can index.
        let next_line = end.line + 1;
        if next_line > bottom {
            break;
        }

        // Peek the first cell of the next row. Only bridge if it looks like a
        // direct continuation of the URL — i.e. a non-whitespace URL-valid
        // character sits at column 0.
        let first_point = Point::new(next_line, Column(0));
        let first_cell: &Cell = &grid[first_point];
        if !is_url_char(first_cell.c) {
            break;
        }

        // Commit the bridge: advance end to (next_line, 0), then walk right
        // along the new row until the URL char class breaks or we hit the
        // right edge.
        end = first_point;
        let mut col = Column(0);
        while col < last_col {
            let peek = Column(col.0 + 1);
            let peek_cell: &Cell = &grid[Point::new(next_line, peek)];
            if !is_url_char(peek_cell.c) {
                break;
            }
            col = peek;
        }
        end.column = col;

        // If we stopped before the right edge, the URL has genuinely ended.
        if col != last_col {
            log::info!(
                "egui_term: url extended across wrap: {}..={}",
                start.line,
                end.line
            );
            break;
        }
        // Otherwise loop: another wrap may continue the URL further.
    }

    start..=end
}

/// Copied from alacritty/src/display/hint.rs:
/// Iterate over all visible regex matches.
fn visible_regex_match_iter<'a>(
    term: &'a Term<EventProxy>,
    regex: &'a mut RegexSearch,
) -> impl Iterator<Item = Match> + 'a {
    let viewport_start = Line(-(term.grid().display_offset() as i32));
    let viewport_end = viewport_start + term.bottommost_line();
    let mut start =
        term.line_search_left(Point::new(viewport_start, Column(0)));
    let mut end = term.line_search_right(Point::new(viewport_end, Column(0)));
    start.line = start.line.max(viewport_start - 100);
    end.line = end.line.min(viewport_end + 100);

    RegexIter::new(start, end, Direction::Right, term, regex)
        .skip_while(move |rm| rm.end().line < viewport_start)
        .take_while(move |rm| rm.start().line <= viewport_end)
}

fn resolve_dynamic_color(
    term: &Arc<FairMutex<Term<EventProxy>>>,
    dynamic_colors: &HashMap<usize, [u8; 3]>,
    index: usize,
) -> Option<Rgb> {
    if let Some(color) = term.lock().colors()[index] {
        return Some(color);
    }

    dynamic_colors.get(&index).map(|[r, g, b]| Rgb {
        r: *r,
        g: *g,
        b: *b,
    })
}

/// Viewport-only snapshot of the alacritty grid, refreshed by
/// [`TerminalBackend::sync`] each frame. Holds exactly the cells the
/// renderer paints — the visible screen at the current display offset —
/// never scrollback. Cloning the full `Grid` here (screen + up to 10k
/// history rows, under the `FairMutex` the PTY reader thread contends
/// for) was the dominant per-frame cost and stalled the UI thread for
/// seconds on large terminals. Paths that genuinely need scrollback
/// (`selectable_content`, `open_link`, the capture APIs) read the live
/// `Term` under its lock at call time instead.
pub struct GridSnapshot {
    cells: Vec<Indexed<Cell>>,
    display_offset: usize,
    pub cursor: SnapshotCursor,
}

pub struct SnapshotCursor {
    pub point: Point,
}

impl Default for GridSnapshot {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            display_offset: 0,
            cursor: SnapshotCursor {
                point: Point::new(Line(0), Column(0)),
            },
        }
    }
}

impl GridSnapshot {
    pub fn display_offset(&self) -> usize {
        self.display_offset
    }

    pub fn display_iter(&self) -> std::slice::Iter<'_, Indexed<Cell>> {
        self.cells.iter()
    }

    /// Refill from the live grid, reusing the existing allocation so the
    /// steady state performs no heap allocation.
    fn update_from(&mut self, grid: &Grid<Cell>) {
        self.display_offset = grid.display_offset();
        self.cursor.point = grid.cursor.point;
        self.cells.clear();
        self.cells.extend(grid.display_iter().map(|indexed| Indexed {
            point: indexed.point,
            cell: indexed.cell.clone(),
        }));
    }
}

pub struct RenderableContent {
    pub grid: GridSnapshot,
    pub hovered_hyperlink: Option<RangeInclusive<Point>>,
    pub selectable_range: Option<SelectionRange>,
    pub cursor: Cell,
    pub terminal_mode: TermMode,
    pub terminal_size: TerminalSize,
    pub cursor_visible: bool,
    pub cursor_shape: CursorShape,
}

impl Default for RenderableContent {
    fn default() -> Self {
        Self {
            grid: GridSnapshot::default(),
            hovered_hyperlink: None,
            selectable_range: None,
            cursor: Cell::default(),
            terminal_mode: TermMode::empty(),
            terminal_size: TerminalSize::default(),
            cursor_visible: true,
            cursor_shape: CursorShape::default(),
        }
    }
}

/// Shuts the PTY loop down; its thread closes the masters. The `_launch`
/// field then asks the lifecycle worker to close the shell, which it does
/// once the masters are closed. Nothing here waits.
impl Drop for TerminalBackend {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

/// Windows: alacritty's ConPTY, recording the exit code it reports.
#[cfg(not(unix))]
struct ReapingPty {
    reader: tap::TapReader<PtyOutput>,
    exit_status: Arc<Mutex<Option<PtyExitStatus>>>,
}

/// Reads the ConPTY it owns, so a tap can sit in front.
#[cfg(not(unix))]
struct PtyOutput(tty::Pty);

#[cfg(not(unix))]
impl std::io::Read for PtyOutput {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        tty::EventedReadWrite::reader(&mut self.0).read(buf)
    }
}

#[cfg(not(unix))]
impl ReapingPty {
    fn pty(&mut self) -> &mut tty::Pty {
        &mut self.reader.inner_mut().0
    }
}

#[cfg(not(unix))]
impl tty::EventedReadWrite for ReapingPty {
    type Reader = tap::TapReader<PtyOutput>;
    type Writer = <tty::Pty as tty::EventedReadWrite>::Writer;

    unsafe fn register(
        &mut self,
        poll: &Arc<polling::Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> Result<()> {
        unsafe { self.pty().register(poll, interest, poll_opts) }
    }

    fn reregister(
        &mut self,
        poll: &Arc<polling::Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> Result<()> {
        self.pty().reregister(poll, interest, poll_opts)
    }

    fn deregister(&mut self, poll: &Arc<polling::Poller>) -> Result<()> {
        self.pty().deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        &mut self.reader
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.pty().writer()
    }
}

#[cfg(not(unix))]
impl OnResize for ReapingPty {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.pty().on_resize(window_size);
    }
}

#[cfg(not(unix))]
impl tty::EventedPty for ReapingPty {
    fn next_child_event(&mut self) -> Option<tty::ChildEvent> {
        let event = self.pty().next_child_event();
        if let Some(tty::ChildEvent::Exited(code)) = &event {
            *self.exit_status.lock().unwrap() =
                Some(code.map_or(PtyExitStatus::Unknown, PtyExitStatus::Code));
        }
        event
    }
}

#[derive(Clone)]
pub struct EventProxy(mpsc::Sender<Event>);


impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event.clone());
    }
}

#[cfg(test)]
mod held_resize_tests {
    use super::*;

    fn pending(at: Instant) -> PendingResize {
        PendingResize {
            geometry: ResizeGeometry {
                lines: 24,
                cols: 80,
                cell_height: 16,
                cell_width: 8,
            },
            layout_size: Size::default(),
            changed_at: at,
            held_since: at,
        }
    }

    #[test]
    fn repeated_observations_inside_the_settle_are_never_due() {
        let t0 = Instant::now();
        let held = pending(t0);
        for ms in [0, 1, 16, 33, 49] {
            let now = t0 + Duration::from_millis(ms);
            assert_eq!(
                held.status(false, now),
                HeldResize::Waiting(RESIZE_SETTLE - Duration::from_millis(ms))
            );
        }
        assert_eq!(held.status(false, t0 + RESIZE_SETTLE), HeldResize::Settled);
    }

    #[test]
    fn a_changed_size_resets_the_settle_but_not_the_hold() {
        let t0 = Instant::now();
        let changed = t0 + Duration::from_millis(40);
        let held = PendingResize {
            changed_at: changed,
            ..pending(t0)
        };
        assert_eq!(
            held.status(false, t0 + RESIZE_SETTLE),
            HeldResize::Waiting(Duration::from_millis(40))
        );
    }

    #[test]
    fn continuous_change_is_due_at_the_max_hold() {
        let t0 = Instant::now();
        let now = t0 + RESIZE_MAX_HOLD;
        let held = PendingResize {
            changed_at: now - Duration::from_millis(1),
            ..pending(t0)
        };
        assert_eq!(
            held.status(false, now),
            HeldResize::OverHeld { held_since: t0 }
        );
    }

    #[test]
    fn a_size_due_now_still_wakes_one_frame_out() {
        let frame = 1.0 / 60.0;
        let after_egui = |due| {
            resize_wake_delay(due, frame)
                .saturating_sub(Duration::from_secs_f32(frame))
        };
        assert_eq!(after_egui(Duration::ZERO), Duration::from_secs_f32(frame));
        assert_eq!(after_egui(RESIZE_SETTLE), RESIZE_SETTLE);
    }

    #[test]
    fn the_commit_stamp_is_taken_with_the_terminal_lock_held() {
        let (tx, _rx) = mpsc::channel();
        let settings = crate::BackendSettings {
            shell: "/bin/sh".to_string(),
            ..Default::default()
        };
        let mut backend =
            TerminalBackend::new(1, egui::Context::default(), tx, settings)
                .expect("spawn backend");
        let now = Instant::now();
        let font = Size {
            width: 8.0,
            height: 16.0,
        };
        let layout = Size {
            width: 640.0,
            height: 320.0,
        };
        backend.observe_layout(layout, font, now);
        let term = backend.term.clone();
        let mut lock_held = false;
        assert!(backend.commit_held_resize(|| {
            lock_held = term.try_lock_unfair().is_none();
            now
        }));
        assert!(lock_held, "the stamp was read before the lock was acquired");
    }

    #[test]
    fn a_first_layout_is_due_at_once() {
        let t0 = Instant::now();
        assert_eq!(pending(t0).status(true, t0), HeldResize::Settled);
    }
}

#[cfg(test)]
mod tests {
    use super::is_url_char;
    use super::TerminalBackend;

    #[test]
    fn selection_points_match_rendered_grid_at_fractional_scales() {
        use super::TerminalSize;
        for ppp in [1.0, 1.1, 1.3, 2.0, 2.2, 2.6] {
            for width in [7, 8, 9, 11] {
                let size = TerminalSize {
                    cell_width: width,
                    cell_height: 17,
                    num_cols: 160,
                    num_lines: 50,
                    ..Default::default()
                };
                for col in [0, 3, 40, 100, 159] {
                    for row in [0, 10, 49] {
                        // The renderer positions cells with the committed
                        // logical pitch, then rounds their final edges.
                        let left = (col as f32 * width as f32 * ppp).round() / ppp;
                        let right = ((col + 1) as f32 * width as f32 * ppp).round() / ppp;
                        let x = (left + right) / 2.0;
                        let y = (row as f32 + 0.5) * 17.0;
                        let point = TerminalBackend::selection_point(x, y, &size, 5);
                        assert_eq!(point.column.0, col, "ppp={ppp}, width={width}, x={x}");
                        assert_eq!(point.line.0, row - 5, "ppp={ppp}, y={y}");
                    }
                }
            }
        }
    }

    #[test]
    fn selection_drag_is_monotonic_and_clamps_to_outer_cell_edges() {
        use super::{
            Column, EventProxy, Line, Point, Selection, SelectionType, Side, Term, TerminalSize,
        };
        for width in [7, 8, 9, 11] {
            let size = TerminalSize {
                cell_width: width,
                cell_height: 17,
                num_cols: 160,
                num_lines: 50,
                ..Default::default()
            };
            let (sender, _receiver) = std::sync::mpsc::channel();
            let term = Term::new(super::terminal_config(), &size, EventProxy(sender));
            let mut selection = Selection::new(
                SelectionType::Simple,
                Point::new(Line(0), Column(0)),
                Side::Left,
            );
            let mut previous = 0;
            for step in 1..=(size.num_cols as usize + 3) * width as usize * 4 {
                let x = step as f32 / 4.0;
                let point = TerminalBackend::selection_point(x, 0.0, &size, 0);
                selection.update(point, TerminalBackend::selection_side(x, &size));
                let selected = selection
                    .to_range(&term)
                    .map_or(0, |range| range.end.column.0 + 1);
                assert!(
                    selected >= previous,
                    "width={width}, x={x}: {previous}->{selected}"
                );
                previous = selected;
            }
            assert_eq!(previous, size.num_cols as usize);
            for (x, side, col) in [
                (-30.0, Side::Left, 0),
                (0.0, Side::Left, 0),
                (width as f32 * 160.0 + 2.0, Side::Right, 159),
            ] {
                assert_eq!(TerminalBackend::selection_side(x, &size), side);
                assert_eq!(
                    TerminalBackend::selection_point(x, -20.0, &size, 7),
                    Point::new(Line(-7), Column(col))
                );
            }
            assert_eq!(
                TerminalBackend::selection_point(0.0, 9999.0, &size, 7).line,
                Line(42)
            );
        }
    }

    #[test]
    fn kitty_negotiation_queries_and_screen_stacks() {
        use super::{EventProxy, Term, TermMode, TerminalSize};
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut term = Term::new(
            super::terminal_config(),
            &TerminalSize {
                cell_width: 8,
                cell_height: 16,
                num_cols: 80,
                num_lines: 24,
                layout_size: crate::types::Size::default(),
            },
            EventProxy(sender),
        );
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        for (sequence, flags) in [
            ("\x1b[?u", 0),
            ("\x1b[>1u\x1b[?u", 1),
            ("\x1b[?1049h\x1b[?u", 0),
            ("\x1b[>10u\x1b[?u", 10),
            ("\x1b[>3u\x1b[?u", 3),
            ("\x1b[<u\x1b[?u", 10),
            ("\x1b[<u\x1b[?u", 0),
            ("\x1b[?1049l\x1b[?u", 1),
            ("\x1b[<u\x1b[?u", 0),
        ] {
            parser.advance(&mut term, sequence.as_bytes());
            let replies: Vec<_> = receiver
                .try_iter()
                .filter_map(|event| match event {
                    super::Event::PtyWrite(reply) => Some(reply),
                    _ => None,
                })
                .collect();
            assert_eq!(
                replies,
                [format!("\x1b[?{flags}u")],
                "sequence {sequence:?}"
            );
            assert_eq!(
                term.mode().contains(TermMode::REPORT_EVENT_TYPES),
                flags & 2 != 0
            );
        }
    }

    fn fingerprint_after(term: &mut super::Term<super::EventProxy>, bytes: &str) -> u64 {
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        parser.advance(term, bytes.as_bytes());
        super::text_fingerprint(term)
    }

    #[test]
    fn text_fingerprint_ignores_attributes_but_not_text_or_screen() {
        let mut term = scrolled_term();
        let base = super::text_fingerprint(&term);
        assert_eq!(
            fingerprint_after(&mut term, "\x1b[H\x1b[1;7;31m"),
            base,
            "an attribute change with no text is not a change"
        );
        assert_eq!(
            fingerprint_after(&mut term, "\x1b[1;1Hline16"),
            base,
            "rewriting the same text in a new style is not a change"
        );
        assert_ne!(
            fingerprint_after(&mut term, "\x1b[1;1HLINE16"),
            base,
            "different text is a change"
        );
        let text = super::text_fingerprint(&term);
        assert_ne!(
            fingerprint_after(&mut term, "\x1b[?1049h"),
            text,
            "switching to the alternate screen is a change"
        );
    }

    #[test]
    fn text_fingerprint_ignores_a_scrolled_back_view() {
        use alacritty_terminal::grid::Scroll;
        let mut term = scrolled_term();
        let base = super::text_fingerprint(&term);
        term.scroll_display(Scroll::Top);
        assert!(term.grid().display_offset() > 0, "test needs a scrolled view");
        assert_eq!(super::text_fingerprint(&term), base);
    }

    fn scrolled_term() -> super::Term<super::EventProxy> {
        use super::{EventProxy, Term, TerminalSize};
        let (sender, _receiver) = std::sync::mpsc::channel();
        let size = TerminalSize {
            cell_width: 8,
            cell_height: 16,
            num_cols: 10,
            num_lines: 5,
            layout_size: crate::types::Size::default(),
        };
        let mut term = Term::new(
            super::term::Config::default(),
            &size,
            EventProxy(sender),
        );
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        for i in 0..20 {
            parser.advance(&mut term, format!("line{i}\r\n").as_bytes());
        }
        term
    }

    /// The renderable snapshot must hold exactly the visible viewport —
    /// never scrollback — and refresh in place without growing its
    /// allocation. Cloning the full grid (screen + history) per frame was
    /// the dominant render cost on large terminals.
    #[test]
    fn grid_snapshot_holds_viewport_only_and_reuses_allocation() {
        use super::GridSnapshot;
        use alacritty_terminal::grid::{Dimensions, Scroll};

        let mut term = scrolled_term();
        assert!(term.grid().history_size() > 0, "test needs scrollback");

        let mut snapshot = GridSnapshot::default();
        snapshot.update_from(term.grid());
        assert_eq!(snapshot.cells.len(), 5 * 10);
        assert_eq!(snapshot.display_offset(), 0);
        assert_eq!(snapshot.cursor.point, term.grid().cursor.point);

        term.grid_mut().scroll_display(Scroll::Delta(3));
        let capacity = snapshot.cells.capacity();
        snapshot.update_from(term.grid());
        assert_eq!(snapshot.cells.len(), 5 * 10);
        assert_eq!(snapshot.display_offset(), 3);
        assert_eq!(snapshot.cells.capacity(), capacity);
    }

    /// Selection/link ranges are captured against an earlier grid state and
    /// replayed against the live grid; out-of-bounds points must clamp
    /// instead of panicking on index.
    #[test]
    fn clamp_point_bounds_stale_ranges() {
        use super::clamp_point;
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::index::{Column, Line, Point};

        let term = scrolled_term();
        let grid = term.grid();
        let history = grid.history_size() as i32;

        let clamped = clamp_point(grid, Point::new(Line(-999), Column(999)));
        assert_eq!(clamped, Point::new(Line(-history), Column(9)));

        let clamped = clamp_point(grid, Point::new(Line(999), Column(0)));
        assert_eq!(clamped, Point::new(Line(4), Column(0)));

        let in_bounds = Point::new(Line(2), Column(3));
        assert_eq!(clamp_point(grid, in_bounds), in_bounds);
    }

    /// The URL char predicate must mirror the negated class in `url_regex`:
    /// `[^\u{0000}-\u{001F}\u{007F}-\u{009F}<>"\s{-}\^⟨⟩\`]`.
    /// If these diverge, the cross-wrap extension will either stop too early
    /// or swallow non-URL text — regression-guard the obvious cases here.
    #[test]
    fn is_url_char_accepts_typical_url_bytes() {
        // `-` is a valid URL char (e.g. `foo-bar.com`); see the note in
        // `is_url_char` about `{-}` actually meaning the range `{`..=`}`.
        for c in [
            'a', 'Z', '0', '/', ':', '.', '?', '=', '&', '%', '#', '_', '+',
            '[', ']', '(', ')', '~', '-',
        ] {
            assert!(is_url_char(c), "expected {c:?} to be a URL char");
        }
    }

    #[test]
    fn is_url_char_rejects_terminators_and_whitespace() {
        for c in [
            ' ', '\t', '\n', '\r', '<', '>', '"', '{', '|', '}', '^', '⟨', '⟩',
            '`', '\u{0000}', '\u{001F}', '\u{007F}', '\u{0085}',
        ] {
            assert!(!is_url_char(c), "expected {c:?} to NOT be a URL char");
        }
    }

    /// Stint 1651: closing a pane whose child is still running (no natural
    /// `Event::Exit`) must end its `pty_event_subscription` thread and drop
    /// its `Term`. The thread owns the host-side sender, so the host receiver
    /// disconnecting is the observable proof that the thread returned.
    #[cfg(unix)]
    #[test]
    fn dropping_backends_ends_event_threads_and_frees_terms() {
        use super::settings::BackendSettings;
        use super::TerminalBackend;
        use std::sync::mpsc::{self, RecvTimeoutError};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        const PANES: u64 = 4;
        let mut panes = Vec::new();
        for id in 0..PANES {
            let (tx, rx) = mpsc::channel();
            let settings = BackendSettings {
                shell: "/bin/sleep".to_string(),
                args: vec!["3600".to_string()],
                ..Default::default()
            };
            let backend = TerminalBackend::new(
                id,
                egui::Context::default(),
                tx,
                settings,
            )
            .expect("spawn backend");
            let term = Arc::downgrade(&backend.term);
            panes.push((backend, rx, term));
        }

        let mut closed = Vec::new();
        for (backend, rx, term) in panes {
            drop(backend);
            closed.push((rx, term));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        for (id, (rx, term)) in closed.into_iter().enumerate() {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(_) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => panic!(
                        "pty_event_subscription_{id} still running 5 s after its backend dropped"
                    ),
                }
            }
            assert!(
                term.upgrade().is_none(),
                "Term of closed pane {id} is still alive after its event thread exited"
            );
        }
    }

    /// Stint 1650: only Unix drains on exit; ConPTY keeps alacritty's
    /// default, `false`.
    #[test]
    fn conpty_keeps_alacrittys_drain_default() {
        assert_eq!(super::DRAIN_ON_EXIT, cfg!(unix));
    }

    #[test]
    fn capture_tail_returns_the_last_content_rows() {
        use super::{EventProxy, Term, TerminalSize};
        let tail = |output: &str, n: usize| {
            let size = TerminalSize {
                num_cols: 20,
                num_lines: 5,
                ..Default::default()
            };
            let (sender, _receiver) = std::sync::mpsc::channel();
            let mut term =
                Term::new(super::terminal_config(), &size, EventProxy(sender));
            let mut parser: alacritty_terminal::vte::ansi::Processor =
                alacritty_terminal::vte::ansi::Processor::new();
            parser.advance(&mut term, output.as_bytes());
            TerminalBackend::capture_last_content_lines(term.grid(), n)
        };
        let numbered: String = (0..5000).map(|i| format!("l{i}\r\n")).collect();

        // Large scrollback.
        assert_eq!(tail(&numbered, 3), ["l4997", "l4998", "l4999"]);
        // Interior blanks stay and count toward n; trailing blanks do not.
        assert_eq!(tail("a\r\n\r\nb\r\n\r\n\r\n", 2), ["", "b"]);
        // Leading blanks survive when n reaches past the first content.
        assert_eq!(tail("\r\na", 20), ["", "a"]);
        // All blank.
        assert!(tail("", 8).is_empty());
        assert!(tail(&"\r\n".repeat(40), 8).is_empty());
        assert!(tail("a", 0).is_empty());
        // n above the total row count.
        let all = tail(&numbered, usize::MAX);
        assert_eq!(all.len(), 5000);
        assert_eq!((all[0].as_str(), all[4999].as_str()), ("l0", "l4999"));
        // Content only in history, with the whole screen blank.
        let scrolled = format!("old{}", "\r\n".repeat(30));
        assert_eq!(tail(&scrolled, 8), ["old"]);
    }

    thread_local! {
        pub(super) static ROWS_READ: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    /// Stint 2216: a cursor capture reads the screen and the rows it returns,
    /// never the rest of the scrollback, and its deltas stay exact.
    #[test]
    #[cfg(unix)]
    fn cursor_capture_cost_does_not_grow_with_scrollback() {
        use super::settings::BackendSettings;
        use super::TerminalBackend;
        use alacritty_terminal::grid::Dimensions;
        use std::sync::mpsc;

        let (tx, _rx) = mpsc::channel();
        let settings = BackendSettings {
            shell: "/bin/sleep".to_string(),
            args: vec!["3600".to_string()],
            ..Default::default()
        };
        let backend =
            TerminalBackend::new(1, egui::Context::default(), tx, settings)
                .expect("spawn backend");
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        let mut paint = |bytes: &[u8]| {
            parser.advance(&mut *backend.term.lock(), bytes);
        };
        let numbered: String = (0..5000).map(|i| format!("l{i}\r\n")).collect();
        paint(numbered.as_bytes());
        let screen = backend.term.lock().screen_lines();
        assert!(backend.term.lock().grid().history_size() > 4000);
        let rows_read = || ROWS_READ.with(|rows| rows.replace(0));

        rows_read();
        let (tail, cursor) = backend.capture_lines_with_cursor(3);
        assert_eq!(tail, ["l4997", "l4998", "l4999"]);
        // The screen snapshot, three returned rows and the blank cursor row.
        assert_eq!(rows_read(), screen + 4);

        paint(b"new-a\r\nnew-b\r\n");
        let (delta, cursor, missed) = backend.capture_lines_since(cursor);
        assert!(!missed);
        assert_eq!(delta, ["new-a", "new-b", ""]);
        assert_eq!(rows_read(), screen + delta.len());

        // Entering the alternate screen compares against the screen it
        // replaced; later repaints return exactly the changed rows.
        paint(b"\x1b[?1049h\x1b[Hframe-one\r\nstatus-one");
        let (entry, cursor, missed) = backend.capture_lines_since(cursor);
        assert!(!missed);
        assert_eq!(entry[..2], ["frame-one", "status-one"]);
        paint(b"\x1b[2;1Hstatus-two");
        rows_read();
        let (redraw, _, missed) = backend.capture_lines_since(cursor);
        assert!(!missed);
        assert_eq!(redraw, ["status-two"]);
        assert_eq!(rows_read(), screen);
    }

    /// Stint 0385: a fresh pane (few real lines, well under the viewport
    /// height, `history_size == 0`) must still report new output through
    /// `--from-cursor <cursor>` — this is the exact regime the old
    /// `total`-capacity heuristic in `advance_cursor` was blind to, since
    /// `total = screen_lines + history_size` doesn't change while the cursor
    /// is still advancing through blank rows already counted in
    /// `screen_lines`.
    #[test]
    #[cfg(unix)]
    fn capture_lines_since_reports_delta_before_scrollback_engages() {
        use super::settings::BackendSettings;
        use super::{BackendCommand, TerminalBackend};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // Poll instead of a fixed sleep — the PTY read thread delivers output
        // asynchronously and a fixed delay is either flaky (too short) or
        // slow (too long, padded for CI). `capture_lines(200)` reads directly
        // from the live shared grid, no `sync()` required.
        fn wait_for(backend: &TerminalBackend, needle: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if backend
                    .capture_lines(200)
                    .iter()
                    .any(|l| l.contains(needle))
                {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {needle:?} to appear in the pane"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let ctx = egui::Context::default();
        let (tx, _rx) = mpsc::channel();
        let settings = BackendSettings {
            shell: "/bin/sh".to_string(),
            ..Default::default()
        };
        let mut backend =
            TerminalBackend::new(1, ctx, tx, settings).expect("spawn backend");

        // First write establishes some initial content — deterministic,
        // rather than relying on the shell's startup banner formatting.
        backend.process_command(BackendCommand::Write(
            b"echo line-one\n".to_vec(),
        ));
        wait_for(&backend, "line-one");
        let (_lines, cursor, _missed) = backend.capture_lines_since(0);
        assert!(cursor > 0, "initial capture should report a nonzero cursor");

        backend.process_command(BackendCommand::Write(
            b"echo cursor-delta-exact\n".to_vec(),
        ));
        wait_for(&backend, "cursor-delta-exact");

        let (lines, new_cursor, missed) = backend.capture_lines_since(cursor);
        assert!(!missed, "capture must not report missed history");
        assert!(
            new_cursor > cursor,
            "cursor must advance after new output (was {cursor}, now {new_cursor})"
        );
        assert!(
            lines.iter().any(|l| l.contains("cursor-delta-exact")),
            "delta must include the newly written line, got: {lines:?}"
        );
    }

    /// Stint 0586: full-screen TUIs redraw the alternate screen in place, so
    /// the cursor can finish on the same row after producing an entirely new
    /// frame. The capture cursor must advance for that redraw and the delta
    /// must expose the changed frame instead of reporting an empty update.
    #[test]
    #[cfg(unix)]
    fn capture_lines_since_reports_alternate_screen_in_place_redraw() {
        use super::settings::BackendSettings;
        use super::TerminalBackend;
        use std::sync::mpsc;

        let ctx = egui::Context::default();
        let (tx, _rx) = mpsc::channel();
        let settings = BackendSettings {
            shell: "/bin/sleep".to_string(),
            args: vec!["3600".to_string()],
            ..Default::default()
        };
        let backend =
            TerminalBackend::new(1, ctx, tx, settings).expect("spawn backend");
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        // Apply each complete frame under the terminal lock. The idle child
        // produces no PTY output that could race a capture or echo markers.
        let mut paint = |bytes: &[u8]| {
            parser.advance(&mut *backend.term.lock(), bytes);
        };
        paint(b"\x1b[?1049h\x1b[Hframe-one\r\nstatus-one");
        let (_initial, cursor, missed) = backend.capture_lines_since(0);
        assert!(!missed);
        assert!(cursor > 0, "initial alternate-screen frame needs a cursor");

        // A TUI paints the next frame at the same coordinates and leaves the
        // terminal cursor on the same row. No shell-pane linefeed accounting
        // signal changes, but the visible content is entirely new.
        paint(b"\x1b[Hframe-two\r\nstatus-two");

        let (lines, new_cursor, missed) = backend.capture_lines_since(cursor);
        assert!(!missed, "in-place redraw must not look like lost history");
        assert!(
            new_cursor > cursor,
            "cursor must advance for an alternate-screen redraw (was {cursor}, now {new_cursor})"
        );
        assert!(
            lines.iter().any(|line| line.contains("frame-two"))
                && lines.iter().any(|line| line.contains("status-two")),
            "delta must include the redrawn TUI frame, got: {lines:?}"
        );

        // The returned redraw cursor must itself round-trip. A later repaint
        // that changes only one status row returns only that row, rather than
        // the whole alternate screen or another empty delta.
        paint(b"\x1b[2;1Hstatus-three");
        let (next_lines, final_cursor, missed) =
            backend.capture_lines_since(new_cursor);
        assert!(!missed);
        assert!(final_cursor > new_cursor);
        assert_eq!(
            next_lines,
            vec!["status-three".to_string()],
            "repeated in-place redraw must return exactly its changed row"
        );

        // A redraw can also leave the cursor on a different row. That cursor
        // motion must not suppress the changed-grid delta.
        paint(b"\x1b[1;1Hframe-four\x1b[3;1Hstatus-four");
        let (moved_lines, moved_cursor, missed) =
            backend.capture_lines_since(final_cursor);
        assert!(!missed);
        assert!(moved_cursor > final_cursor);
        assert_eq!(
            moved_lines,
            vec!["frame-four".to_string(), "status-four".to_string()],
            "cursor motion must preserve all repainted rows"
        );

        // Another capture consumer may advance through more than one redraw
        // before this cursor is polled. Alternate-screen history cannot
        // reconstruct those intermediate frames, so return the current full
        // frame with `missed=true` rather than a silent partial delta.
        paint(b"\x1b[Hframe-five");
        let _ = backend.capture_lines_with_cursor(200);
        paint(b"\x1b[Hframe-six");
        let _ = backend.capture_lines_with_cursor(200);
        let (stale_lines, stale_new_cursor, missed) =
            backend.capture_lines_since(moved_cursor);
        assert!(missed);
        assert!(stale_new_cursor > moved_cursor);
        assert!(
            stale_lines.iter().any(|line| line.contains("frame-six")),
            "stale alternate-screen cursor must receive the current full frame"
        );
    }

    #[cfg(unix)]
    fn spawn_and_await_exit(command: &str) -> super::PtyExitStatus {
        use super::settings::BackendSettings;
        use super::{PtyEvent, TerminalBackend};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let settings = BackendSettings {
            shell: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), command.to_string()],
            ..Default::default()
        };
        let _backend =
            TerminalBackend::new(1, ctx, tx, settings).expect("spawn backend");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok((_id, PtyEvent::Exit(status))) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                return status;
            }
        }
        panic!("timed out waiting for PtyEvent::Exit from command {command:?}");
    }

    #[test]
    #[cfg(unix)]
    fn pty_exit_retains_zero_nonzero_and_signal_status() {
        use super::PtyExitStatus;

        assert_eq!(
            spawn_and_await_exit("exit 0"),
            PtyExitStatus::Code(0),
            "clean child exit must report Code(0), not Unknown"
        );
        assert_eq!(
            spawn_and_await_exit("exit 17"),
            PtyExitStatus::Code(17),
            "nonzero child exit must preserve its exact exit code"
        );
        assert_eq!(
            spawn_and_await_exit("kill -9 $$"),
            PtyExitStatus::Signal(libc::SIGKILL),
            "signal-terminated child must preserve the terminating signal"
        );
    }
}

/// Stint 1184: real-PTY paste framing. The child puts the tty in raw mode,
/// optionally enables bracketed paste (`CSI ? 2004 h`), and logs every
/// `read(2)` as a hex line so framing is judged from what the program saw.
#[cfg(all(test, unix))]
mod paste_pty_tests {
    use super::settings::BackendSettings;
    use super::{BackendCommand, TerminalBackend};
    use alacritty_terminal::term::TermMode;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const CHILD: &str = r#"
import os, sys, tty, time, select
out, mode = sys.argv[1], sys.argv[2]
tty.setraw(0)
if mode == "on":
    sys.stdout.write("\x1b[?2004h"); sys.stdout.flush()
open(out + ".ready", "w").close()
log = open(out + ".reads", "w")
last = time.time()
while time.time() - last < 1.2:
    r, _, _ = select.select([0], [], [], 0.2)
    if r:
        b = os.read(0, 65536)
        log.write(b.hex() + "\n"); log.flush()
        last = time.time()
log.close()
open(out + ".done", "w").close()
"#;

    fn wait_for(
        deadline_secs: u64,
        what: &str,
        mut ready: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(deadline_secs);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    struct Outcome {
        reads: Vec<Vec<u8>>,
        tap: Vec<u8>,
    }

    impl Outcome {
        fn stream(&self) -> Vec<u8> {
            self.reads.concat()
        }
    }

    /// Spawn the child, paste `text` once, return what the child read and
    /// what the input tap recorded.
    fn paste_through_pty(tag: &str, bracketed: bool, text: &str) -> Outcome {
        let dir: PathBuf = std::env::temp_dir()
            .join(format!("egui_term_paste_{}_{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let out = dir.join("run").to_string_lossy().to_string();
        let ctx = egui::Context::default();
        let (tx, _rx) = mpsc::channel();
        let settings = BackendSettings {
            shell: "/usr/bin/python3".to_string(),
            args: vec![
                "-c".into(),
                CHILD.into(),
                out.clone(),
                if bracketed { "on" } else { "off" }.into(),
            ],
            ..Default::default()
        };
        let mut backend =
            TerminalBackend::new(1, ctx, tx, settings).expect("spawn backend");
        wait_for(10, "child ready", || {
            Path::new(&format!("{out}.ready")).exists()
        });
        if bracketed {
            // The host's own terminal model must have parsed `?2004h`.
            wait_for(10, "TermMode::BRACKETED_PASTE", || {
                backend
                    .term
                    .lock()
                    .mode()
                    .contains(TermMode::BRACKETED_PASTE)
            });
        } else {
            std::thread::sleep(Duration::from_millis(200));
            assert!(!backend
                .term
                .lock()
                .mode()
                .contains(TermMode::BRACKETED_PASTE));
        }
        backend.enable_input_tap();
        backend.process_command(BackendCommand::Paste(text.to_string()));
        let tap = backend.take_input_tap();
        wait_for(15, "child done", || {
            Path::new(&format!("{out}.done")).exists()
        });
        let reads = std::fs::read_to_string(format!("{out}.reads"))
            .expect("reads log")
            .lines()
            .map(unhex)
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        Outcome { reads, tap }
    }

    fn sample(n: usize) -> String {
        (0..n)
            .map(|i| {
                if i % 40 == 39 {
                    '\n'
                } else {
                    (b'a' + (i % 26) as u8) as char
                }
            })
            .collect()
    }

    const OPEN: &[u8] = b"\x1b[200~";
    const CLOSE: &[u8] = b"\x1b[201~";

    #[test]
    fn bracketed_paste_frames_payload_at_every_size() {
        for n in [100usize, 1000, 4000, 16000, 64000] {
            let text = sample(n);
            let o = paste_through_pty(&format!("sz{n}"), true, &text);
            assert!(
                o.reads.first().is_some_and(|r| r.starts_with(OPEN)),
                "size {n}: first read must start with ESC[200~, got {:?}",
                o.reads.first().map(|r| &r[..r.len().min(12)])
            );
            let stream = o.stream();
            assert!(
                stream.ends_with(CLOSE),
                "size {n}: stream must end with ESC[201~"
            );
            let body = &stream[OPEN.len()..stream.len() - CLOSE.len()];
            assert_eq!(
                body,
                text.as_bytes(),
                "size {n}: payload must be byte-identical"
            );
            assert_eq!(
                o.tap, stream,
                "size {n}: input tap must record the framed bytes"
            );
        }
    }

    #[test]
    fn bracketed_paste_strips_esc_and_etx_so_payload_cannot_close_frame() {
        let text = "before\x1b[201~echo pwned\n\x03after\x1b";
        let o = paste_through_pty("inject", true, text);
        let stream = o.stream();
        assert!(stream.starts_with(OPEN));
        assert!(stream.ends_with(CLOSE));
        let body = &stream[OPEN.len()..stream.len() - CLOSE.len()];
        assert_eq!(body, b"before[201~echo pwned\nafter");
        assert!(
            !body.contains(&0x1b) && !body.contains(&0x03),
            "payload must contain no ESC or ETX"
        );
        let closes =
            stream.windows(CLOSE.len()).filter(|w| *w == CLOSE).count();
        assert_eq!(closes, 1, "exactly one end marker, at the very end");
    }

    #[test]
    fn plain_mode_paste_converts_newlines_to_cr_without_markers() {
        let text = "one\ntwo\r\nthree\x1b\x03\nfour";
        let o = paste_through_pty("plain", false, text);
        assert_eq!(o.stream(), b"one\rtwo\rthree\rfour");
        assert_eq!(o.tap, o.stream());
    }
}

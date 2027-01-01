use crate::config::KeybindingsConfig;

// The command registry defines workspace shortcuts. The input router claims
// those chords before a focused view receives them. Local view input still
// owns text editing and the bare Escape fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// A new terminal to the right of the focused pane.
    SplitRight,
    /// A new terminal below the focused pane.
    SplitDown,
    Navigate(Direction),
    ClosePane,
    NewTab,
    /// Switch to the context in this row of the sidebar.
    SwitchContext(usize),
    NextTab,
    PrevTab,
    NextContext,
    PrevContext,
    MoveContextUp,
    MoveContextDown,
    Quit,
    ToggleSidebar,
    ToggleShortcuts,
    ToggleZoom,
    ToggleCommandPalette,
    RenamePane,
    IncreasePaneFontSize,
    DecreasePaneFontSize,
    ResetPaneFontSize,
    /// The whole interface, as a browser zooms a page.
    UiScaleUp,
    UiScaleDown,
    UiScaleReset,
    ScrollUp,
    ScrollDown,
    /// Show the palette's config files.
    OpenConfig,
    RenameContext,
    /// A new window to the right on the same grid row.
    NewPageRight,
    NewContext,
    ReloadConfig,
    FocusHistoryBack,
    FocusHistoryForward,
    /// Swap the focused pane with its neighbor, and follow it.
    SwapPane(Direction),
    /// Move the focused pane and leave focus where it was.
    SendPane(Direction),
    /// Make the focused pane's directory the context's root.
    SetContextRootFromCwd,
    ParkContext,
    CloseContext,
    SetupCli,
    CheckForUpdates,
    RestartToUpdate,
}

const fn cmd() -> egui::Modifiers {
    egui::Modifiers::COMMAND
}
const fn cmd_shift() -> egui::Modifiers {
    egui::Modifiers {
        shift: true,
        ..egui::Modifiers::COMMAND
    }
}
const fn cmd_ctrl() -> egui::Modifiers {
    egui::Modifiers {
        ctrl: true,
        ..egui::Modifiers::COMMAND
    }
}
const fn cmd_alt() -> egui::Modifiers {
    egui::Modifiers {
        alt: true,
        ..egui::Modifiers::COMMAND
    }
}
const fn alt() -> egui::Modifiers {
    egui::Modifiers::ALT
}
const fn alt_shift() -> egui::Modifiers {
    egui::Modifiers {
        shift: true,
        ..egui::Modifiers::ALT
    }
}
const fn cmd_alt_shift() -> egui::Modifiers {
    egui::Modifiers {
        alt: true,
        shift: true,
        ..egui::Modifiers::COMMAND
    }
}
const fn cmd_ctrl_alt() -> egui::Modifiers {
    egui::Modifiers {
        ctrl: true,
        alt: true,
        ..egui::Modifiers::COMMAND
    }
}
const fn cmd_shift_ctrl() -> egui::Modifiers {
    egui::Modifiers {
        shift: true,
        ctrl: true,
        ..egui::Modifiers::COMMAND
    }
}
#[path = "command_registry.rs"]
mod command_registry;
pub(crate) use command_registry::commands;

/// How a command reads in the palette.
pub(crate) struct PaletteCommandEntry {
    pub command: Action,
    pub name: &'static str,
    pub description: &'static str,
    pub search_text: &'static str,
    palette_rank: u8,
}

struct CommandBinding {
    id: &'static str,
    command: Action,
    chord: fn(&KeyBindings) -> Option<Chord>,
    context: BindingContext,
    exact: bool,
    no_repeat: bool,
    visibility: CommandVisibility,
}

enum CommandVisibility {
    Show(PaletteCommandEntry),
    Except {
        reason: &'static str,
    },
}

type Chord = (egui::Modifiers, egui::Key);

macro_rules! declare_bindings {
    ($($id:ident [$($alias:literal),*]: $mode:ident $default:tt $(/ $elsewhere:tt)? => $action:expr, $context:ident, $exact:literal, $no_repeat:literal;
        $visibility:ident($($spec:tt)*);)*) => {
        /// Effective host bindings rebuilt on configuration reload.
        #[derive(Clone)]
        pub struct KeyBindings {
            $(pub $id: declare_bindings!(@type $mode),)*
        }

        impl KeyBindings {
            fn defaults(mac: bool) -> Self {
                Self {
                    $($id: declare_bindings!(@pick mac $default $($elsewhere)?),)*
                }
            }
        }

        impl Default for KeyBindings {
            fn default() -> Self {
                // Tests press the Mac chords on every platform.
                Self::defaults(cfg!(any(target_os = "macos", test)))
            }
        }

        static COMMAND_BINDINGS: &[CommandBinding] = &[
            $(CommandBinding {
                id: stringify!($id),
                command: $action,
                chord: |bindings| declare_bindings!(@chord $mode bindings.$id),
                context: BindingContext::$context,
                exact: $exact,
                no_repeat: $no_repeat,
                visibility: declare_bindings!(@visibility $id $action, $visibility($($spec)*)),
            },)*
        ];

        impl KeyBindings {
            fn apply_overrides(&mut self, overrides: &KeybindingsConfig) {
                $(if let Some(value) = overrides.$id.as_deref() {
                    match parse_chord(value) {
                        Some(chord) => self.$id = declare_bindings!(@chord override $mode chord),
                        None => log::warn!("keybindings: invalid chord for '{}'; keeping default", stringify!($id)),
                    }
                })*
            }
        }
    };
    (@pick $mac:ident $default:tt) => { $default };
    (@pick $mac:ident $default:tt $elsewhere:tt) => { if $mac { $default } else { $elsewhere } };
    (@type default) => { Chord };
    (@type optional) => { Option<Chord> };
    (@chord default $value:expr) => { Some($value) };
    (@chord optional $value:expr) => { $value };
    (@chord override default $value:expr) => { $value };
    (@chord override optional $value:expr) => { Some($value) };
    (@visibility $id:ident $action:expr, Show($name:literal, $description:literal, $search:literal $(; $rank:literal)?)) => {
        CommandVisibility::Show(PaletteCommandEntry {
            command: $action,
            name: $name,
            description: $description,
            search_text: $search,
            palette_rank: declare_bindings!(@rank $($rank)?),
        })
    };
    (@rank) => { u8::MAX };
    (@rank $rank:literal) => { $rank };
    (@visibility $id:ident $action:expr, Except($label:literal, $reason:literal)) => {
        CommandVisibility::Except { reason: $reason }
    };
}
commands!(declare_bindings);

pub(crate) fn palette_commands() -> impl Iterator<Item = &'static PaletteCommandEntry> {
    static IN_PALETTE_ORDER: std::sync::LazyLock<Vec<&'static PaletteCommandEntry>> =
        std::sync::LazyLock::new(|| {
            let mut commands: Vec<_> = COMMAND_BINDINGS
                .iter()
                .filter_map(|entry| match &entry.visibility {
                    CommandVisibility::Show(command) => Some(command),
                    CommandVisibility::Except { reason, .. } => {
                        debug_assert!(!reason.is_empty());
                        None
                    }
                })
                .collect();
            commands.sort_by_key(|entry| entry.palette_rank);
            commands
        });
    IN_PALETTE_ORDER.iter().copied()
}

impl Action {
    /// The registry name, which is also the command's `[keybindings]` name.
    pub(crate) fn command_id(&self) -> &'static str {
        COMMAND_BINDINGS
            .iter()
            .find(|entry| entry.command == *self)
            .map_or("unregistered", |entry| entry.id)
    }
}

/// Parse a key combo string like `"cmd+shift+d"` into `(Modifiers, Key)`.
/// Returns `None` and logs a warning if the string is malformed or the key is unknown.
pub(crate) fn parse_chord(s: &str) -> Option<(egui::Modifiers, egui::Key)> {
    let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
    if parts.is_empty() {
        return None;
    }
    let (modifier_parts, key_part) = parts.split_at(parts.len() - 1);
    let key_str = key_part[0].to_lowercase();

    let mut mods = egui::Modifiers::NONE;
    for m in modifier_parts {
        match m.to_lowercase().as_str() {
            "cmd" | "command" | "super" => mods.command = true,
            "shift" => mods.shift = true,
            "ctrl" | "control" => mods.ctrl = true,
            "alt" | "opt" | "option" => mods.alt = true,
            other => {
                log::warn!("keybindings: unknown modifier '{other}' in '{s}'");
                return None;
            }
        }
    }

    let key = match key_str.as_str() {
        "a" => egui::Key::A,
        "b" => egui::Key::B,
        "c" => egui::Key::C,
        "d" => egui::Key::D,
        "e" => egui::Key::E,
        "f" => egui::Key::F,
        "g" => egui::Key::G,
        "h" => egui::Key::H,
        "i" => egui::Key::I,
        "j" => egui::Key::J,
        "k" => egui::Key::K,
        "l" => egui::Key::L,
        "m" => egui::Key::M,
        "n" => egui::Key::N,
        "o" => egui::Key::O,
        "p" => egui::Key::P,
        "q" => egui::Key::Q,
        "r" => egui::Key::R,
        "s" => egui::Key::S,
        "t" => egui::Key::T,
        "u" => egui::Key::U,
        "v" => egui::Key::V,
        "w" => egui::Key::W,
        "x" => egui::Key::X,
        "y" => egui::Key::Y,
        "z" => egui::Key::Z,
        "0" | "num0" => egui::Key::Num0,
        "1" | "num1" => egui::Key::Num1,
        "2" | "num2" => egui::Key::Num2,
        "3" | "num3" => egui::Key::Num3,
        "4" | "num4" => egui::Key::Num4,
        "5" | "num5" => egui::Key::Num5,
        "6" | "num6" => egui::Key::Num6,
        "7" | "num7" => egui::Key::Num7,
        "8" | "num8" => egui::Key::Num8,
        "9" | "num9" => egui::Key::Num9,
        "enter" | "return" => egui::Key::Enter,
        "escape" | "esc" => egui::Key::Escape,
        "tab" => egui::Key::Tab,
        "space" => egui::Key::Space,
        "backspace" => egui::Key::Backspace,
        "delete" | "del" => egui::Key::Delete,
        "up" | "arrowup" => egui::Key::ArrowUp,
        "down" | "arrowdown" => egui::Key::ArrowDown,
        "left" | "arrowleft" => egui::Key::ArrowLeft,
        "right" | "arrowright" => egui::Key::ArrowRight,
        "[" | "open_bracket" | "openbracket" => egui::Key::OpenBracket,
        "]" | "close_bracket" | "closebracket" => egui::Key::CloseBracket,
        "\\" | "backslash" => egui::Key::Backslash,
        "/" | "slash" => egui::Key::Slash,
        "," | "comma" => egui::Key::Comma,
        "." | "period" => egui::Key::Period,
        "=" | "equals" | "plus" => egui::Key::Equals,
        "-" | "minus" => egui::Key::Minus,
        other => {
            log::warn!("keybindings: unknown key '{other}' in '{s}'");
            return None;
        }
    };

    Some((mods, key))
}

/// Opaque repr for conflict detection: modifier bits + key discriminant.
fn binding_id(mods: egui::Modifiers, key: egui::Key) -> u64 {
    let mod_bits = (mods.command as u64)
        | ((mods.shift as u64) << 1)
        | ((mods.ctrl as u64) << 2)
        | ((mods.alt as u64) << 3);
    (mod_bits << 32) | (key as u64)
}

/// Build effective bindings from defaults and optional config overrides.
pub fn build_key_bindings(overrides: Option<&KeybindingsConfig>) -> KeyBindings {
    let mut bindings = KeyBindings::default();
    if let Some(config) = overrides {
        bindings.apply_overrides(config);
        for conflict in bindings.conflicts() {
            log::warn!("keybindings: {conflict}");
        }
    }
    bindings
}

impl KeyBindings {
    pub(crate) fn chord_for_action(&self, action: &Action) -> Option<Chord> {
        COMMAND_BINDINGS
            .iter()
            .find(|entry| entry.command == *action)
            .and_then(|entry| (entry.chord)(self))
    }


    pub(crate) fn conflicts(&self) -> Vec<String> {
        let mut seen = std::collections::HashMap::new();
        let mut conflicts = Vec::new();
        for entry in COMMAND_BINDINGS {
            if let Some((mods, key)) = (entry.chord)(self) {
                if let Some(first) = seen.get(&binding_id(mods, key)) {
                    conflicts.push(format!(
                        "'{}' and '{first}' share the same key combo",
                        entry.id
                    ));
                } else {
                    seen.insert(binding_id(mods, key), entry.id);
                }
            }
        }
        conflicts
    }
}

/// When a binding applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingContext {
    /// Always, even while a dialog or the palette is open.
    Global,
    /// Only while no dialog or palette is open.
    Normal,
}

/// A single entry in the declarative binding table.
#[derive(Clone)]
pub struct BindingEntry {
    pub modifiers: egui::Modifiers,
    pub key: egui::Key,
    /// When `true`, `input.modifiers` must equal `modifiers` exactly (not just be a subset).
    /// Use this when a less-specific binding (e.g. Cmd+D) could be triggered by a
    /// more-specific chord (e.g. Cmd+Shift+D) because egui's `consume_key` uses subset matching.
    pub exact: bool,
    /// When `true`, key-repeat events (key held down) are ignored for this binding.
    /// Use for destructive one-shot actions like ClosePane and CloseContext so that
    /// holding the key doesn't fire the action multiple times per second.
    pub no_repeat: bool,
    pub context: BindingContext,
    pub action: Action,
}

fn modifier_count(m: &egui::Modifiers) -> u32 {
    m.command as u32 + m.shift as u32 + m.ctrl as u32 + m.alt as u32
}

// egui::Modifiers::COMMAND sets mac_cmd=false, but macOS runtime input also
// sets mac_cmd=true when Cmd is held. Treat those two fields as one logical
// modifier when matching exact chords; raw field equality would reject a real
// macOS Cmd key event.
// On non-macOS (Linux/Windows), egui sets both `ctrl` and `command` to true
// when physical Ctrl is held, while `cmd()` patterns set `command=true, ctrl=false`.
pub(crate) fn modifiers_match_exact_for_os(
    actual: &egui::Modifiers,
    pattern: &egui::Modifiers,
    is_macos: bool,
) -> bool {
    if is_macos {
        (actual.command || actual.mac_cmd) == (pattern.command || pattern.mac_cmd)
            && actual.ctrl == pattern.ctrl
            && actual.shift == pattern.shift
            && actual.alt == pattern.alt
    } else {
        (actual.command || actual.ctrl) == (pattern.command || pattern.ctrl)
            && actual.shift == pattern.shift
            && actual.alt == pattern.alt
    }
}

/// Build a sorted binding table from resolved `KeyBindings`.
///
/// Sorting guarantees: exact matches before subset matches; within each group,
/// higher modifier count before lower. This means more-specific bindings always
/// win without requiring careful manual ordering in the if-chain.
pub fn build_binding_table(b: &KeyBindings) -> Vec<BindingEntry> {
    let mut entries: Vec<_> = COMMAND_BINDINGS
        .iter()
        .filter_map(|entry| {
            let (modifiers, key) = (entry.chord)(b)?;
            Some(BindingEntry {
                modifiers,
                key,
                exact: entry.exact,
                no_repeat: entry.no_repeat,
                context: entry.context,
                action: entry.command.clone(),
            })
        })
        .collect();

    // Physical Equals and Plus companion bindings: if a chord is bound to Equals,
    // also accept Plus with the same modifiers (and vice versa) for layout / numpad parity.
    let mut companions = Vec::new();
    for entry in &entries {
        if matches!(
            entry.action,
            Action::IncreasePaneFontSize | Action::UiScaleUp | Action::SplitRight
        ) {
            let alt_key = match entry.key {
                egui::Key::Equals => Some(egui::Key::Plus),
                egui::Key::Plus => Some(egui::Key::Equals),
                _ => None,
            };
            if let Some(key) = alt_key {
                companions.push(BindingEntry {
                    modifiers: entry.modifiers,
                    key,
                    exact: entry.exact,
                    no_repeat: entry.no_repeat,
                    context: entry.context,
                    action: entry.action.clone(),
                });
            }
        }
    }
    entries.extend(companions);

    // Sort: exact before non-exact; within each group, higher modifier count first.
    // This eliminates ordering bugs — the table author never needs to worry about
    // more-specific vs. less-specific placement.
    entries.sort_by(|a, b| {
        // exact=true sorts before exact=false
        b.exact
            .cmp(&a.exact)
            .then_with(|| modifier_count(&b.modifiers).cmp(&modifier_count(&a.modifiers)))
    });

    entries
}

/// Take every bound chord out of `input` and return its action with the
/// event's position, so the caller can run actions in typing order. Runs
/// before the focused terminal reads the input, so a bound chord never
/// reaches a shell.
pub fn poll_actions(
    input: &mut crate::app::input_router::PlexiInput,
    table: &[BindingEntry],
    claimed_key_releases: &mut std::collections::HashSet<egui::Key>,
    overlay_open: bool,
) -> Vec<(usize, Action)> {
    let mut actions = Vec::new();

    // Resolve the most specific binding for each press in delivery order.
    // The table's order breaks ties for a single event.
    input.retain_positioned_events(|position, event| {
        let egui::Event::Key {
            key,
            pressed,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return true;
        };
        if !pressed {
            // A key-up can arrive with no modifiers after Command goes up.
            return !claimed_key_releases.remove(key);
        }

        let entry = table.iter().find(|entry| {
            entry.key == *key
                && !(entry.no_repeat && *repeat)
                && (entry.context == BindingContext::Global || !overlay_open)
                && if entry.exact {
                    modifiers_match_exact_for_os(
                        modifiers,
                        &entry.modifiers,
                        cfg!(target_os = "macos"),
                    )
                } else {
                    modifiers.matches_logically(entry.modifiers)
                }
        });
        let Some(entry) = entry else {
            return true;
        };
        claimed_key_releases.insert(*key);
        match key {
            egui::Key::Equals => {
                claimed_key_releases.insert(egui::Key::Plus);
            }
            egui::Key::Plus => {
                claimed_key_releases.insert(egui::Key::Equals);
            }
            _ => {}
        }
        if !matches!(
            entry.action,
            Action::IncreasePaneFontSize
                | Action::DecreasePaneFontSize
                | Action::ResetPaneFontSize
                | Action::UiScaleUp
                | Action::UiScaleDown
                | Action::UiScaleReset
        ) || !actions.iter().any(|(_, action)| action == &entry.action)
        {
            actions.push((position, entry.action.clone()));
        }
        false
    });

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_palette_command_is_bindable() {
        for binding in COMMAND_BINDINGS {
            let CommandVisibility::Show(descriptor) = &binding.visibility else {
                continue;
            };
            let config: crate::config::PlexiConfig =
                toml::from_str(&format!("[keybindings]\n{} = 'cmd+alt+c'", binding.id)).unwrap();
            let bindings = build_key_bindings(config.keybindings.as_ref());
            let chord = (cmd_alt(), egui::Key::C);
            assert_eq!(bindings.chord_for_action(&descriptor.command), Some(chord));
            assert!(
                build_binding_table(&bindings).iter().any(|entry| {
                    entry.action == descriptor.command && (entry.modifiers, entry.key) == chord
                }),
                "{} must resolve into keyboard dispatch",
                binding.id
            );
        }
    }

    fn uncovered_action_variants(source: &str) -> Vec<String> {
        let actions = syn::parse_file(source)
            .unwrap()
            .items
            .into_iter()
            .find_map(|item| match item {
                syn::Item::Enum(item) if item.ident == "Action" => Some(item.variants),
                _ => None,
            })
            .unwrap();
        let covered: std::collections::HashSet<String> = COMMAND_BINDINGS
            .iter()
            .map(|entry| {
                let debug = format!("{:?}", entry.command);
                debug.split('(').next().unwrap().to_owned()
            })
            .collect();
        actions
            .into_iter()
            .map(|variant| variant.ident.to_string())
            .filter(|variant| !covered.contains(variant))
            .collect()
    }

    #[test]
    fn every_host_user_action_is_covered() {
        assert!(uncovered_action_variants(include_str!("keys.rs")).is_empty());
    }

    #[test]
    fn coverage_rejects_an_unregistered_host_action() {
        let source = include_str!("keys.rs").replacen(
            "pub enum Action {",
            "pub enum Action { DummyUnregisteredAction,",
            1,
        );
        assert_eq!(
            uncovered_action_variants(&source),
            ["DummyUnregisteredAction"]
        );
    }

    #[test]
    fn registry_reports_a_conflict_with_a_previously_unbound_command() {
        let config: KeybindingsConfig = toml::from_str("nav_back = 'cmd+p'").unwrap();
        let bindings = build_key_bindings(Some(&config));
        assert_eq!(
            bindings.conflicts(),
            ["'nav_back' and 'toggle_command_palette' share the same key combo"]
        );
    }

    /// Off the Mac a default must leave the shell its own keys: Ctrl+letter,
    /// Alt+letter, and Ctrl+Shift+C and V, which copy and paste.
    #[test]
    fn defaults_off_the_mac_leave_the_shell_its_keys() {
        let bindings = KeyBindings::defaults(false);
        assert!(bindings.conflicts().is_empty(), "{:?}", bindings.conflicts());
        for entry in build_binding_table(&bindings) {
            let letter = entry.key.name().len() == 1
                && entry.key.name().chars().all(|c| c.is_ascii_alphabetic());
            assert!(
                !letter || entry.modifiers.shift,
                "{:?} takes a shell key",
                entry.action
            );
            // Ctrl+Alt is AltGr, which types characters on many layouts.
            assert!(
                !(letter && entry.modifiers.command && entry.modifiers.alt),
                "{:?} takes an AltGr key",
                entry.action
            );
            assert!(
                !(entry.modifiers == cmd_shift()
                    && matches!(entry.key, egui::Key::C | egui::Key::V)),
                "{:?} takes copy or paste",
                entry.action
            );
        }
    }

    #[test]
    fn ui_scale_defaults_are_unique() {
        let b = KeyBindings::defaults(true);
        assert_eq!(b.increase_font_size, (cmd(), egui::Key::Equals));
        assert_eq!(b.decrease_font_size, (cmd(), egui::Key::Minus));
        assert_eq!(b.reset_font_size, (cmd_alt(), egui::Key::Num0));
        assert_eq!(b.ui_scale_up, (cmd_shift(), egui::Key::Equals));
        assert_eq!(b.ui_scale_down, (cmd_shift(), egui::Key::Minus));
        assert_eq!(b.ui_scale_reset, (cmd_shift(), egui::Key::Num0));
        let table = build_binding_table(&b);
        for (chord, action) in [
            (b.increase_font_size, Action::IncreasePaneFontSize),
            (b.decrease_font_size, Action::DecreasePaneFontSize),
            (b.reset_font_size, Action::ResetPaneFontSize),
            (b.ui_scale_up, Action::UiScaleUp),
            (b.ui_scale_down, Action::UiScaleDown),
            (b.ui_scale_reset, Action::UiScaleReset),
        ] {
            let same: Vec<_> = table
                .iter()
                .filter(|e| e.modifiers == chord.0 && e.key == chord.1)
                .collect();
            assert_eq!(same.len(), 1, "{action:?} chord collides: {}", same.len());
            assert_eq!(same[0].action, action);
        }
        let mut seen = std::collections::HashSet::new();
        for (name, (m, k)) in [
            ("increase_font_size", b.increase_font_size),
            ("decrease_font_size", b.decrease_font_size),
            ("reset_font_size", b.reset_font_size),
            ("ui_scale_up", b.ui_scale_up),
            ("ui_scale_down", b.ui_scale_down),
            ("ui_scale_reset", b.ui_scale_reset),
        ] {
            assert!(seen.insert(binding_id(m, k)), "{name} shares a chord");
        }
    }


    #[test]
    fn modifiers_match_exact_treats_command_and_ctrl_as_one_on_non_mac_and_distinct_on_mac() {
        // Linux/Windows runtime modifiers when physical Ctrl is pressed:
        // egui sets both `ctrl: true` and `command: true`.
        let linux_ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..egui::Modifiers::NONE
        };
        let linux_ctrl_alt = egui::Modifiers {
            ctrl: true,
            command: true,
            alt: true,
            ..egui::Modifiers::NONE
        };
        // Non-macOS: `cmd()` (`command=true, ctrl=false`) and `cmd_alt()` match Linux Ctrl chords.
        assert!(modifiers_match_exact_for_os(&linux_ctrl, &cmd(), false));
        assert!(modifiers_match_exact_for_os(
            &linux_ctrl_alt,
            &cmd_alt(),
            false
        ));
        assert!(!modifiers_match_exact_for_os(
            &linux_ctrl,
            &cmd_alt(),
            false
        ));
        assert!(!modifiers_match_exact_for_os(
            &linux_ctrl_alt,
            &cmd(),
            false
        ));

        // macOS: `cmd` and `ctrl` are distinct physical modifiers. winit's
        // runtime snapshot carries both command and mac_cmd for Cmd, while a
        // synthetic input may carry only mac_cmd.
        let mac_cmd_only = egui::Modifiers {
            mac_cmd: true,
            ctrl: false,
            ..egui::Modifiers::NONE
        };
        let mac_cmd_ctrl = egui::Modifiers {
            mac_cmd: true,
            ctrl: true,
            ..egui::Modifiers::NONE
        };
        assert!(modifiers_match_exact_for_os(&mac_cmd_only, &cmd(), true));
        assert!(!modifiers_match_exact_for_os(&mac_cmd_ctrl, &cmd(), true));
        assert!(modifiers_match_exact_for_os(
            &mac_cmd_ctrl,
            &cmd_ctrl(),
            true
        ));
        assert!(!modifiers_match_exact_for_os(
            &mac_cmd_only,
            &cmd_ctrl(),
            true
        ));

        let mac_cmd_with_command = egui::Modifiers {
            command: true,
            mac_cmd: true,
            ..egui::Modifiers::NONE
        };
        assert!(modifiers_match_exact_for_os(
            &mac_cmd_with_command,
            &cmd(),
            true
        ));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_ctrl_chord_fires_command_palette_without_leaking() {
        let table = build_binding_table(&KeyBindings::defaults(false));
        let ctx = egui::Context::default();

        for (mods, key, expected) in [(
            egui::Modifiers {
                ctrl: true,
                command: true,
                shift: true,
                ..egui::Modifiers::NONE
            },
            egui::Key::P,
            Action::ToggleCommandPalette,
        )] {
            let mut raw = egui::RawInput {
                modifiers: mods,
                ..Default::default()
            };
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods,
            });
            let mut actions = Vec::new();
            let mut remaining_events = 0;
            let mut claimed_key_releases = std::collections::HashSet::new();
            let _ = ctx.run_ui(raw, |ui| {
                let ctx = ui.ctx();
                let mut input = crate::app::input_router::PlexiInput::take_from(ctx);
                actions = poll_actions(
                    &mut input,
                    &table,
                    &mut claimed_key_releases,
                    /* overlay_open */ false,
                )
                .into_iter()
                .map(|(_, action)| action)
                .collect();
                remaining_events = input.events().len();
            });
            assert_eq!(actions, vec![expected]);
            assert_eq!(
                remaining_events, 0,
                "chord must be consumed from PlexiInput so it does not leak to the terminal"
            );
        }
    }

    #[test]
    fn font_and_ui_scale_chords_claim_press_repeat_release_and_modal_edges() {
        let table = build_binding_table(&KeyBindings::defaults(true));
        let ctx = egui::Context::default();
        let mut claimed_key_releases = std::collections::HashSet::new();
        let poll =
            |events: Vec<egui::Event>,
             overlay_open: bool,
             claimed_key_releases: &mut std::collections::HashSet<egui::Key>| {
                let mut raw = egui::RawInput::default();
                raw.events = events;
                let mut actions = Vec::new();
                let mut remaining_events = 0;
                let _ = ctx.run_ui(raw, |ui| {
                    let mut input = crate::app::input_router::PlexiInput::take_from(ui.ctx());
                    actions = poll_actions(
                        &mut input,
                        &table,
                        claimed_key_releases,
                        overlay_open,
                    )
                    .into_iter()
                    .map(|(_, action)| action)
                    .collect::<Vec<_>>();
                    remaining_events = input.events().len();
                });
                (actions, remaining_events)
            };
        let key_event = |key, pressed, repeat, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat,
            modifiers,
        };

        let (actions, remaining) = poll(
            vec![key_event(egui::Key::Equals, true, false, cmd())],
            false,
            &mut claimed_key_releases,
        );
        assert_eq!(actions, vec![Action::IncreasePaneFontSize]);
        assert_eq!(
            remaining, 0,
            "font-size press must not reach the focused pane"
        );

        let (actions, remaining) = poll(
            vec![key_event(
                egui::Key::Equals,
                false,
                false,
                egui::Modifiers::NONE,
            )],
            false,
            &mut claimed_key_releases,
        );
        assert!(
            actions.is_empty(),
            "key release must not trigger a second action"
        );
        assert_eq!(
            remaining, 0,
            "font-size release must not leak to the focused pane"
        );

        let (actions, remaining) = poll(
            vec![key_event(egui::Key::Equals, true, true, cmd())],
            false,
            &mut claimed_key_releases,
        );
        assert_eq!(actions, vec![Action::IncreasePaneFontSize]);
        assert_eq!(
            remaining, 0,
            "font-size repeat must be claimed exactly once"
        );

        let (actions, remaining) = poll(
            vec![key_event(egui::Key::Plus, true, false, cmd_shift())],
            true,
            &mut claimed_key_releases,
        );
        assert_eq!(actions, vec![Action::UiScaleUp]);
        assert_eq!(
            remaining, 0,
            "modal ui-scale chord must not leak to the focused pane"
        );

        let (actions, remaining) = poll(
            vec![key_event(
                egui::Key::Plus,
                false,
                false,
                egui::Modifiers::NONE,
            )],
            true,
            &mut claimed_key_releases,
        );
        assert!(
            actions.is_empty(),
            "modal key release must not trigger a second action"
        );
        assert_eq!(
            remaining, 0,
            "modal ui-scale release must not leak to the focused pane"
        );
    }
}

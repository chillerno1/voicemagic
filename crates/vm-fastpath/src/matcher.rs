use crate::pointing::{normalize_polite_phrase, strip_leading_polite_raw};
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use vm_protocol::{
    ALLOWLISTED_APPS, ALLOWLISTED_FOLDERS, ActionStep, Config, MAX_LABEL_CHARS, MAX_PRESS_CHARS,
    MAX_SCROLL_DELTA, MAX_TYPE_CHARS, REPEAT_WINDOW_MS, WindowOperation,
};

const DEFAULT_SCROLL_DELTA: i32 = 360;
const SMALL_SCROLL_DELTA: i32 = 120;
const MORE_SCROLL_DELTA: i32 = 600;
const LARGE_SCROLL_DELTA: i32 = 960;

/// Successful zero-screenshot exact-phrase match produced by [`FastPathMatcher`].
#[derive(Debug, Clone, PartialEq)]
pub struct FastPathMatch {
    pub steps: Vec<ActionStep>,
    pub rule: String,
}

#[derive(Debug, Clone)]
struct LastFastPath {
    at: Instant,
    steps: Vec<ActionStep>,
    rule: String,
}

/// Zero-screenshot exact-phrase command matcher with stateful `15 s` repeat memory.
///
/// Matches ONLY exact whole phrases — multi-clause prompts (e.g.
/// `"open browser and search cats"`) always return `None` so they fall through
/// to the multimodal vision planner.
#[derive(Debug, Clone, Default)]
pub struct FastPathMatcher {
    custom_shortcuts: BTreeMap<String, Vec<ActionStep>>,
    extra_apps: BTreeMap<String, String>,
    last: Option<LastFastPath>,
}

impl FastPathMatcher {
    /// Builds a matcher with user-configured `[shortcuts]` and `[apps]` targets.
    pub fn new(
        custom_shortcuts: BTreeMap<String, Vec<ActionStep>>,
        extra_apps: BTreeMap<String, Vec<String>>,
    ) -> Self {
        let mut normalized_shortcuts = BTreeMap::new();
        for (phrase, steps) in custom_shortcuts {
            if steps.is_empty() {
                continue;
            }
            let key = normalize_polite_phrase(&phrase);
            if !key.is_empty() {
                normalized_shortcuts.insert(key, steps);
            }
        }

        let mut normalized_apps = BTreeMap::new();
        for key in extra_apps.keys() {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                normalized_apps.insert(trimmed.to_ascii_lowercase(), trimmed.to_string());
            }
        }

        Self {
            custom_shortcuts: normalized_shortcuts,
            extra_apps: normalized_apps,
            last: None,
        }
    }

    /// Convenience constructor directly from `vm_protocol::Config`.
    pub fn from_config(cfg: &Config) -> Self {
        Self::new(cfg.shortcuts.clone(), cfg.apps.clone())
    }

    /// Clears the `15 s` repeat memory.
    pub fn clear_repeat(&mut self) {
        self.last = None;
    }

    /// Attempts an exact-phrase match at `Instant::now()`.
    pub fn match_command(&mut self, input: &str) -> Option<FastPathMatch> {
        self.match_command_at(input, Instant::now())
    }

    /// Deterministic-clock variant of [`FastPathMatcher::match_command`].
    pub fn match_command_at(&mut self, input: &str, now: Instant) -> Option<FastPathMatch> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }

        let norm = normalize_polite_phrase(trimmed);
        if norm.is_empty() {
            return None;
        }

        // 1. User-configured custom shortcuts FIRST (after polite normalization).
        if let Some(steps) = self.custom_shortcuts.get(&norm) {
            let matched = FastPathMatch {
                steps: steps.clone(),
                rule: format!("custom_shortcut:{norm}"),
            };
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 2. Literal prefixes (`type <text>`, `label <text>`), preserving original casing.
        if let Some(matched) = match_literal_prefix(trimmed) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 3. 15 s repeat memory ("a little more", "a bit more", "again", etc.).
        if is_repeat_phrase(&norm) {
            return self.resolve_repeat(now);
        }

        // 4. Built-in Hyprland workspaces.
        if let Some(matched) = match_workspace(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 5. Window operations.
        if let Some(matched) = match_window_op(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 6. Allowlisted apps & folders + user extra_apps.
        if let Some(matched) = self.match_open(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 7. Scroll grammar.
        if let Some(matched) = match_scroll(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 8. Pointer actions at current cursor.
        if let Some(matched) = match_pointer(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        // 9. Standard desktop shortcuts & `press <chord>`.
        if let Some(matched) = match_shortcut(&norm) {
            self.record_last(now, &matched);
            return Some(matched);
        }

        None
    }

    fn record_last(&mut self, now: Instant, matched: &FastPathMatch) {
        if !matched.steps.is_empty() {
            self.last = Some(LastFastPath {
                at: now,
                steps: matched.steps.clone(),
                rule: matched.rule.clone(),
            });
        }
    }

    fn resolve_repeat(&mut self, now: Instant) -> Option<FastPathMatch> {
        let window = Duration::from_millis(REPEAT_WINDOW_MS);
        let is_fresh = self.last.as_ref().is_some_and(|prev| {
            now.checked_duration_since(prev.at)
                .is_some_and(|elapsed| elapsed <= window)
        });
        if !is_fresh {
            self.last = None;
            return None;
        }
        let prev = self.last.as_mut()?;
        prev.at = now;
        Some(FastPathMatch {
            steps: prev.steps.clone(),
            rule: format!("repeat:{}", prev.rule),
        })
    }

    fn match_open(&self, norm: &str) -> Option<FastPathMatch> {
        let rest = norm
            .strip_prefix("open ")
            .or_else(|| norm.strip_prefix("launch "))
            .or_else(|| norm.strip_prefix("start "))?;

        let target_raw = rest
            .strip_prefix("the ")
            .or_else(|| rest.strip_prefix("my "))
            .unwrap_or(rest)
            .trim();

        if target_raw.is_empty() {
            return None;
        }

        // Check user-defined extra_apps first.
        if let Some(canonical_app) = self.extra_apps.get(target_raw) {
            return Some(FastPathMatch {
                steps: vec![ActionStep::Open {
                    target: canonical_app.clone(),
                }],
                rule: format!("open_extra:{canonical_app}"),
            });
        }

        // Check built-in allowlisted apps and folders (plus simple singular aliases).
        let canonical = match target_raw {
            "file manager" | "file explorer" => Some("files"),
            "email" => Some("mail"),
            "calc" => Some("calculator"),
            "home folder" | "home directory" => Some("home"),
            "desktop folder" => Some("desktop"),
            "downloads folder" => Some("downloads"),
            "documents folder" => Some("documents"),
            "pictures folder" => Some("pictures"),
            "videos folder" => Some("videos"),
            "projects folder" => Some("projects"),
            other => ALLOWLISTED_APPS
                .iter()
                .chain(ALLOWLISTED_FOLDERS.iter())
                .copied()
                .find(|&allowed| allowed == other),
        }?;

        Some(FastPathMatch {
            steps: vec![ActionStep::Open {
                target: canonical.to_string(),
            }],
            rule: format!("open:{canonical}"),
        })
    }
}

fn match_literal_prefix(raw: &str) -> Option<FastPathMatch> {
    let stripped = strip_leading_polite_raw(raw);
    let lower = stripped.to_ascii_lowercase();

    for prefix in ["type: ", "type "] {
        if lower.starts_with(prefix) {
            let text = stripped[prefix.len()..].trim();
            if !text.is_empty() && text.chars().count() <= MAX_TYPE_CHARS {
                return Some(FastPathMatch {
                    steps: vec![ActionStep::Type {
                        text: text.to_string(),
                    }],
                    rule: "literal:type".to_string(),
                });
            }
            return None;
        }
    }

    for prefix in ["label: ", "label "] {
        if lower.starts_with(prefix) {
            let text = stripped[prefix.len()..].trim();
            if !text.is_empty() && text.chars().count() <= MAX_LABEL_CHARS {
                return Some(FastPathMatch {
                    steps: vec![ActionStep::Label {
                        text: text.to_string(),
                        x: 500.0,
                        y: 500.0,
                    }],
                    rule: "literal:label".to_string(),
                });
            }
            return None;
        }
    }

    None
}

fn is_repeat_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "a little more"
            | "a bit more"
            | "more"
            | "again"
            | "repeat"
            | "repeat that"
            | "do that again"
            | "one more time"
    )
}

fn match_workspace(norm: &str) -> Option<FastPathMatch> {
    if matches!(
        norm,
        "next workspace"
            | "workspace next"
            | "right workspace"
            | "next desktop"
            | "desktop next"
            | "next pane"
            | "pane next"
            | "next space"
            | "space next"
            | "next virtual desktop"
    ) {
        return Some(FastPathMatch {
            steps: vec![ActionStep::Workspace {
                target: "next".to_string(),
            }],
            rule: "workspace:next".to_string(),
        });
    }

    if matches!(
        norm,
        "prev workspace"
            | "previous workspace"
            | "workspace prev"
            | "workspace previous"
            | "last workspace"
            | "left workspace"
            | "prev desktop"
            | "previous desktop"
            | "desktop prev"
            | "desktop previous"
            | "last desktop"
            | "prev pane"
            | "previous pane"
            | "pane prev"
            | "pane previous"
            | "last pane"
            | "prev space"
            | "previous space"
            | "space prev"
            | "space previous"
            | "last space"
            | "previous virtual desktop"
            | "prev virtual desktop"
    ) {
        return Some(FastPathMatch {
            steps: vec![ActionStep::Workspace {
                target: "prev".to_string(),
            }],
            rule: "workspace:prev".to_string(),
        });
    }

    static WS_RE: OnceLock<Regex> = OnceLock::new();
    let re = WS_RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:go to |switch to |move to |jump to |open )?(?:workspace|virtual desktop|desktop|pane|space))\s+(10|[1-9]|one|two|three|four|five|six|seven|eight|nine|ten)$",
        )
        .unwrap()
    });

    let caps = re.captures(norm)?;
    let num_token = caps.get(1)?.as_str();
    let num = match num_token {
        "1" | "one" => "1",
        "2" | "two" => "2",
        "3" | "three" => "3",
        "4" | "four" => "4",
        "5" | "five" => "5",
        "6" | "six" => "6",
        "7" | "seven" => "7",
        "8" | "eight" => "8",
        "9" | "nine" => "9",
        "10" | "ten" => "10",
        _ => return None,
    };

    Some(FastPathMatch {
        steps: vec![ActionStep::Workspace {
            target: num.to_string(),
        }],
        rule: format!("workspace:{num}"),
    })
}

fn match_window_op(norm: &str) -> Option<FastPathMatch> {
    let (op, rule) = match norm {
        "fullscreen"
        | "full screen"
        | "toggle fullscreen"
        | "toggle full screen"
        | "maximize"
        | "maximize window" => (WindowOperation::Fullscreen, "window:fullscreen"),
        "toggle float"
        | "toggle floating"
        | "float"
        | "float window"
        | "floating"
        | "unfloat" => (WindowOperation::ToggleFloat, "window:toggle_float"),
        "close window" | "close this window" | "close active window" => {
            (WindowOperation::Close, "window:close")
        }
        "last window" | "previous window" | "prev window" | "focus last window" => {
            (WindowOperation::FocusLast, "window:focus_last")
        }
        _ => return None,
    };

    Some(FastPathMatch {
        steps: vec![ActionStep::WindowOp { op }],
        rule: rule.to_string(),
    })
}

fn match_scroll(norm: &str) -> Option<FastPathMatch> {
    static SCROLL_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCROLL_RE.get_or_init(|| {
        Regex::new(r"^scroll\s+(up|down|left|right)(?:\s+(a little|a bit|slightly|more|a lot|far|\d+))?$")
            .unwrap()
    });

    let caps = re.captures(norm)?;
    let dir = caps.get(1)?.as_str();
    let amount: i32 = match caps.get(2).map(|m| m.as_str()) {
        None => DEFAULT_SCROLL_DELTA,
        Some("a little" | "a bit" | "slightly") => SMALL_SCROLL_DELTA,
        Some("more") => MORE_SCROLL_DELTA,
        Some("a lot" | "far") => LARGE_SCROLL_DELTA,
        Some(digits) => {
            let val = digits.parse::<i32>().ok()?;
            if val <= 0 || val > MAX_SCROLL_DELTA {
                return None;
            }
            val
        }
    };

    let (dx, dy) = match dir {
        "up" => (0, amount),
        "down" => (0, -amount),
        "right" => (amount, 0),
        "left" => (-amount, 0),
        _ => return None,
    };

    Some(FastPathMatch {
        steps: vec![ActionStep::Scroll { dy, dx }],
        rule: format!("scroll:{dir}:{amount}"),
    })
}

fn match_pointer(norm: &str) -> Option<FastPathMatch> {
    match norm {
        "click" | "left click" => Some(FastPathMatch {
            steps: vec![ActionStep::Click { x: None, y: None }],
            rule: "pointer:click".to_string(),
        }),
        "double click" | "double-click" => Some(FastPathMatch {
            steps: vec![ActionStep::DoubleClick { x: None, y: None }],
            rule: "pointer:double_click".to_string(),
        }),
        "right click" | "right-click" => Some(FastPathMatch {
            steps: vec![ActionStep::RightClick { x: None, y: None }],
            rule: "pointer:right_click".to_string(),
        }),
        _ => None,
    }
}

fn match_shortcut(norm: &str) -> Option<FastPathMatch> {
    if let Some(raw_chord) = norm
        .strip_prefix("press ")
        .or_else(|| norm.strip_prefix("hit "))
    {
        let keys = parse_spoken_chord(raw_chord)?;
        return Some(FastPathMatch {
            steps: vec![ActionStep::Press { keys: keys.clone() }],
            rule: format!("press:{keys}"),
        });
    }

    let (keys, rule) = match norm {
        "copy" | "copy that" => ("ctrl+c", "shortcut:copy"),
        "paste" | "paste that" => ("ctrl+v", "shortcut:paste"),
        "cut" => ("ctrl+x", "shortcut:cut"),
        "select all" => ("ctrl+a", "shortcut:select_all"),
        "undo" => ("ctrl+z", "shortcut:undo"),
        "redo" => ("ctrl+shift+z", "shortcut:redo"),
        "save" | "save file" => ("ctrl+s", "shortcut:save"),
        "find" | "find on page" => ("ctrl+f", "shortcut:find"),
        "new tab" | "open new tab" => ("ctrl+t", "shortcut:new_tab"),
        "close tab" | "close this tab" => ("ctrl+w", "shortcut:close_tab"),
        "reopen tab" | "reopen closed tab" => ("ctrl+shift+t", "shortcut:reopen_tab"),
        "next tab" => ("ctrl+tab", "shortcut:next_tab"),
        "prev tab" | "previous tab" => ("ctrl+shift+tab", "shortcut:prev_tab"),
        "reload" | "refresh" | "reload page" | "refresh page" => ("ctrl+r", "shortcut:reload"),
        "zoom in" => ("ctrl+plus", "shortcut:zoom_in"),
        "zoom out" => ("ctrl+minus", "shortcut:zoom_out"),
        "zoom reset" | "reset zoom" => ("ctrl+0", "shortcut:zoom_reset"),
        "go back" | "back" => ("alt+left", "shortcut:go_back"),
        "go forward" | "forward" => ("alt+right", "shortcut:go_forward"),
        "screenshot" | "take screenshot" | "take a screenshot" => ("Print", "shortcut:screenshot"),
        "enter" | "return" => ("Return", "key:enter"),
        "escape" | "esc" => ("Escape", "key:escape"),
        "tab" => ("Tab", "key:tab"),
        "backspace" => ("BackSpace", "key:backspace"),
        "space" | "spacebar" => ("space", "key:space"),
        "page up" | "pageup" => ("Prior", "key:page_up"),
        "page down" | "pagedown" => ("Next", "key:page_down"),
        "home" => ("Home", "key:home"),
        "end" => ("End", "key:end"),
        "up" | "up arrow" | "arrow up" => ("Up", "key:up"),
        "down" | "down arrow" | "arrow down" => ("Down", "key:down"),
        "left" | "left arrow" | "arrow left" => ("Left", "key:left"),
        "right" | "right arrow" | "arrow right" => ("Right", "key:right"),
        _ => return None,
    };

    Some(FastPathMatch {
        steps: vec![ActionStep::Press {
            keys: keys.to_string(),
        }],
        rule: rule.to_string(),
    })
}

fn parse_spoken_chord(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_PRESS_CHARS {
        return None;
    }

    // Split on `+` and/or whitespace into clean tokens.
    let mut tokens: Vec<&str> = raw
        .split(|c: char| c == '+' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }

    // Combine common 2-word key endings ("page up", "page down", "up arrow", etc.).
    let key: &'static str = if tokens.len() >= 2 {
        let last_two = (tokens[tokens.len() - 2], tokens[tokens.len() - 1]);
        match last_two {
            ("page", "up") => {
                tokens.truncate(tokens.len() - 2);
                "Prior"
            }
            ("page", "down") => {
                tokens.truncate(tokens.len() - 2);
                "Next"
            }
            ("up", "arrow") | ("arrow", "up") => {
                tokens.truncate(tokens.len() - 2);
                "Up"
            }
            ("down", "arrow") | ("arrow", "down") => {
                tokens.truncate(tokens.len() - 2);
                "Down"
            }
            ("left", "arrow") | ("arrow", "left") => {
                tokens.truncate(tokens.len() - 2);
                "Left"
            }
            ("right", "arrow") | ("arrow", "right") => {
                tokens.truncate(tokens.len() - 2);
                "Right"
            }
            _ => {
                let last = tokens.pop()?;
                parse_allowed_key(last)?
            }
        }
    } else {
        let last = tokens.pop()?;
        parse_allowed_key(last)?
    };

    if tokens.len() > 4 {
        return None;
    }

    let mut mods: Vec<&'static str> = Vec::with_capacity(tokens.len());
    for m in tokens {
        let canon = match m {
            "ctrl" | "control" | "primary" => "ctrl",
            "shift" => "shift",
            "alt" => "alt",
            "super" | "meta" | "logo" => "super",
            _ => return None,
        };
        if mods.contains(&canon) {
            return None;
        }
        mods.push(canon);
    }

    let out = if mods.is_empty() {
        key.to_string()
    } else {
        format!("{}+{key}", mods.join("+"))
    };

    if out.len() <= MAX_PRESS_CHARS {
        Some(out)
    } else {
        None
    }
}

fn parse_allowed_key(token: &str) -> Option<&'static str> {
    match token {
        "return" | "enter" => Some("Return"),
        "escape" | "esc" => Some("Escape"),
        "backspace" | "bs" => Some("BackSpace"),
        "tab" => Some("Tab"),
        "space" | "spacebar" => Some("space"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "prior" | "pageup" | "page_up" | "pgup" => Some("Prior"),
        "next" | "pagedown" | "page_down" | "pgdn" => Some("Next"),
        "delete" | "del" => Some("Delete"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "insert" | "ins" => Some("Insert"),
        "print" => Some("Print"),
        "minus" => Some("minus"),
        "equal" | "equals" => Some("equal"),
        "plus" => Some("plus"),
        "bracketleft" => Some("bracketleft"),
        "bracketright" => Some("bracketright"),
        "slash" => Some("slash"),
        "backslash" => Some("backslash"),
        "period" => Some("period"),
        "comma" => Some("comma"),
        "semicolon" => Some("semicolon"),
        "apostrophe" => Some("apostrophe"),
        "grave" => Some("grave"),
        "f1" => Some("F1"),
        "f2" => Some("F2"),
        "f3" => Some("F3"),
        "f4" => Some("F4"),
        "f5" => Some("F5"),
        "f6" => Some("F6"),
        "f7" => Some("F7"),
        "f8" => Some("F8"),
        "f9" => Some("F9"),
        "f10" => Some("F10"),
        "f11" => Some("F11"),
        "f12" => Some("F12"),
        "a" => Some("a"),
        "b" => Some("b"),
        "c" => Some("c"),
        "d" => Some("d"),
        "e" => Some("e"),
        "f" => Some("f"),
        "g" => Some("g"),
        "h" => Some("h"),
        "i" => Some("i"),
        "j" => Some("j"),
        "k" => Some("k"),
        "l" => Some("l"),
        "m" => Some("m"),
        "n" => Some("n"),
        "o" => Some("o"),
        "p" => Some("p"),
        "q" => Some("q"),
        "r" => Some("r"),
        "s" => Some("s"),
        "t" => Some("t"),
        "u" => Some("u"),
        "v" => Some("v"),
        "w" => Some("w"),
        "x" => Some("x"),
        "y" => Some("y"),
        "z" => Some("z"),
        "0" => Some("0"),
        "1" => Some("1"),
        "2" => Some("2"),
        "3" => Some("3"),
        "4" => Some("4"),
        "5" => Some("5"),
        "6" => Some("6"),
        "7" => Some("7"),
        "8" => Some("8"),
        "9" => Some("9"),
        _ => None,
    }
}

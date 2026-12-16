use regex::Regex;
use std::sync::OnceLock;

/// Normalizes typed text before Stage-1 hard-deny matching:
/// 1. Expands `$IFS` and `${IFS}` (including parameter forms like `${IFS:- }`) to spaces.
/// 2. Strips shell backslash escapes before ASCII alphanumerics (`s\udo` -> `sudo`).
/// 3. Collapses whitespace runs to a single space and trims.
/// 4. Lowercases ASCII characters.
pub fn normalize_for_deny(text: &str) -> String {
    static BRACED_IFS_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_IFS_RE: OnceLock<Regex> = OnceLock::new();

    let braced_re = BRACED_IFS_RE.get_or_init(|| Regex::new(r"\$\{IFS[^}]*\}").unwrap());
    let bare_re = BARE_IFS_RE.get_or_init(|| Regex::new(r"\$IFS\b").unwrap());

    let step1 = braced_re.replace_all(text, " ");
    let step2 = bare_re.replace_all(&step1, " ");

    // Strip shell backslash escapes before alphanumerics (`s\udo` -> `sudo`).
    let mut unescaped = String::with_capacity(step2.len());
    let mut chars = step2.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next) = chars.peek()
            && next.is_alphanumeric()
        {
            unescaped.push(next);
            chars.next();
            continue;
        }
        unescaped.push(c);
    }

    unescaped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Canonicalizes a key chord string so modifier order and aliases match uniformly
/// (e.g. `"Alt+Control+Del"` -> `"alt+ctrl+delete"`).
pub(crate) fn canonicalize_chord(keys: &str) -> String {
    let parts: Vec<String> = keys
        .split('+')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();

    if parts.is_empty() {
        return String::new();
    }

    let (mod_slice, key_part) = parts.split_at(parts.len() - 1);
    let mut mods: Vec<&'static str> = Vec::with_capacity(mod_slice.len());
    for raw_mod in mod_slice {
        let canon = match raw_mod.as_str() {
            "ctrl" | "control" | "primary" => "ctrl",
            "alt" => "alt",
            "shift" => "shift",
            "super" | "meta" | "logo" | "win" => "super",
            _ => {
                // Unknown modifier — fall back to simple lowercased join.
                return parts.join("+");
            }
        };
        if !mods.contains(&canon) {
            mods.push(canon);
        }
    }
    mods.sort_unstable();

    let key = match key_part[0].as_str() {
        "del" => "delete",
        "esc" => "escape",
        "enter" => "return",
        "bs" => "backspace",
        "pgup" | "pageup" | "page_up" => "prior",
        "pgdn" | "pagedown" | "page_down" => "next",
        "equals" => "equal",
        "spacebar" => "space",
        other => other,
    };

    if mods.is_empty() {
        key.to_string()
    } else {
        let mut out = mods.join("+");
        out.push('+');
        out.push_str(key);
        out
    }
}

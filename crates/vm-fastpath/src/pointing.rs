/// Strips optional leading polite/wake filler phrases (case-insensitive) and
/// returns the remaining slice, preserving original casing in the remainder.
pub(crate) fn strip_leading_polite_raw(input: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "could you please",
        "would you please",
        "can you please",
        "will you please",
        "could you",
        "would you",
        "can you",
        "will you",
        "please",
        "hey",
        "okay",
        "ok",
    ];

    let mut s = input.trim();
    for _ in 0..3 {
        let lower = s.to_ascii_lowercase();
        let mut matched = false;
        for prefix in PREFIXES {
            if let Some(after) = lower.strip_prefix(prefix) {
                let next_char = after.chars().next();
                if matches!(next_char, Some(c) if c.is_whitespace() || c == ',') {
                    let byte_idx = prefix.len();
                    s = s[byte_idx..].trim_start_matches([',', ' ', '\t', '\n', '\r']);
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }
    s
}

/// Normalizes a phrase for exact whole-phrase matching:
/// lowercases, collapses whitespace, strips surrounding sentence punctuation,
/// and removes leading/trailing polite fillers without altering multi-clause structure.
pub(crate) fn normalize_polite_phrase(input: &str) -> String {
    let raw = strip_leading_polite_raw(input);
    let collapsed = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();

    let mut s = collapsed
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';' | '"' | '\''))
        .trim()
        .to_string();

    while let Some(without_please) = s.strip_suffix(" please") {
        s = without_please
            .trim_end_matches([',', ' '])
            .trim()
            .to_string();
    }

    // Re-strip polite prefix once more in case punctuation removal exposed one.
    let re_stripped = strip_leading_polite_raw(&s);
    re_stripped
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';' | '"' | '\''))
        .trim()
        .to_string()
}

/// Returns `true` for pointing / highlighting / visual-locator queries that must
/// run in non-mutating overlay-only mode:
/// `"point to ..."`, `"point at ..."`, `"highlight ..."`, `"where is ..."`, `"show me ..."`.
pub fn is_pointing_prompt(input: &str) -> bool {
    let norm = normalize_polite_phrase(input);
    const POINTING_PREFIXES: &[&str] = &[
        "point to ",
        "point at ",
        "highlight ",
        "where is ",
        "where's ",
        "show me ",
    ];

    POINTING_PREFIXES
        .iter()
        .any(|p| norm.strip_prefix(p).is_some_and(|rest| !rest.trim().is_empty()))
}

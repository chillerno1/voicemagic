use regex::Regex;
use std::sync::OnceLock;

const REDACTED: &str = "[REDACTED]";

/// Scrubs bearer tokens, common API key formats (`sk-...`, `AIza...`, `ghp_...`,
/// `github_pat_...`, etc.), and any caller-provided exact secrets to `[REDACTED]`.
pub fn redact(input: &str, extra_secrets: &[&str]) -> String {
    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();

    let mut out = input.to_string();

    // 1. Scrub exact caller-supplied secrets longest-first so shorter substrings
    //    never partially fragment longer secrets.
    let mut secrets: Vec<&str> = extra_secrets
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    secrets.sort_unstable_by_key(|a| std::cmp::Reverse(a.len()));
    for secret in secrets {
        if out.contains(secret) {
            out = out.replace(secret, REDACTED);
        }
    }

    // 2. Scrub `Bearer <token>` authorization values.
    let bearer_re =
        BEARER_RE.get_or_init(|| Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap());
    out = bearer_re.replace_all(&out, "Bearer [REDACTED]").into_owned();

    // 3. Scrub common secret token prefixes.
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(
            r"\b(?:sk-[A-Za-z0-9_-]{6,}|AIza[0-9A-Za-z_-]{8,}|ghp_[A-Za-z0-9]{8,}|github_pat_[A-Za-z0-9_]{8,}|gh[ous]_[A-Za-z0-9]{8,}|xox[baprs]-[A-Za-z0-9-]{8,})\b",
        )
        .unwrap()
    });
    out = token_re.replace_all(&out, REDACTED).into_owned();

    out
}

//! Dual-gate secret and data-safety firewall shared between frag client (Gate 1)
//! and `frag-server` (Gate 2).

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

const REDACTED: &str = "[REDACTED]";
const HIGH_ENTROPY_MIN_LEN: usize = 24;
const HIGH_ENTROPY_THRESHOLD: f64 = 4.2;

/// Classification of a privacy firewall finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    Secret,
    CustomRule,
    HighEntropy,
    LocalLeak,
}

/// A single detection recorded by [`Firewall::scan`].
///
/// Raw secret material is never stored in [`Finding::masked`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub rule: String,
    pub line: usize,
    pub masked: String,
    pub category: FindingCategory,
}

/// A user- or organization-defined regex detection rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRule {
    pub name: String,
    pub pattern: String,
}

/// Configuration for [`Firewall`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanOptions {
    pub extra_patterns: Vec<CustomRule>,
    pub detect_high_entropy: bool,
    pub strip_local_paths: bool,
    pub strip_origin_session: bool,
}

/// Action policy applied by [`Firewall::scan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanPolicy {
    Strict,
    Redact,
}

/// Result returned by [`Firewall::scan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub allowed: bool,
    pub findings: Vec<Finding>,
    pub stripped: Vec<Finding>,
    pub sanitized: String,
}

struct BuiltinPatterns {
    pem_key: Regex,
    auth_header: Regex,
    cred_url: Regex,
    provider_tokens: Vec<(&'static str, Regex)>,
    env_secret_quoted: Regex,
    env_secret_unquoted: Regex,
    cred_colon: Regex,
    local_path: Regex,
    origin_session: Regex,
}

fn builtins() -> &'static BuiltinPatterns {
    static PATTERNS: OnceLock<BuiltinPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| BuiltinPatterns {
        pem_key: Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("valid PEM regex"),
        auth_header: Regex::new(
            r#"(?i)(["']?authorization["']?\s*:\s*["']?(?:bearer|basic)\s+)([^\s'"\n]+)"#,
        )
        .expect("valid authorization header regex"),
        cred_url: Regex::new(
            r"((?:postgres(?:ql)?|mysql|mariadb|rediss?|mongodb(?:\+srv)?|amqps?|https?)://[^/\s:@]+:)([^@\s/]+)(@)",
        )
        .expect("valid credentialed URL regex"),
        provider_tokens: vec![
            (
                "anthropic_key",
                Regex::new(r"\bsk-ant-[A-Za-z0-9_-]{16,}").expect("valid anthropic regex"),
            ),
            (
                "openai_key",
                Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").expect("valid openai regex"),
            ),
            (
                "github_token",
                Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{20,}").expect("valid github token regex"),
            ),
            (
                "github_pat",
                Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}").expect("valid github pat regex"),
            ),
            (
                "google_api_key",
                Regex::new(r"\bAIza[0-9A-Za-z_-]{30,}").expect("valid google api key regex"),
            ),
            (
                "slack_token",
                Regex::new(r"\bxox[baprs]-[0-9A-Za-z-]{10,}").expect("valid slack token regex"),
            ),
            (
                "aws_access_key",
                Regex::new(r"\bAKIA[0-9A-Z]{16}").expect("valid aws key regex"),
            ),
            (
                "gitlab_token",
                Regex::new(r"\bglpat-[A-Za-z0-9_-]{16,}").expect("valid gitlab token regex"),
            ),
            (
                "frag_workspace_token",
                Regex::new(r"\bfrag_ws_[A-Za-z0-9_-]{16,}").expect("valid frag workspace token regex"),
            ),
        ],
        env_secret_quoted: Regex::new(
            r#"(?i)\b((?:[A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|PRIVATE_KEY|PASSWORD|PASSWD|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|API_TOKEN|BEARER_TOKEN|SESSION_TOKEN|BOT_TOKEN|PRIVATE_TOKEN|SECRET_TOKEN|WORKSPACE_TOKEN|OAUTH_TOKEN|SERVICE_TOKEN|SECRET)|(?-i:(?:[A-Z0-9_]+_)?TOKEN))['"]?\s*[:=]\s*)(['"])([^\n'"]{8,})(['"])"#,
        )
        .expect("valid quoted env secret regex"),
        env_secret_unquoted: Regex::new(
            r#"(?i)\b((?:[A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|PRIVATE_KEY|PASSWORD|PASSWD|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN|API_TOKEN|BEARER_TOKEN|SESSION_TOKEN|BOT_TOKEN|PRIVATE_TOKEN|SECRET_TOKEN|WORKSPACE_TOKEN|OAUTH_TOKEN|SERVICE_TOKEN|SECRET)|(?-i:(?:[A-Z0-9_]+_)?TOKEN))\s*=\s*)(\[REDACTED(?::[^\s\]]+)?\]|[^\s'"\n;,)}\]]{8,})"#,
        )
        .expect("valid unquoted env secret regex"),
        // `key: "value"` / `key: value` after a credential key, including short values. A quoted
        // value needs 3+ characters; an unquoted one 4+ and a digit or symbol, so prose such as
        // `password: required` stays alone (counts and `&` references are skipped below).
        cred_colon: Regex::new(
            r#"(?i)\b([a-z0-9_-]*(?:password|passwd|secret|token|api[_-]?key|private[_-]?key|access[_-]?key)["']?[ \t]*:[ \t]*)(?:(["'])([^\n'"]{3,})(["'])|([^\s'"\n;,)}\]]{4,}))"#,
        )
        .expect("valid colon credential regex"),
        local_path: Regex::new(
            r"(?:/home/|/Users/|[A-Za-z]:\\[Uu]sers\\)[A-Za-z0-9_-](?:[A-Za-z0-9._-]*[A-Za-z0-9_-])?",
        )
        .expect("valid local path regex"),
        origin_session: Regex::new(r"(?m)^[ \t]*origin_session[ \t]*:([^\r\n]*)(?:\r?\n)?")
            .expect("valid origin_session regex"),
    })
}

#[derive(Clone, Debug)]
struct CompiledCustomRule {
    name: String,
    regex: Regex,
}

fn compile_custom_rule(name: &str, pattern: &str) -> Option<CompiledCustomRule> {
    if pattern.trim().is_empty() {
        return None;
    }
    let regex = Regex::new(pattern).ok()?;
    // Skip degenerate patterns that match the empty string so every character isn't rewritten.
    if regex.is_match("") {
        return None;
    }
    let trimmed = name.trim();
    let rule_name = if trimmed.is_empty() {
        "custom_rule".to_string()
    } else {
        trimmed.to_string()
    };
    Some(CompiledCustomRule {
        name: rule_name,
        regex,
    })
}

/// Compiled dual-gate secret and local-leakage scanner.
#[derive(Clone, Debug)]
pub struct Firewall {
    extra: Vec<CompiledCustomRule>,
    detect_high_entropy: bool,
    strip_local_paths: bool,
    strip_origin_session: bool,
}

impl Firewall {
    /// Compiles built-in rules alongside valid, non-degenerate custom rules from `opts`.
    pub fn new(opts: ScanOptions) -> Self {
        let _ = builtins();
        let extra = opts
            .extra_patterns
            .iter()
            .filter_map(|r| compile_custom_rule(&r.name, &r.pattern))
            .collect();
        Self {
            extra,
            detect_high_entropy: opts.detect_high_entropy,
            strip_local_paths: opts.strip_local_paths,
            strip_origin_session: opts.strip_origin_session,
        }
    }

    /// Scans `text` under `policy`, returning findings, stripped local-leak records, and
    /// sanitized output.
    ///
    /// Under [`ScanPolicy::Strict`], `allowed` is `true` only when `findings` is empty (items
    /// recorded in `stripped` do not block). Under [`ScanPolicy::Redact`], `allowed` is always
    /// `true` and matched secrets are replaced with `[REDACTED:<rule>]`.
    pub fn scan(&self, text: &str, policy: ScanPolicy) -> ScanReport {
        let (sanitized, findings, stripped) = scan_internal(
            text,
            &self.extra,
            self.detect_high_entropy,
            self.strip_local_paths,
            self.strip_origin_session,
            RedactFormat::WithRule,
        );
        let allowed = match policy {
            ScanPolicy::Strict => findings.is_empty(),
            ScanPolicy::Redact => true,
        };
        ScanReport {
            allowed,
            findings,
            stripped,
            sanitized,
        }
    }
}

/// Redacts sensitive credentials and user-configured secret patterns from text.
#[derive(Clone, Debug)]
pub struct Scrubber {
    extra: Vec<CompiledCustomRule>,
}

impl Scrubber {
    /// Builds a scrubber with built-in secret rules plus any valid non-empty `extra_patterns`.
    pub fn new(extra_patterns: &[String]) -> Self {
        let _ = builtins();
        let extra = extra_patterns
            .iter()
            .enumerate()
            .filter_map(|(i, pattern)| compile_custom_rule(&format!("custom_{i}"), pattern))
            .collect();
        Self { extra }
    }

    /// Replaces detected secrets with `[REDACTED]` and returns `(redacted_text, replacement_count)`.
    pub fn redact(&self, text: &str) -> (String, usize) {
        let (sanitized, findings, _) =
            scan_internal(text, &self.extra, false, false, false, RedactFormat::Plain);
        (sanitized, findings.len())
    }
}

#[derive(Clone, Copy)]
enum RedactFormat {
    Plain,
    WithRule,
}

impl RedactFormat {
    fn tag(self, rule: &str) -> String {
        match self {
            RedactFormat::Plain => REDACTED.to_string(),
            RedactFormat::WithRule => format!("[REDACTED:{rule}]"),
        }
    }
}

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut starts = vec![0usize];
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn line_of(&self, byte_offset: usize) -> usize {
        self.starts.partition_point(|&start| start <= byte_offset)
    }
}

#[derive(Default)]
struct SpanSet {
    spans: Vec<(usize, usize)>,
}

impl SpanSet {
    fn overlaps(&self, start: usize, end: usize) -> bool {
        let idx = self.spans.partition_point(|&(s, _)| s < end);
        idx > 0 && self.spans[idx - 1].1 > start
    }

    fn insert(&mut self, start: usize, end: usize) -> bool {
        if start >= end || self.overlaps(start, end) {
            return false;
        }
        let idx = self.spans.partition_point(|&(s, _)| s < end);
        self.spans.insert(idx, (start, end));
        true
    }
}

struct Replacement {
    start: usize,
    end: usize,
    replacement: String,
    finding: Finding,
    is_strip: bool,
}

struct ScanState<'a> {
    text: &'a str,
    lines: LineIndex,
    claimed: SpanSet,
    replacements: Vec<Replacement>,
    format: RedactFormat,
}

impl<'a> ScanState<'a> {
    fn new(text: &'a str, format: RedactFormat) -> Self {
        Self {
            text,
            lines: LineIndex::new(text),
            claimed: SpanSet::default(),
            replacements: Vec::new(),
            format,
        }
    }

    fn record_secret(
        &mut self,
        start: usize,
        end: usize,
        rule: &str,
        category: FindingCategory,
    ) {
        if !self.claimed.insert(start, end) {
            return;
        }
        let raw = &self.text[start..end];
        self.replacements.push(Replacement {
            start,
            end,
            replacement: self.format.tag(rule),
            finding: Finding {
                rule: rule.to_string(),
                line: self.lines.line_of(start),
                masked: mask_value(raw),
                category,
            },
            is_strip: false,
        });
    }

    fn record_strip(
        &mut self,
        start: usize,
        end: usize,
        rule: &str,
        masked_source: &str,
        replacement: String,
    ) {
        if !self.claimed.insert(start, end) {
            return;
        }
        self.replacements.push(Replacement {
            start,
            end,
            replacement,
            finding: Finding {
                rule: rule.to_string(),
                line: self.lines.line_of(start),
                masked: mask_value(masked_source),
                category: FindingCategory::LocalLeak,
            },
            is_strip: true,
        });
    }
}

fn scan_internal(
    text: &str,
    extra: &[CompiledCustomRule],
    detect_high_entropy: bool,
    strip_local_paths: bool,
    strip_origin_session: bool,
    format: RedactFormat,
) -> (String, Vec<Finding>, Vec<Finding>) {
    let p = builtins();
    let mut state = ScanState::new(text, format);

    // 1. PEM private key blocks first so multiline base64 cannot trigger inner token rules.
    for m in p.pem_key.find_iter(text) {
        if !is_redacted_marker(m.as_str()) {
            state.record_secret(m.start(), m.end(), "pem_private_key", FindingCategory::Secret);
        }
    }

    // 2. Authorization headers before provider tokens so `Bearer sk-...` counts once.
    for caps in p.auth_header.captures_iter(text) {
        if let Some(m) = caps.get(2)
            && !is_redacted_marker(m.as_str())
        {
            state.record_secret(m.start(), m.end(), "auth_header", FindingCategory::Secret);
        }
    }

    // 3. Credentialed URLs before env/provider rules.
    for caps in p.cred_url.captures_iter(text) {
        if let Some(m) = caps.get(2)
            && !is_redacted_marker(m.as_str())
        {
            state.record_secret(m.start(), m.end(), "credentialed_url", FindingCategory::Secret);
        }
    }

    // 4. Provider API keys and tokens.
    for (rule_name, re) in &p.provider_tokens {
        for m in re.find_iter(text) {
            state.record_secret(m.start(), m.end(), rule_name, FindingCategory::Secret);
        }
    }

    // 5a. Quoted env/config secrets (supports multi-word values), keeping matching quotes.
    for caps in p.env_secret_quoted.captures_iter(text) {
        let (Some(open_q), Some(val), Some(close_q)) = (caps.get(2), caps.get(3), caps.get(4))
        else {
            continue;
        };
        if open_q.as_str() != close_q.as_str() || is_placeholder(val.as_str().trim()) {
            continue;
        }
        state.record_secret(val.start(), val.end(), "env_secret", FindingCategory::Secret);
    }

    // 5b. Unquoted `KEY=value` secrets, skipping placeholders and code-like identifiers.
    for caps in p.env_secret_unquoted.captures_iter(text) {
        let Some(val) = caps.get(2) else {
            continue;
        };
        let s = val.as_str();
        if is_placeholder(s) || is_code_like(s) {
            continue;
        }
        state.record_secret(val.start(), val.end(), "env_secret", FindingCategory::Secret);
    }

    // 5c. `key: value` credentials with short values (JSON/YAML-like text).
    for caps in p.cred_colon.captures_iter(text) {
        let quoted = match (caps.get(2), caps.get(3), caps.get(4)) {
            (Some(open_q), Some(val), Some(close_q)) if open_q.as_str() == close_q.as_str() => Some(val),
            _ => None,
        };
        let (val, is_quoted) = match (quoted, caps.get(5)) {
            (Some(val), _) => (val, true),
            (None, Some(val)) => (val, false),
            _ => continue,
        };
        let s = val.as_str();
        let trimmed = s.trim();
        if is_placeholder(trimmed) || is_code_like(trimmed) || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            continue;
        }
        // Unquoted: plain words, plain counts (`token: 4096`) and Rust references (`token: &str`)
        // are prose or code, not credentials.
        if !is_quoted && (s.chars().all(char::is_alphabetic) || s.chars().all(|c| c.is_ascii_digit()) || s.starts_with('&')) {
            continue;
        }
        state.record_secret(val.start(), val.end(), "env_secret", FindingCategory::Secret);
    }

    // 6. Custom org/user regex rules.
    for rule in extra {
        for m in rule.regex.find_iter(text) {
            if m.start() == m.end() || is_redacted_marker(m.as_str()) {
                continue;
            }
            state.record_secret(m.start(), m.end(), &rule.name, FindingCategory::CustomRule);
        }
    }

    // 7. Optional local-leakage stripping (recorded in `stripped`, does not block writes).
    if strip_origin_session {
        for caps in p.origin_session.captures_iter(text) {
            let Some(full) = caps.get(0) else {
                continue;
            };
            let raw_val = caps
                .get(1)
                .map(|m| m.as_str().trim().trim_matches(|c| c == '"' || c == '\''))
                .unwrap_or("");
            state.record_strip(full.start(), full.end(), "origin_session", raw_val, String::new());
        }
    }

    if strip_local_paths {
        for m in p.local_path.find_iter(text) {
            if !has_path_prefix_boundary(text, m.start()) {
                continue;
            }
            state.record_strip(
                m.start(),
                m.end(),
                "local_path",
                m.as_str(),
                "<home>".to_string(),
            );
        }
    }

    // 8. Optional Shannon high-entropy token detector.
    if detect_high_entropy {
        scan_high_entropy(&mut state);
    }

    // Sort all non-overlapping replacements into document order and apply in one pass.
    state.replacements.sort_by_key(|r| r.start);

    let mut sanitized = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut findings = Vec::new();
    let mut stripped = Vec::new();

    for rep in state.replacements {
        sanitized.push_str(&text[cursor..rep.start]);
        sanitized.push_str(&rep.replacement);
        cursor = rep.end;
        if rep.is_strip {
            stripped.push(rep.finding);
        } else {
            findings.push(rep.finding);
        }
    }
    sanitized.push_str(&text[cursor..]);

    (sanitized, findings, stripped)
}

fn scan_high_entropy(state: &mut ScanState<'_>) {
    let text = state.text;
    let mut chunk_start: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if is_outer_delimiter(ch) {
            if let Some(start) = chunk_start.take() {
                inspect_entropy_chunk(state, start, idx);
            }
        } else if chunk_start.is_none() {
            chunk_start = Some(idx);
        }
    }
    if let Some(start) = chunk_start {
        inspect_entropy_chunk(state, start, text.len());
    }
}

fn inspect_entropy_chunk(state: &mut ScanState<'_>, start: usize, end: usize) {
    let chunk = &state.text[start..end];
    if chunk.len() < HIGH_ENTROPY_MIN_LEN {
        return;
    }
    // Whole-chunk allowlists must run before splitting on `=` / `:` so URLs, paths, and
    // already-redacted markers are never split into high-entropy fragments.
    if chunk.starts_with("[REDACTED")
        || is_url_like(chunk)
        || is_path_like(chunk)
        || is_windows_path(chunk)
    {
        return;
    }

    let (mut tok_start, mut tok_end) = trim_token_bounds(state.text, start, end);
    if tok_end <= tok_start {
        return;
    }

    // Extract value portion of `KEY=VALUE` (ignoring trailing base64 `=` padding) or `KEY:VALUE`.
    let tok = &state.text[tok_start..tok_end];
    if let Some(eq) = tok.find('=') {
        let left = &tok[..eq];
        let right = &tok[eq + 1..];
        if !left.is_empty()
            && !right.is_empty()
            && !right.bytes().all(|b| b == b'=')
            && left
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            tok_start += eq + 1;
            let (s, e) = trim_token_bounds(state.text, tok_start, tok_end);
            tok_start = s;
            tok_end = e;
        }
    } else if let Some(colon) = tok.find(':')
        && !tok[colon + 1..].contains(':')
    {
        let left = &tok[..colon];
        let right = &tok[colon + 1..];
        if !left.is_empty()
            && !right.is_empty()
            && left
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            tok_start += colon + 1;
            let (s, e) = trim_token_bounds(state.text, tok_start, tok_end);
            tok_start = s;
            tok_end = e;
        }
    }

    if tok_end <= tok_start {
        return;
    }
    let tok = &state.text[tok_start..tok_end];
    if tok.len() < HIGH_ENTROPY_MIN_LEN
        || !tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
        || tok.starts_with("[REDACTED")
        || is_redacted_marker(tok)
        || is_path_like(tok)
        || is_pure_hex(tok)
        || is_uuid(tok)
        || tok.strip_prefix("urn:uuid:").is_some_and(is_uuid)
    {
        return;
    }

    let has_upper = tok.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = tok.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    if !(has_upper && has_lower && has_digit) {
        return;
    }

    if shannon_entropy(tok) <= HIGH_ENTROPY_THRESHOLD {
        return;
    }

    state.record_secret(tok_start, tok_end, "high_entropy", FindingCategory::HighEntropy);
}

fn trim_token_bounds(text: &str, mut start: usize, mut end: usize) -> (usize, usize) {
    while start < end {
        let slice = &text[start..end];
        if slice.starts_with("[REDACTED") {
            break;
        }
        let Some(first) = slice.chars().next() else {
            break;
        };
        if matches!(first, '[' | '*' | '~') {
            start += first.len_utf8();
        } else {
            break;
        }
    }
    while start < end {
        let slice = &text[start..end];
        if slice.starts_with("[REDACTED") && slice.ends_with(']') {
            break;
        }
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        if matches!(last, '.' | ':' | ']' | '!' | '?' | '*' | '~') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    (start, end)
}

fn is_outer_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '{' | '}' | '<' | '>'
        )
}

fn is_url_like(s: &str) -> bool {
    s.contains("://")
}

fn is_path_like(s: &str) -> bool {
    if !s.contains('/') {
        return false;
    }
    if s.starts_with('/')
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with("~/")
        || s.contains("://")
    {
        return true;
    }
    const PATH_SEGMENTS: &[&str] = &[
        "/src/", "/home/", "/Users/", "/etc/", "/var/", "/usr/", "/tmp/",
    ];
    if PATH_SEGMENTS.iter().any(|seg| s.contains(seg)) {
        return true;
    }
    let trimmed = s.trim_end_matches(['.', ':', ']', '!', '?', '*', '~']);
    const PATH_EXTENSIONS: &[&str] = &[
        ".rs", ".md", ".json", ".toml", ".txt", ".html", ".js", ".ts", ".py", ".go", ".yml",
        ".yaml", ".sh", ".css", ".sql",
    ];
    let lower = trimmed.to_ascii_lowercase();
    PATH_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn is_windows_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

fn is_pure_hex(s: &str) -> bool {
    let core = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    !core.is_empty() && core.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

fn shannon_entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    let mut total = 0u32;
    for &b in s.as_bytes() {
        counts[b as usize] += 1;
        total += 1;
    }
    if total == 0 {
        return 0.0;
    }
    let total_f = f64::from(total);
    let mut entropy = 0.0f64;
    for &c in &counts {
        if c > 0 {
            let p = f64::from(c) / total_f;
            entropy -= p * p.log2();
        }
    }
    entropy
}

fn has_path_prefix_boundary(text: &str, start: usize) -> bool {
    match text[..start].chars().next_back() {
        None => true,
        Some(c) => !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
    }
}

fn mask_value(raw: &str) -> String {
    let chars: Vec<char> = raw
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let keep = match chars.len() {
        0..=10 => return "****".to_string(),
        11..=15 => 2,
        _ => 4,
    };
    let prefix: String = chars[..keep].iter().collect();
    let suffix: String = chars[chars.len() - keep..].iter().collect();
    format!("{prefix}****{suffix}")
}

fn is_redacted_marker(val: &str) -> bool {
    val == REDACTED
        || (val.starts_with("[REDACTED:")
            && val.ends_with(']')
            && val.len() > "[REDACTED:]".len())
}

fn is_placeholder(val: &str) -> bool {
    is_redacted_marker(val) || val.starts_with('$') || (val.starts_with('<') && val.ends_with('>'))
}

fn is_code_like(val: &str) -> bool {
    val.starts_with("Option<")
        || val == "String"
        || val.starts_with("String::")
        || val.starts_with("Vec<")
        || val.starts_with("self.")
        || val.starts_with("cfg.")
}

/// Whether the name of a field alone tells that its value is a secret.
pub fn is_credential_key(key: &str) -> bool {
    static KEY: OnceLock<Regex> = OnceLock::new();
    KEY.get_or_init(|| {
        Regex::new(r"(?i)(?:password|passwd|passphrase|secret|token|credentials?|authorization|api[_-]?key|private[_-]?key|access[_-]?key)$")
            .expect("valid credential key regex")
    })
    .is_match(key)
}

/// Scans a string value together with its credential key as `key: "value"`, so a short value
/// after `password` is seen like the same text in an assignment. Returns the sanitized value.
fn scan_with_key(key: &str, text: &str, location: &str, scan: &mut impl FnMut(&str, &str) -> String) -> String {
    // Quotes and newlines would end the value early; the probe line swaps them for `_`.
    let probe: String = text.chars().map(|c| if matches!(c, '\n' | '\r' | '"' | '\'') { '_' } else { c }).collect();
    let key_probe: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let line = format!("{key_probe}: \"{probe}\"");
    let scanned = scan(location, &line);
    if scanned == line {
        return text.to_string();
    }
    let prefix = format!("{key_probe}: \"");
    match scanned.strip_prefix(&prefix).and_then(|rest| rest.strip_suffix('"')) {
        Some(value) if probe == text => value.to_string(),
        _ => "[REDACTED:env_secret]".to_string(),
    }
}

/// Transform JSON string values and object keys. Untrusted objects use numeric
/// locations so a finding in a key cannot put the key itself in diagnostics.
/// Enable `named_fields` only for objects with trusted, fixed schema keys.
pub fn scan_json_strings(
    value: &serde_json::Value,
    location: &str,
    named_fields: bool,
    scan: &mut impl FnMut(&str, &str) -> String,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    Some(match value {
        Value::String(text) => Value::String(scan(location, text)),
        Value::Array(values) => Value::Array(values.iter().enumerate()
            .map(|(index, value)| scan_json_strings(value, &format!("{location}[{index}]"), named_fields, scan))
            .collect::<Option<_>>()?),
        Value::Object(values) => {
            let mut scanned = serde_json::Map::new();
            for (index, (key, value)) in values.iter().enumerate() {
                let field = if named_fields { format!("{location}.{key}") }
                    else { format!("{location}.field[{index}]") };
                let value = match value {
                    // A credential key gives its string value the context the rules need.
                    Value::String(text) if is_credential_key(key) => {
                        Value::String(scan_with_key(key, text, &field, scan))
                    }
                    value => scan_json_strings(value, &field, named_fields, scan)?,
                };
                let key = scan(&format!("{field}.key"), key);
                if scanned.insert(key, value).is_some() {
                    return None;
                }
            }
            Value::Object(scanned)
        }
        value => value.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict_firewall() -> Firewall {
        Firewall::new(ScanOptions::default())
    }

    fn full_firewall() -> Firewall {
        Firewall::new(ScanOptions {
            extra_patterns: Vec::new(),
            detect_high_entropy: true,
            strip_local_paths: true,
            strip_origin_session: true,
        })
    }

    #[test]
    fn detects_aws_access_key() {
        let fw = strict_firewall();
        let secret = "AKIAIOSFODNN7EXAMPLE";
        let report = fw.scan(&format!("aws_key = {secret}"), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "aws_access_key");
        assert_eq!(report.findings[0].category, FindingCategory::Secret);
        assert_eq!(report.findings[0].line, 1);
        assert_eq!(report.findings[0].masked, "AKIA****MPLE");
        assert!(!report.findings[0].masked.contains(secret));
    }

    #[test]
    fn detects_anthropic_key() {
        let fw = strict_firewall();
        let secret = "sk-ant-api03-abcdef1234567890";
        let report = fw.scan(&format!("token={secret}"), ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "anthropic_key");
        assert_eq!(report.sanitized, "token=[REDACTED:anthropic_key]");
        assert!(!report.findings[0].masked.contains(secret));
    }

    #[test]
    fn detects_openai_key() {
        let fw = strict_firewall();
        let secret = "sk-1234567890abcdef1234";
        let report = fw.scan(&format!("key={secret}"), ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "openai_key");
        assert_eq!(report.sanitized, "key=[REDACTED:openai_key]");
    }

    #[test]
    fn detects_github_classic_and_pat_tokens() {
        let fw = strict_firewall();
        let classic = "ghp_1234567890abcdefghij1234";
        let pat = "github_pat_1234567890_abcdefghij";
        let input = format!("line1 {classic}\nline2 {pat}\n");
        let report = fw.scan(&input, ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 2);
        assert_eq!(report.findings[0].rule, "github_token");
        assert_eq!(report.findings[0].line, 1);
        assert_eq!(report.findings[1].rule, "github_pat");
        assert_eq!(report.findings[1].line, 2);
    }

    #[test]
    fn detects_gitlab_pat_token() {
        let fw = strict_firewall();
        let secret = "glpat-1234567890abcdefghij";
        let report = fw.scan(&format!("GITLAB={secret}"), ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "gitlab_token");
        assert_eq!(report.sanitized, "GITLAB=[REDACTED:gitlab_token]");
        assert!(!report.findings[0].masked.contains(secret));
    }

    #[test]
    fn detects_slack_token() {
        let fw = strict_firewall();
        let secret = "xoxb-1234567890-abcdefg";
        let report = fw.scan(&format!("slack: {secret}"), ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "slack_token");
        assert_eq!(report.sanitized, "slack: [REDACTED:slack_token]");
    }

    #[test]
    fn detects_google_api_key() {
        let fw = strict_firewall();
        let secret = "AIzaSyD-1234567890abcdefgHIJKLMN_opqr";
        let report = fw.scan(secret, ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "google_api_key");
    }

    #[test]
    fn detects_frag_workspace_token() {
        let fw = strict_firewall();
        let secret = "frag_ws_9a8b7c6d5e4f3a2b1c0d9e8f";
        let report = fw.scan(&format!("workspace_key: {secret}"), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "frag_workspace_token");
        assert_eq!(report.findings[0].category, FindingCategory::Secret);
        assert_eq!(report.sanitized, "workspace_key: [REDACTED:frag_workspace_token]");
        assert!(!report.findings[0].masked.contains(secret));
    }

    #[test]
    fn detects_pem_private_key_and_preserves_subsequent_line_numbers() {
        let fw = strict_firewall();
        let input = "\
line 1
-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEA1234567890abcdef
abcdef1234567890
-----END RSA PRIVATE KEY-----
line 6
AKIAIOSFODNN7EXAMPLE
";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 2);
        assert_eq!(report.findings[0].rule, "pem_private_key");
        assert_eq!(report.findings[0].line, 2);
        assert_eq!(report.findings[1].rule, "aws_access_key");
        assert_eq!(report.findings[1].line, 7);
        assert_eq!(
            report.sanitized,
            "line 1\n[REDACTED:pem_private_key]\nline 6\n[REDACTED:aws_access_key]\n"
        );
    }

    #[test]
    fn detects_postgres_and_other_credentialed_urls() {
        let fw = strict_firewall();
        let input = "\
postgres://alice:s3cr3tPass@db.internal:5432/app
mysql://root:mySqlPass99@db.local:3306/prod
redis://default:redisPass99@cache:6379
mongodb+srv://admin:mongoSecret@cluster.example.net/prod
amqp://guest:rabbitSecret@mq.internal:5672/
https://ci:gh_token_here@github.com/org/repo.git
";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 6);
        assert!(report.findings.iter().all(|f| f.rule == "credentialed_url"));
        assert!(report.sanitized.contains("postgres://alice:[REDACTED:credentialed_url]@db.internal:5432/app"));
        assert!(report.sanitized.contains("mysql://root:[REDACTED:credentialed_url]@db.local:3306/prod"));
        assert!(report.sanitized.contains("amqp://guest:[REDACTED:credentialed_url]@mq.internal:5672/"));
        assert_eq!(report.findings[0].masked, "****");
    }

    #[test]
    fn detects_authorization_headers_and_counts_bearer_provider_once() {
        let fw = strict_firewall();
        let input = "Authorization: Bearer sk-1234567890abcdef1234\nAuthorization: Basic dXNlcjpwYXNz\n";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 2);
        assert_eq!(report.findings[0].rule, "auth_header");
        assert_eq!(report.findings[1].rule, "auth_header");
        assert_eq!(
            report.sanitized,
            "Authorization: Bearer [REDACTED:auth_header]\nAuthorization: Basic [REDACTED:auth_header]\n"
        );
    }

    #[test]
    fn detects_quoted_and_unquoted_env_secrets() {
        let fw = strict_firewall();
        let input = "\
DB_PASSWORD=super_secret_pw
DB_PASSWORD=\"my super secret\"
MY_API_KEY='custom_token_value'
CLIENT_SECRET=\"oauth_secret_12345\"
MY_TOKEN=token_value_987654
";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 5);
        assert!(report.findings.iter().all(|f| f.rule == "env_secret"));
        assert!(report.sanitized.contains("DB_PASSWORD=[REDACTED:env_secret]\n"));
        assert!(report.sanitized.contains("DB_PASSWORD=\"[REDACTED:env_secret]\"\n"));
        assert!(report.sanitized.contains("MY_API_KEY='[REDACTED:env_secret]'\n"));
        assert!(report.sanitized.contains("CLIENT_SECRET=\"[REDACTED:env_secret]\"\n"));
        assert!(report.sanitized.contains("MY_TOKEN=[REDACTED:env_secret]\n"));
    }

    #[test]
    fn preserves_env_placeholders_and_code_like_values() {
        let fw = strict_firewall();
        let input = "\
DB_PASSWORD=$API_KEY_VALUE
DB_PASSWORD=${DB_PASSWORD}
DB_PASSWORD=<your-secret-token>
DB_PASSWORD=\"$QUOTED_VAR\"
DB_PASSWORD=\"<your secret>\"
DB_PASSWORD=[REDACTED]
DB_PASSWORD=[REDACTED:env_secret]
let p1 = password = cfg.password;
let p2 = api_key = self.api_key;
let p3 = access_token = Option<String>;
let p4 = secret_key = Vec<String>;
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed);
        assert!(report.findings.is_empty());
        assert_eq!(report.sanitized, input);
    }

    #[test]
    fn detects_short_and_unquoted_values_after_credential_keys() {
        let fw = strict_firewall();
        for text in ["password: \"hunter2\"", "password: hunter2", "{\"token\": \"abc123\"}", "api_key: k3y!"] {
            let report = fw.scan(text, ScanPolicy::Strict);
            assert!(!report.allowed, "{text}");
            assert_eq!(report.findings[0].rule, "env_secret");
        }
        let redacted = fw.scan("password: \"hunter2\"\npasswd: hunter2", ScanPolicy::Redact);
        assert_eq!(redacted.sanitized, "password: \"[REDACTED:env_secret]\"\npasswd: [REDACTED:env_secret]");
        for text in ["password: required", "the token: expired soon", "secret: \"\"", "password: \"no\"",
            "password: $DB_PASSWORD", "token: https://example.com/x", "max_tokens: 4096", "secret: 42",
            "budget token: 600000", "fn auth(token: &str)"]
        {
            let report = fw.scan(text, ScanPolicy::Strict);
            assert!(report.allowed && report.sanitized == text, "{text}");
        }
    }

    #[test]
    fn json_scan_keeps_credential_key_context() {
        let fw = strict_firewall();
        let value = serde_json::json!({
            "password": "hunter2", "note": "hunter2", "nested": [{"apiKey": "ab\"c1"}], "n": 5,
        });
        let mut strict_hits = 0;
        scan_json_strings(&value, "crew", false, &mut |location, text| {
            let report = fw.scan(text, ScanPolicy::Strict);
            strict_hits += usize::from(!report.allowed);
            let _ = location;
            text.to_string()
        });
        assert_eq!(strict_hits, 2);
        let out = scan_json_strings(&value, "crew", false, &mut |_, text| fw.scan(text, ScanPolicy::Redact).sanitized)
            .expect("no collision");
        assert_eq!(out["password"], "[REDACTED:env_secret]");
        assert_eq!(out["note"], "hunter2");
        assert_eq!(out["n"], 5);
        assert_eq!(out["nested"][0]["apiKey"], "[REDACTED:env_secret]");
    }

    #[test]
    fn applies_custom_org_regex_and_skips_invalid_or_degenerate_rules() {
        let fw = Firewall::new(ScanOptions {
            extra_patterns: vec![
                CustomRule {
                    name: "broken".to_string(),
                    pattern: "[unclosed".to_string(),
                },
                CustomRule {
                    name: "empty".to_string(),
                    pattern: "   ".to_string(),
                },
                CustomRule {
                    name: "degenerate".to_string(),
                    pattern: "a*".to_string(),
                },
                CustomRule {
                    name: "acme_corp_id".to_string(),
                    pattern: r"ACME-[A-Z0-9]{12}".to_string(),
                },
            ],
            ..ScanOptions::default()
        });
        let secret = "ACME-9K8L7M6N5P4Q";
        let report = fw.scan(&format!("ref={secret} ok=1"), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "acme_corp_id");
        assert_eq!(report.findings[0].category, FindingCategory::CustomRule);
        assert_eq!(report.findings[0].masked, "ACME****5P4Q");
        assert_eq!(report.sanitized, "ref=[REDACTED:acme_corp_id] ok=1");
    }

    #[test]
    fn custom_rule_empty_name_falls_back_to_default() {
        let fw = Firewall::new(ScanOptions {
            extra_patterns: vec![CustomRule {
                name: "  ".to_string(),
                pattern: r"CORP_[0-9]{10}".to_string(),
            }],
            ..ScanOptions::default()
        });
        let report = fw.scan("id=CORP_1234567890", ScanPolicy::Redact);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "custom_rule");
        assert_eq!(report.sanitized, "id=[REDACTED:custom_rule]");
    }

    #[test]
    fn high_entropy_detects_random_opaque_token() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let secret = "7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d";
        let report = fw.scan(&format!("opaque value is {secret}."), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "high_entropy");
        assert_eq!(report.findings[0].category, FindingCategory::HighEntropy);
        assert_eq!(report.sanitized, "opaque value is [REDACTED:high_entropy].");
        assert!(!report.findings[0].masked.contains(secret));
    }

    #[test]
    fn high_entropy_extracts_value_from_env_assignment() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let secret = "aB3dE6gH9jK2mN5pQ8rS1tU4vW7xY0z2";
        let report = fw.scan(&format!("OPAQUE_CRED={secret}"), ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "high_entropy");
        assert_eq!(report.sanitized, "OPAQUE_CRED=[REDACTED:high_entropy]");
    }

    #[test]
    fn high_entropy_detects_markdown_bold_wrapped_token() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let report = fw.scan("**aB3dE6gH9jK2mN5pQ8rS1tU4**", ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "high_entropy");
        assert_eq!(report.sanitized, "**[REDACTED:high_entropy]**");
    }

    #[test]
    fn high_entropy_detects_base64_with_padding() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let secret = "QmFzZTY0U2VjcmV0S2V5OTg3NjU0MzIxMA==";
        let report = fw.scan(&format!("b64: {secret}"), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "high_entropy");
    }

    #[test]
    fn high_entropy_detects_base64_containing_slash() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let b64_secret = "k9M2pQ7x/W4vN8bF3+cH6jR1tY5zA0eL9d/xK==";
        let report = fw.scan(&format!("blob: {b64_secret}"), ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "high_entropy");
        assert_eq!(report.findings[0].category, FindingCategory::HighEntropy);
        assert_eq!(report.sanitized, "blob: [REDACTED:high_entropy]");

        let env_report = fw.scan(&format!("OPAQUE_B64={b64_secret}"), ScanPolicy::Redact);
        assert!(env_report.allowed);
        assert_eq!(env_report.findings.len(), 1);
        assert_eq!(env_report.sanitized, "OPAQUE_B64=[REDACTED:high_entropy]");
    }

    #[test]
    fn high_entropy_skips_git_sha_and_sha256_hashes() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
git_sha = e3b0c44298fc1c149afbf4c8996fb92427ae41e4
mixed_hex = E3b0C44298fc1C149afBf4c8996fb92427aE41e4
sha256 = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
prefixed = 0xE3b0C44298fc1C149afBf4c8996fb92427aE41e4
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_skips_uuids() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
lower = 550e8400-e29b-41d4-a716-446655440000
mixed = 550E8400-e29b-41D4-a716-446655440000
urn = urn:uuid:550E8400-e29b-41D4-a716-446655440000
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_skips_urls() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
https://example.com/api/v1/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
http://localhost:8080/callback?state=7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_skips_file_paths() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
/workspace/frag/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d.rs
./7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
../7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
~/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
repo/src/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
src/memory/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d.md
config/7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d.toml
C:\\Projects\\frag\\7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d.rs
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_skips_already_redacted_markers() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
a = [REDACTED]
b = [REDACTED:high_entropy]
c = [REDACTED:Rule7kM9pQ2xW4vN8bF3cH6jR1tY5]
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_skips_short_low_entropy_and_missing_char_classes() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "\
short = 7kM9pQ2xW4vN8bF3cH6jR1t
low_ent = Aa1Aa1Aa1Aa1Aa1Aa1Aa1Aa1Aa1
no_upper = 7km9pq2xw4vn8bf3ch6jr1ty5za0el9d
no_lower = 7KM9PQ2XW4VN8BF3CH6JR1TY5ZA0EL9D
no_digit = aBcDeFgHiJkLmNoPqRsTuVwXyZaBcDeF
camel = MyVeryLongCamelCaseVariableName1
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn high_entropy_does_not_duplicate_builtin_provider_token() {
        let fw = Firewall::new(ScanOptions {
            detect_high_entropy: true,
            ..ScanOptions::default()
        });
        let input = "sk-ant-7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "anthropic_key");
        assert_eq!(report.sanitized, "[REDACTED:anthropic_key]");
    }

    #[test]
    fn strips_unix_macos_and_windows_local_paths_without_blocking() {
        let fw = Firewall::new(ScanOptions {
            strip_local_paths: true,
            ..ScanOptions::default()
        });
        let input = "\
linux: /home/alice/Projects/frag
macos: /Users/bob/Documents/notes.md
win: C:\\Users\\carol\\AppData\\Local\\frag
sentence: See /home/john.doe.
url: https://example.com/home/about
placeholder: /home/<user>/repo
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed);
        assert!(report.findings.is_empty());
        assert_eq!(report.stripped.len(), 4);
        assert!(report.stripped.iter().all(|f| f.category == FindingCategory::LocalLeak));
        assert!(report.stripped.iter().all(|f| f.rule == "local_path"));
        assert!(report.sanitized.contains("linux: <home>/Projects/frag"));
        assert!(report.sanitized.contains("macos: <home>/Documents/notes.md"));
        assert!(report.sanitized.contains("win: <home>\\AppData\\Local\\frag"));
        assert!(report.sanitized.contains("sentence: See <home>."));
        assert!(report.sanitized.contains("url: https://example.com/home/about"));
        assert!(report.sanitized.contains("placeholder: /home/<user>/repo"));
    }

    #[test]
    fn strips_origin_session_line_without_blocking() {
        let fw = Firewall::new(ScanOptions {
            strip_origin_session: true,
            ..ScanOptions::default()
        });
        let input = "\
---
id: note-1
origin_session: 55911d822ad0
tags: [rust]
---

Body text
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed);
        assert!(report.findings.is_empty());
        assert_eq!(report.stripped.len(), 1);
        assert_eq!(report.stripped[0].rule, "origin_session");
        assert_eq!(report.stripped[0].line, 3);
        assert_eq!(report.stripped[0].category, FindingCategory::LocalLeak);
        assert_eq!(report.stripped[0].masked, "55****d0");
        assert!(!report.stripped[0].masked.contains("55911d822ad0"));
        assert_eq!(
            report.sanitized,
            "---\nid: note-1\ntags: [rust]\n---\n\nBody text\n"
        );
    }

    #[test]
    fn strict_rejects_secrets_while_allowing_local_leak_only() {
        let fw = full_firewall();

        let leak_only = "origin_session: 55911d822ad0\npath: /home/alice/work\n";
        let r_ok = fw.scan(leak_only, ScanPolicy::Strict);
        assert!(r_ok.allowed);
        assert!(r_ok.findings.is_empty());
        assert_eq!(r_ok.stripped.len(), 2);
        assert_eq!(r_ok.sanitized, "path: <home>/work\n");

        let with_secret = "origin_session: 55911d822ad0\npath: /home/alice/work\nkey: AKIAIOSFODNN7EXAMPLE\n";
        let r_reject = fw.scan(with_secret, ScanPolicy::Strict);
        assert!(!r_reject.allowed);
        assert_eq!(r_reject.findings.len(), 1);
        assert_eq!(r_reject.findings[0].line, 3);
        assert_eq!(r_reject.stripped.len(), 2);

        let r_redact = fw.scan(with_secret, ScanPolicy::Redact);
        assert!(r_redact.allowed);
        assert_eq!(r_redact.findings.len(), 1);
        assert_eq!(r_redact.stripped.len(), 2);
        assert_eq!(
            r_redact.sanitized,
            "path: <home>/work\nkey: [REDACTED:aws_access_key]\n"
        );
    }

    #[test]
    fn masked_preview_never_exposes_raw_secret() {
        let short = "s3cr3tPass";
        assert_eq!(mask_value(short), "****");
        assert!(!mask_value(short).contains(short));

        let eleven = "12345678901";
        assert_eq!(mask_value(eleven), "12****01");
        assert!(!mask_value(eleven).contains(eleven));

        let fifteen = "123456789012345";
        assert_eq!(mask_value(fifteen), "12****45");
        assert!(!mask_value(fifteen).contains(fifteen));

        let sixteen = "1234567890123456";
        assert_eq!(mask_value(sixteen), "1234****3456");
        assert!(!mask_value(sixteen).contains(sixteen));

        let fw = full_firewall();
        let secrets = [
            "AKIAIOSFODNN7EXAMPLE",
            "sk-ant-api03-abcdef1234567890",
            "glpat-1234567890abcdefghij",
            "frag_ws_9a8b7c6d5e4f3a2b1c0d",
            "7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d",
            "super_secret_password_value",
        ];
        for secret in secrets {
            let report = fw.scan(&format!("DB_PASSWORD={secret}"), ScanPolicy::Strict);
            assert!(!report.findings.is_empty(), "expected finding for {secret}");
            for f in &report.findings {
                assert!(
                    !f.masked.contains(secret),
                    "masked preview leaked raw secret: {}",
                    f.masked
                );
                assert!(f.masked.contains("****"));
            }
        }
    }

    #[test]
    fn firewall_redact_is_idempotent_across_all_features() {
        let fw = full_firewall();
        let input = "\
---
origin_session: 55911d822ad0
---
home: /home/alice/repo
aws: AKIAIOSFODNN7EXAMPLE
db: postgres://alice:s3cr3tPass@db.internal:5432/app
hdr: Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig
env: DB_PASSWORD=super_secret_pw
ent: 7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
";
        let first = fw.scan(input, ScanPolicy::Redact);
        assert!(first.allowed);
        assert_eq!(first.findings.len(), 5);
        assert_eq!(first.stripped.len(), 2);

        let second = fw.scan(&first.sanitized, ScanPolicy::Strict);
        assert!(second.allowed, "unexpected findings on rescan: {:?}", second.findings);
        assert!(second.findings.is_empty());
        assert!(second.stripped.is_empty());
        assert_eq!(second.sanitized, first.sanitized);
    }

    #[test]
    fn strip_origin_session_prevents_high_entropy_false_positive_on_stripped_line() {
        let fw = full_firewall();
        let input = "origin_session: 7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d\nhello world\n";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(report.allowed, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
        assert_eq!(report.stripped.len(), 1);
        assert_eq!(report.sanitized, "hello world\n");
    }

    #[test]
    fn real_secret_on_origin_session_line_is_still_blocked() {
        let fw = full_firewall();
        let input = "origin_session: sk-ant-api03-abcdef1234567890\nhello\n";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(!report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].rule, "anthropic_key");
    }

    #[test]
    fn scrubber_backward_compatibility_and_new_provider_tokens() {
        let scrubber = Scrubber::new(&[r"CUSTOM_[A-Z0-9]{8}".to_string()]);
        let input = "\
glpat-1234567890abcdefghij
frag_ws_1234567890abcdef1234
token=CUSTOM_AB12CD34
path=/home/alice/repo
origin_session: 55911d822ad0
";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 3);
        assert!(out.contains("[REDACTED]\n[REDACTED]\ntoken=[REDACTED]\n"));
        // Scrubber does not strip local paths or origin_session.
        assert!(out.contains("path=/home/alice/repo"));
        assert!(out.contains("origin_session: 55911d822ad0"));
    }

    #[test]
    fn handles_unicode_input_without_panicking() {
        let fw = full_firewall();
        let input = "Poznamka pre /home/alice/dokumenty: kluc AKIAIOSFODNN7EXAMPLE — hotovo.\n";
        let report = fw.scan(input, ScanPolicy::Redact);
        assert!(report.allowed);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.stripped.len(), 1);
        assert_eq!(
            report.sanitized,
            "Poznamka pre <home>/dokumenty: kluc [REDACTED:aws_access_key] — hotovo.\n"
        );
    }

    #[test]
    fn findings_sorted_in_document_order_across_different_rules() {
        let fw = full_firewall();
        let input = "\
line1: 7kM9pQ2xW4vN8bF3cH6jR1tY5zA0eL9d
line2: DB_PASSWORD=super_secret_pw
line3: AKIAIOSFODNN7EXAMPLE
";
        let report = fw.scan(input, ScanPolicy::Strict);
        assert!(!report.allowed);
        let lines: Vec<usize> = report.findings.iter().map(|f| f.line).collect();
        let rules: Vec<&str> = report.findings.iter().map(|f| f.rule.as_str()).collect();
        assert_eq!(lines, vec![1, 2, 3]);
        assert_eq!(rules, vec!["high_entropy", "env_secret", "aws_access_key"]);
    }
}

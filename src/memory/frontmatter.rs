//! YAML frontmatter parsing, rendering, lossless field updates, link extraction, and text folding
//! for markdown memory notes.

use chrono::{DateTime, NaiveDate};
use std::collections::HashSet;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub kind: Option<String>,
    pub scope: Option<String>,
    pub projects: Vec<String>,
    pub tags: Vec<String>,
    pub topics: Vec<String>,
    pub agent: Option<String>,
    pub pinned: Option<bool>,
    pub status: Option<String>,
    pub supersedes: Vec<String>,
    pub origin_session: Option<String>,
    pub author: Option<String>,
    pub verified: Option<String>,
    pub confirmations: Option<u32>,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedDoc {
    pub meta: Meta,
    pub body: String,
    pub links: Vec<String>,
}

/// Parses optional leading YAML frontmatter (`---` ... `---`) and extracts markdown/wiki links.
pub fn parse(text: &str) -> ParsedDoc {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut meta = Meta::default();

    let body = if let Some((fm_raw, tail)) = split_frontmatter(text) {
        let lines: Vec<&str> = fm_raw.lines().collect();
        parse_yaml_lines(&lines, &mut meta);
        let after_close = strip_first_line(tail);
        after_close.trim_start_matches(['\r', '\n']).to_string()
    } else {
        text.to_string()
    };

    let links = extract_links(&body);
    ParsedDoc { meta, body, links }
}

/// Renders `Meta` and `body` as `---\n...\n---\n\n{body}`, omitting empty/None fields.
pub fn render(meta: &Meta, body: &str) -> String {
    let mut lines = Vec::new();
    push_opt(&mut lines, "id", &meta.id);
    push_opt(&mut lines, "name", &meta.name);
    push_opt(&mut lines, "description", &meta.description);
    push_opt(&mut lines, "kind", &meta.kind);
    push_opt(&mut lines, "scope", &meta.scope);
    push_list(&mut lines, "projects", &meta.projects);
    push_list(&mut lines, "tags", &meta.tags);
    push_list(&mut lines, "topics", &meta.topics);
    push_opt(&mut lines, "agent", &meta.agent);
    if let Some(pinned) = meta.pinned {
        lines.push(format!("pinned: {pinned}"));
    }
    push_opt(&mut lines, "status", &meta.status);
    push_list(&mut lines, "supersedes", &meta.supersedes);
    push_opt(&mut lines, "origin_session", &meta.origin_session);
    push_opt(&mut lines, "author", &meta.author);
    push_opt(&mut lines, "verified", &meta.verified);
    if let Some(confirmations) = meta.confirmations {
        lines.push(format!("confirmations: {confirmations}"));
    }
    push_opt(&mut lines, "created", &meta.created);
    push_opt(&mut lines, "modified", &meta.modified);
    push_opt(&mut lines, "expires_at", &meta.expires_at);

    if lines.is_empty() {
        format!("---\n---\n\n{body}")
    } else {
        format!("---\n{}\n---\n\n{body}", lines.join("\n"))
    }
}

/// Losslessly updates, inserts, or removes top-level scalar frontmatter keys while preserving
/// unknown keys, nested `metadata:` blocks, and the markdown body.
pub fn update_fields(text: &str, updates: &[(&str, Option<&str>)]) -> String {
    let (bom, rest) = if let Some(stripped) = text.strip_prefix('\u{feff}') {
        ("\u{feff}", stripped)
    } else {
        ("", text)
    };

    if let Some((fm_raw, tail)) = split_frontmatter(rest) {
        let eol = if rest.starts_with("---\r\n") { "\r\n" } else { "\n" };
        let mut fm_lines: Vec<String> = fm_raw.lines().map(str::to_string).collect();

        for &(key, val_opt) in updates {
            if let Some((start, end)) = find_top_level_key_span(&fm_lines, key) {
                match val_opt {
                    Some(val) => {
                        let line = format!("{key}: {}", format_update_value(key, val));
                        fm_lines.splice(start..end, [line]);
                    }
                    None => {
                        fm_lines.drain(start..end);
                    }
                }
            } else if let Some(val) = val_opt {
                fm_lines.push(format!("{key}: {}", format_update_value(key, val)));
            }
        }

        let mut out = String::from(bom);
        out.push_str("---");
        out.push_str(eol);
        if !fm_lines.is_empty() {
            out.push_str(&fm_lines.join(eol));
            out.push_str(eol);
        }
        out.push_str(tail);
        out
    } else {
        let mut entries: Vec<(String, String)> = Vec::new();
        for &(key, val_opt) in updates {
            if let Some(pos) = entries.iter().position(|(k, _)| k == key) {
                match val_opt {
                    Some(val) => entries[pos].1 = format_update_value(key, val),
                    None => {
                        entries.remove(pos);
                    }
                }
            } else if let Some(val) = val_opt {
                entries.push((key.to_string(), format_update_value(key, val)));
            }
        }

        if entries.is_empty() {
            return text.to_string();
        }

        let mut out = String::from(bom);
        out.push_str("---\n");
        for (k, v) in entries {
            out.push_str(&k);
            out.push_str(": ");
            out.push_str(&v);
            out.push('\n');
        }
        out.push_str("---\n\n");
        out.push_str(rest);
        out
    }
}

/// Lowercases and folds Slovak, Czech, and common Latin diacritics to ASCII for FTS5 matching.
pub fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        for lc in ch.to_lowercase() {
            // Skip Unicode combining diacritical marks (NFD inputs).
            if ('\u{0300}'..='\u{036f}').contains(&lc) {
                continue;
            }
            match lc {
                'á' | 'ä' | 'à' | 'â' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
                'č' | 'ç' | 'ć' | 'ĉ' | 'ċ' => out.push('c'),
                'ď' | 'đ' => out.push('d'),
                'é' | 'ě' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' => out.push('e'),
                'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => out.push('i'),
                'ĺ' | 'ľ' | 'ł' | 'ļ' | 'ŀ' => out.push('l'),
                'ň' | 'ñ' | 'ń' | 'ņ' => out.push('n'),
                'ó' | 'ô' | 'ö' | 'ò' | 'õ' | 'ø' | 'ō' | 'ŏ' | 'ő' => out.push('o'),
                'ŕ' | 'ř' | 'ŗ' => out.push('r'),
                'š' | 'ś' | 'ş' | 'ŝ' => out.push('s'),
                'ť' | 'ţ' | 'ŧ' => out.push('t'),
                'ú' | 'ů' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ű' | 'ų' => out.push('u'),
                'ý' | 'ÿ' | 'ŷ' => out.push('y'),
                'ž' | 'ź' | 'ż' => out.push('z'),
                'ß' => out.push_str("ss"),
                other => out.push(other),
            }
        }
    }
    out
}

/// Parses an RFC3339 timestamp or `YYYY-MM-DD` date into epoch milliseconds.
pub fn parse_timestamp_ms(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc().timestamp_millis());
    }
    None
}

// ---------- Frontmatter splitting & YAML parsing ----------

/// Returns `(frontmatter_inner, tail_starting_at_closing_dashes)` if `text` has leading `---` ... `---`.
fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let mut offset = 0usize;
    let mut first_line_end = None;
    for segment in text.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if offset == 0 {
            if line.trim() != "---" {
                return None;
            }
            first_line_end = Some(segment.len());
            offset += segment.len();
            continue;
        }
        if line.trim() == "---" {
            let start = first_line_end?;
            return Some((&text[start..offset], &text[offset..]));
        }
        offset += segment.len();
    }
    // Check last line without trailing newline.
    if let Some(start) = first_line_end
        && offset < text.len()
        && text[offset..].trim() == "---"
    {
        return Some((&text[start..offset], &text[offset..]));
    }
    None
}

fn strip_first_line(s: &str) -> &str {
    match s.find('\n') {
        Some(idx) => &s[idx + 1..],
        None => "",
    }
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

fn split_kv(trimmed: &str) -> Option<(&str, &str)> {
    let colon = trimmed.find(':')?;
    let key = trimmed[..colon].trim();
    if key.is_empty() {
        return None;
    }
    let after = &trimmed[colon + 1..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, after.trim()))
}

fn is_block_scalar_header(rest: &str) -> Option<bool> {
    let mut chars = rest.chars();
    let kind = chars.next()?;
    if kind != '>' && kind != '|' {
        return None;
    }
    let folded = kind == '>';
    let after = chars.as_str().trim_start_matches(['-', '+']);
    if after.is_empty() || after.starts_with('#') || after.starts_with([' ', '\t']) {
        Some(folded)
    } else {
        None
    }
}

fn parse_block_scalar(lines: &[&str], folded: bool) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| indent_of(l))
        .min()
        .unwrap_or(0);

    let stripped: Vec<&str> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                let drop = l.char_indices().nth(min_indent).map_or(l.len(), |(idx, _)| idx);
                l[drop..].trim_end()
            }
        })
        .collect();

    // Trim leading/trailing empty lines for clean metadata string fields.
    let first = stripped.iter().position(|l| !l.is_empty());
    let last = stripped.iter().rposition(|l| !l.is_empty());
    let (Some(a), Some(b)) = (first, last) else {
        return String::new();
    };
    let slice = &stripped[a..=b];

    if !folded {
        return slice.join("\n");
    }

    let mut paragraphs: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in slice {
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(line.trim());
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs.join("\n\n")
}

fn parse_yaml_lines(lines: &[&str], meta: &mut Meta) {
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = indent_of(line);
        if indent > 0 {
            i += 1;
            continue;
        }
        let Some((key, rest)) = split_kv(trimmed) else {
            i += 1;
            continue;
        };

        if let Some(folded) = is_block_scalar_header(rest) {
            let mut j = i + 1;
            while j < lines.len() && (lines[j].trim().is_empty() || indent_of(lines[j]) > indent) {
                j += 1;
            }
            let text = parse_block_scalar(&lines[i + 1..j], folded);
            if !text.is_empty() {
                assign_scalar(meta, key, &text);
            }
            i = j;
            continue;
        }

        if rest.is_empty() || rest.starts_with('#') {
            let next_non_blank = (i + 1..lines.len()).find(|&k| !lines[k].trim().is_empty());
            if let Some(k) = next_non_blank {
                let next_indent = indent_of(lines[k]);
                let next_trim = lines[k].trim_start();
                if next_indent >= indent && (next_trim.starts_with("- ") || next_trim == "-") {
                    let mut items = Vec::new();
                    let mut j = i + 1;
                    while j < lines.len() {
                        let lj = lines[j];
                        if lj.trim().is_empty() {
                            j += 1;
                            continue;
                        }
                        let li_indent = indent_of(lj);
                        let lt = lj.trim_start();
                        if li_indent >= indent && (lt.starts_with("- ") || lt == "-") {
                            let raw_item = lt.strip_prefix('-').unwrap_or("").trim();
                            if !raw_item.starts_with('#')
                                && let Some(val) = unquote_scalar(raw_item)
                            {
                                items.push(val);
                            }
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    assign_list(meta, key, items);
                    i = j;
                    continue;
                }
                if next_indent > indent {
                    let mut j = i + 1;
                    while j < lines.len() && (lines[j].trim().is_empty() || indent_of(lines[j]) > indent) {
                        j += 1;
                    }
                    if key == "metadata" {
                        parse_nested_metadata(&lines[i + 1..j], meta);
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        if rest.starts_with('[') {
            let items = parse_inline_list(rest);
            assign_list(meta, key, items);
            i += 1;
            continue;
        }

        if let Some(val) = unquote_scalar(rest) {
            if is_list_key(key) {
                assign_list(meta, key, vec![val]);
            } else {
                assign_scalar(meta, key, &val);
            }
        }
        i += 1;
    }
}

fn parse_nested_metadata(lines: &[&str], meta: &mut Meta) {
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = indent_of(lines[i]);
        let Some((key, rest)) = split_kv(trimmed) else {
            i += 1;
            continue;
        };

        let val_opt = if let Some(folded) = is_block_scalar_header(rest) {
            let mut j = i + 1;
            while j < lines.len() && (lines[j].trim().is_empty() || indent_of(lines[j]) > indent) {
                j += 1;
            }
            let text = parse_block_scalar(&lines[i + 1..j], folded);
            i = j;
            (!text.is_empty()).then_some(text)
        } else {
            i += 1;
            if rest.is_empty() || rest.starts_with('#') {
                None
            } else {
                unquote_scalar(rest)
            }
        };

        if let Some(val) = val_opt {
            match key {
                "originSessionId" | "origin_session" if meta.origin_session.is_none() => {
                    meta.origin_session = Some(val);
                }
                "modified" if meta.modified.is_none() => {
                    meta.modified = Some(val);
                }
                "created" if meta.created.is_none() => {
                    meta.created = Some(val);
                }
                _ => {}
            }
        }
    }
}

fn is_list_key(key: &str) -> bool {
    matches!(key, "projects" | "tags" | "supersedes" | "topics")
}

fn assign_scalar(meta: &mut Meta, key: &str, val: &str) {
    match key {
        "id" => meta.id = Some(val.to_string()),
        "name" => meta.name = Some(val.to_string()),
        "description" => meta.description = Some(val.to_string()),
        "kind" => meta.kind = Some(val.to_string()),
        "scope" => meta.scope = Some(val.to_string()),
        "agent" => meta.agent = Some(val.to_string()),
        "pinned" => {
            if val.eq_ignore_ascii_case("true") {
                meta.pinned = Some(true);
            } else if val.eq_ignore_ascii_case("false") {
                meta.pinned = Some(false);
            }
        }
        "status" => meta.status = Some(val.to_string()),
        "origin_session" | "originSessionId" => meta.origin_session = Some(val.to_string()),
        "author" => meta.author = Some(val.to_string()),
        "verified" => meta.verified = Some(val.to_string()),
        "confirmations" => {
            if let Ok(n) = val.trim().parse::<u32>() {
                meta.confirmations = Some(n);
            }
        }
        "created" => meta.created = Some(val.to_string()),
        "modified" => meta.modified = Some(val.to_string()),
        "expires_at" => meta.expires_at = Some(val.to_string()),
        _ => {}
    }
}

fn assign_list(meta: &mut Meta, key: &str, items: Vec<String>) {
    match key {
        "projects" => meta.projects = items,
        "tags" => meta.tags = items,
        "supersedes" => meta.supersedes = items,
        "topics" => meta.topics = items,
        _ => {}
    }
}

fn parse_inline_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[') else {
        return Vec::new();
    };

    // Find matching closing `]` outside quotes.
    let mut end_idx = None;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ']' => {
                    end_idx = Some(idx);
                    break;
                }
                _ => {}
            }
        }
    }

    let content = match end_idx {
        Some(idx) => &inner[..idx],
        None => inner.trim_end_matches(']'),
    };

    let mut out = Vec::new();
    let mut start = 0usize;
    in_double = false;
    in_single = false;
    escaped = false;
    for (idx, ch) in content.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ',' => {
                    if let Some(item) = unquote_scalar(&content[start..idx]) {
                        out.push(item);
                    }
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    if let Some(item) = unquote_scalar(&content[start..]) {
        out.push(item);
    }
    out
}

fn unquote_scalar(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s == "~" || s.eq_ignore_ascii_case("null") {
        return None;
    }

    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                return (!out.is_empty()).then_some(out);
            }
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => out.push(other),
                    None => break,
                }
            } else {
                out.push(ch);
            }
        }
        return (!out.is_empty()).then_some(out);
    }

    if let Some(rest) = s.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return (!out.is_empty()).then_some(out);
                }
            } else {
                out.push(ch);
            }
        }
        return (!out.is_empty()).then_some(out);
    }

    Some(s.to_string())
}

// ---------- YAML rendering & lossless updates ----------

fn needs_quoting(s: &str, in_list: bool) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return true;
    }
    if s.contains(": ") || s.ends_with(':') {
        return true;
    }
    if s.contains(['#', '"', '\'', '\\', '\n', '\r', '\t']) {
        return true;
    }
    if in_list && s.contains([',', '[', ']', '{', '}']) {
        return true;
    }
    if matches!(
        s.chars().next(),
        Some('-' | '?' | ':' | '[' | ']' | '{' | '}' | '#' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`' | ',' | '~')
    ) {
        return true;
    }
    matches!(
        s.to_ascii_lowercase().as_str(),
        "true" | "false" | "null" | "yes" | "no" | "on" | "off"
    )
}

fn quote_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn yaml_scalar(s: &str) -> String {
    if needs_quoting(s, false) {
        quote_double(s)
    } else {
        s.to_string()
    }
}

fn yaml_list_item(s: &str) -> String {
    if needs_quoting(s, true) {
        quote_double(s)
    } else {
        s.to_string()
    }
}

fn push_opt(lines: &mut Vec<String>, key: &str, val: &Option<String>) {
    if let Some(v) = val.as_deref()
        && !v.is_empty()
    {
        lines.push(format!("{key}: {}", yaml_scalar(v)));
    }
}

fn push_list(lines: &mut Vec<String>, key: &str, items: &[String]) {
    let rendered: Vec<String> = items.iter().filter(|s| !s.is_empty()).map(|s| yaml_list_item(s)).collect();
    if !rendered.is_empty() {
        lines.push(format!("{key}: [{}]", rendered.join(", ")));
    }
}

fn format_update_value(key: &str, val: &str) -> String {
    if key == "pinned" && (val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("false")) {
        val.to_ascii_lowercase()
    } else if key == "confirmations"
        && let Ok(n) = val.trim().parse::<u32>()
    {
        n.to_string()
    } else {
        yaml_scalar(val)
    }
}

fn find_top_level_key_span(lines: &[String], target: &str) -> Option<(usize, usize)> {
    for (i, line) in lines.iter().enumerate() {
        if indent_of(line) > 0 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = split_kv(trimmed) else {
            continue;
        };
        if key != target {
            continue;
        }
        let is_multiline = rest.is_empty() || rest.starts_with('#') || is_block_scalar_header(rest).is_some();
        let mut end = i + 1;
        if is_multiline {
            let allow_zero_indent_list = rest.is_empty() || rest.starts_with('#');
            let mut scan = end;
            while scan < lines.len() {
                let l = &lines[scan];
                if l.trim().is_empty() {
                    scan += 1;
                    continue;
                }
                let ind = indent_of(l);
                let t = l.trim_start();
                if ind > 0 || (allow_zero_indent_list && (t.starts_with("- ") || t == "-")) {
                    scan += 1;
                    end = scan;
                } else {
                    break;
                }
            }
        }
        return Some((i, end));
    }
    None
}

// ---------- Link extraction ----------

fn extract_links(body: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    let mut in_fence: Option<(char, usize)> = None;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((fc, min_len)) = in_fence {
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= min_len && trimmed[count..].trim().is_empty() {
                in_fence = None;
            }
            continue;
        }

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.chars().next().unwrap();
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            let rest = &trimmed[count..];
            if fc != '`' || !rest.contains('`') {
                in_fence = Some((fc, count));
                continue;
            }
        }

        scan_line_links(line, &mut links, &mut seen);
    }

    links
}

fn scan_line_links(line: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let n = bytes.len();

    while i < n {
        // Skip inline code spans if closed on the same line.
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_closing_ticks(&bytes[i + tick_len..], tick_len) {
                i = i + tick_len + close + tick_len;
                continue;
            }
            i += tick_len;
            continue;
        }

        // Skip image embeds `![[...]]` and images `![...](...)`.
        if bytes[i] == b'!' && i + 1 < n && bytes[i + 1] == b'[' {
            i += 2;
            continue;
        }

        // Obsidian wikilinks: `[[target]]`, `[[target|alias]]`, `[[dir/target#heading]]`.
        if line[i..].starts_with("[[") {
            if let Some(rel_end) = line[i + 2..].find("]]") {
                let inner = &line[i + 2..i + 2 + rel_end];
                if !inner.contains("[[") {
                    let target = inner
                        .split('|')
                        .next()
                        .unwrap_or("")
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim();
                    push_unique(out, seen, target);
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
            i += 2;
            continue;
        }

        // Markdown link: `[label](dest)`.
        if bytes[i] == b'[' {
            if let Some((label_end, dest_raw, after_paren)) = parse_md_link(line, i) {
                if let Some(target) = normalize_md_link_dest(dest_raw) {
                    push_unique(out, seen, target);
                }
                let _ = label_end;
                i = after_paren;
                continue;
            }
            i += 1;
            continue;
        }

        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }
}

fn find_closing_ticks(haystack: &[u8], tick_len: usize) -> Option<usize> {
    let mut i = 0;
    while i < haystack.len() {
        if haystack[i] == b'`' {
            let run = haystack[i..].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn parse_md_link(line: &str, open_bracket: usize) -> Option<(usize, &str, usize)> {
    let bytes = line.as_bytes();
    let mut j = open_bracket + 1;
    let mut escaped = false;
    while j < bytes.len() {
        if escaped {
            escaped = false;
            j += 1;
            continue;
        }
        match bytes[j] {
            b'\\' => escaped = true,
            b'[' => return None,
            b']' => break,
            _ => {}
        }
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b']' {
        return None;
    }
    if j + 1 >= bytes.len() || bytes[j + 1] != b'(' {
        return None;
    }
    let dest_start = j + 2;
    let mut k = dest_start;
    let mut depth = 1usize;
    escaped = false;
    while k < bytes.len() {
        if escaped {
            escaped = false;
            k += 1;
            continue;
        }
        match bytes[k] {
            b'\\' => escaped = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((j, &line[dest_start..k], k + 1));
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

fn normalize_md_link_dest(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = if let Some(inner) = trimmed.strip_prefix('<') {
        inner.split('>').next()?.trim()
    } else {
        trimmed.split_whitespace().next()?
    };

    if url.starts_with('#') {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    for scheme in ["http://", "https://", "file://", "mailto:", "ftp://", "data:", "tel:"] {
        if lower.starts_with(scheme) {
            return None;
        }
    }

    let path = url.split('#').next().unwrap_or("").trim();
    if path.is_empty() || path.ends_with('/') {
        return None;
    }
    Some(path)
}

fn push_unique(out: &mut Vec<String>, seen: &mut HashSet<String>, target: &str) {
    if !target.is_empty() && seen.insert(target.to_string()) {
        out.push(target.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_existing_metadata_style_frontmatter() {
        let doc = parse(
            "---\nname: frag-overview\ndescription: >\n  Core session hub\n  architecture notes\nmetadata:\n  type: project\n  originSessionId: 55911d822ad0\n  modified: 2026-12-01T10:00:00Z\n---\n\n# Overview\nBody text.\n",
        );
        assert_eq!(doc.meta.name.as_deref(), Some("frag-overview"));
        assert_eq!(doc.meta.description.as_deref(), Some("Core session hub architecture notes"));
        assert_eq!(doc.meta.origin_session.as_deref(), Some("55911d822ad0"));
        assert_eq!(doc.meta.modified.as_deref(), Some("2026-12-01T10:00:00Z"));
        assert_eq!(doc.meta.kind, None);
        assert_eq!(doc.meta.scope, None);
        assert_eq!(doc.body, "# Overview\nBody text.\n");
    }

    #[test]
    fn top_level_fields_override_nested_metadata() {
        let doc = parse(
            "---\norigin_session: top-sess\nmodified: 2026-12-04\nmetadata:\n  originSessionId: nested-sess\n  modified: 2026-11-01\n---\n\nHi\n",
        );
        assert_eq!(doc.meta.origin_session.as_deref(), Some("top-sess"));
        assert_eq!(doc.meta.modified.as_deref(), Some("2026-12-04"));
    }

    #[test]
    fn parse_plain_markdown_without_frontmatter() {
        let raw = "# Just a heading\n\nSome paragraph without frontmatter.\n";
        let doc = parse(raw);
        assert_eq!(doc.meta, Meta::default());
        assert_eq!(doc.body, raw);
        assert!(doc.links.is_empty());
    }

    #[test]
    fn parse_unclosed_dashes_as_plain_markdown() {
        let raw = "---\nNot frontmatter, just a horizontal rule.\n";
        let doc = parse(raw);
        assert_eq!(doc.meta, Meta::default());
        assert_eq!(doc.body, raw);
    }

    #[test]
    fn parse_lists_quotes_and_literal_blocks() {
        let raw = "---\nid: mem_1\nname: \"quoted: #1\"\ndescription: |\n  line one\n  line two\nprojects: [frag, \"my, proj\"]\ntags:\n  - rust\n  - 'tui''s'\npinned: true\nstatus: active\n---\n\nBody\n";
        let doc = parse(raw);
        assert_eq!(doc.meta.id.as_deref(), Some("mem_1"));
        assert_eq!(doc.meta.name.as_deref(), Some("quoted: #1"));
        assert_eq!(doc.meta.description.as_deref(), Some("line one\nline two"));
        assert_eq!(doc.meta.projects, vec!["frag", "my, proj"]);
        assert_eq!(doc.meta.tags, vec!["rust", "tui's"]);
        assert_eq!(doc.meta.pinned, Some(true));
        assert_eq!(doc.meta.status.as_deref(), Some("active"));
    }

    #[test]
    fn extract_wikilinks_and_relative_md_links_ignoring_fences_and_urls() {
        let body = "\
See [[alpha]] and [[beta|Beta Alias]] and [[dir/gamma#Section]].
Duplicate [[alpha]] and [[dir/gamma#Other]] should deduplicate.
Heading only [[#local]] is skipped.
Relative [guide](docs/guide.md) and [sec](notes.md#heading) and [dup](docs/guide.md).
Ignore [web](https://example.com), [http](http://a.test), [file](file:///etc/hosts), [mail](mailto:a@b.c), [anchor](#top).
Ignore ![embed](img.png) and ![[pic.png]].
Ignore inline `[[inline_skip]]` and `[x](inline.md)`.

```markdown
[[fenced_wiki]]
[fenced_md](secret/note.md)
```

~~~
[[tilde_fenced]]
~~~

After fence: [[after]].
";
        let doc = parse(body);
        assert_eq!(
            doc.links,
            vec![
                "alpha",
                "beta",
                "dir/gamma",
                "docs/guide.md",
                "notes.md",
                "after",
            ]
        );
    }

    #[test]
    fn ignores_directory_markdown_links() {
        let body = "See [old](archive/codex/), [dir](sub/#top), [root](/), and [note](docs/guide.md).\n";
        let doc = parse(body);
        assert_eq!(doc.links, vec!["docs/guide.md"]);
    }

    #[test]
    fn render_round_trip_with_special_chars() {
        let meta = Meta {
            id: Some("m1".into()),
            name: Some("Note: #1 \"test\"".into()),
            description: Some("- leading dash".into()),
            kind: Some("gotcha".into()),
            scope: Some("project:frag".into()),
            projects: vec!["frag".into(), "other, app".into()],
            tags: vec!["sqlite".into(), "fts5".into()],
            agent: Some("claude".into()),
            pinned: Some(true),
            status: Some("active".into()),
            supersedes: vec!["m0".into()],
            origin_session: Some("sess-42".into()),
            created: Some("2026-12-04T19:25:48Z".into()),
            modified: Some("2026-12-04".into()),
            expires_at: None,
            ..Default::default()
        };
        let body = "Body with [[link]].\n";
        let rendered = render(&meta, body);
        assert!(!rendered.contains("expires_at:"));
        assert!(!rendered.contains("topics:"));
        assert!(!rendered.contains("author:"));
        assert!(!rendered.contains("verified:"));
        assert!(!rendered.contains("confirmations:"));
        let reparsed = parse(&rendered);
        assert_eq!(reparsed.meta, meta);
        assert_eq!(reparsed.body, body);
        assert_eq!(reparsed.links, vec!["link"]);
    }

    #[test]
    fn workspace_fields_round_trip() {
        let meta = Meta {
            id: Some("ws_1".into()),
            name: Some("Shared workspace note".into()),
            topics: vec!["rust".into(), "team, sync".into()],
            author: Some("filip".into()),
            verified: Some("2026-12-08T21:00:00Z".into()),
            confirmations: Some(3),
            ..Default::default()
        };
        let body = "Shared knowledge.\n";
        let rendered = render(&meta, body);
        assert!(rendered.contains("topics: [rust, \"team, sync\"]\n"));
        assert!(rendered.contains("author: filip\n"));
        assert!(rendered.contains("verified: 2026-12-08T21:00:00Z\n"));
        assert!(rendered.contains("confirmations: 3\n"));
        let reparsed = parse(&rendered);
        assert_eq!(reparsed.meta, meta);
        assert_eq!(reparsed.body, body);

        // Bulleted topics and partial updates also work cleanly.
        let bullet_doc = parse("---\ntopics:\n  - sqlite\n  - workspaces\nconfirmations: 2\n---\n\nText\n");
        assert_eq!(bullet_doc.meta.topics, vec!["sqlite", "workspaces"]);
        assert_eq!(bullet_doc.meta.confirmations, Some(2));
    }

    #[test]
    fn update_fields_preserves_unknown_keys_nested_metadata_and_body() {
        let raw = "---\nname: keep-me\ncustom_key: hello\nmetadata:\n  type: project\n  originSessionId: abc-123\n  modified: 2026-01-01\ntags:\n  - a\n  - b\npinned: false\n---\n\n# Body\nExact   spacing\n";
        let updated = update_fields(
            raw,
            &[
                ("pinned", Some("true")),
                ("status", Some("archived")),
                ("custom_key", None),
                ("note", Some("why: #1")),
            ],
        );
        assert!(updated.contains("name: keep-me\n"));
        assert!(!updated.contains("custom_key:"));
        assert!(updated.contains("metadata:\n  type: project\n  originSessionId: abc-123\n  modified: 2026-01-01\n"));
        assert!(updated.contains("tags:\n  - a\n  - b\n"));
        assert!(updated.contains("pinned: true\n"));
        assert!(updated.contains("status: archived\n"));
        assert!(updated.contains("note: \"why: #1\"\n"));
        assert!(updated.ends_with("\n\n# Body\nExact   spacing\n"));

        let parsed = parse(&updated);
        assert_eq!(parsed.meta.pinned, Some(true));
        assert_eq!(parsed.meta.status.as_deref(), Some("archived"));
        assert_eq!(parsed.meta.origin_session.as_deref(), Some("abc-123"));
        assert_eq!(parsed.meta.tags, vec!["a", "b"]);
    }

    #[test]
    fn update_fields_prepends_frontmatter_when_missing() {
        let raw = "# Plain note\nContent.\n";
        let updated = update_fields(raw, &[("pinned", Some("true")), ("missing", None)]);
        assert_eq!(updated, "---\npinned: true\n---\n\n# Plain note\nContent.\n");
        let parsed = parse(&updated);
        assert_eq!(parsed.meta.pinned, Some(true));
        assert_eq!(parsed.body, raw);
    }

    #[test]
    fn fold_text_slovak_czech_and_latin() {
        assert_eq!(
            fold_text("Príliš žluťoučký kůň úpěl ďábelské ódy"),
            "prilis zlutoucky kun upel dabelske ody"
        );
        assert_eq!(
            fold_text("Čučoriedkový ľadový šafrán ťahal rýľ ňufákom ôsmykrát ĺ"),
            "cucoriedkovy ladovy safran tahal ryl nufakom osmykrat l"
        );
        assert_eq!(fold_text("ÄÖÜß ÅØÑÇĆŹŻŁ"), "aouss aoncczzl");
        // NFD decomposed form: a + combining acute
        assert_eq!(fold_text("ka\u{0301}va"), "kava");
    }

    #[test]
    fn parse_timestamp_ms_variants() {
        let rfc = parse_timestamp_ms("2026-12-04T19:25:48Z").unwrap();
        assert_eq!(rfc, 1_796_412_348_000);
        let date = parse_timestamp_ms("2026-12-04").unwrap();
        assert_eq!(date, 1_796_342_400_000);
        assert_eq!(parse_timestamp_ms("not-a-date"), None);
        assert_eq!(parse_timestamp_ms(""), None);
    }
}

//! Lightweight terminal Markdown renderer for the crew window.
//! Uses only the 16-color styles from `theme` and wraps cleanly to any width.

use super::{code::{self, Lang}, theme, ui::{head_fit, wrap_line}};
use ratatui::{style::{Modifier, Style}, text::{Line, Span}};

/// Renders inline Markdown (`code`, **bold**, *italic*, [label](url)) into styled spans.
pub(super) fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let flush = |plain: &mut String, out: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            out.push(Span::styled(std::mem::take(plain), base));
        }
    };
    while i < bytes.len() {
        let rest = &text[i..];
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end) = rest[1..].find('`')
            && end > 0
        {
            flush(&mut plain, &mut out);
            out.push(Span::styled(rest[1..1 + end].to_owned(), base.patch(theme::accent())));
            i += end + 2;
            continue;
        }
        // Link: [label](target)
        if bytes[i] == b'['
            && let Some((label, consumed)) = parse_link(rest)
        {
            flush(&mut plain, &mut out);
            let style = base.patch(theme::accent());
            out.extend(inline(label, style));
            i += consumed;
            continue;
        }
        // Bold: **...**
        if rest.starts_with("**")
            && let Some(end) = find_delim(&rest[2..], "**")
            && end > 0
        {
            flush(&mut plain, &mut out);
            out.extend(inline(&rest[2..2 + end], base.add_modifier(Modifier::BOLD)));
            i += end + 4;
            continue;
        }
        // Italic: *...* (non-space inner edges) or _..._ (word-bounded so snake_case stays intact)
        if (bytes[i] == b'*' || bytes[i] == b'_') && !rest.starts_with("**") && !rest.starts_with("__") {
            let delim = bytes[i];
            let prev_ok = delim == b'*' || i == 0 || !text[..i].chars().next_back().is_some_and(char::is_alphanumeric);
            if prev_ok
                && let Some(end) = find_italic(&rest[1..], delim as char)
                && end > 0
            {
                let after = i + 1 + end + 1;
                let next_ok = delim == b'*' || after >= bytes.len() || !text[after..].chars().next().is_some_and(char::is_alphanumeric);
                if next_ok {
                    flush(&mut plain, &mut out);
                    out.extend(inline(&rest[1..1 + end], base.add_modifier(Modifier::ITALIC)));
                    i = after;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut plain, &mut out);
    if out.is_empty() {
        out.push(Span::styled(String::new(), base));
    }
    out
}

fn parse_link(rest: &str) -> Option<(&str, usize)> {
    let close_bracket = rest[1..].find(']')?;
    let label = &rest[1..1 + close_bracket];
    if label.is_empty() || label.contains('\n') { return None; }
    let after = &rest[2 + close_bracket..];
    if !after.starts_with('(') { return None; }
    let mut depth = 0usize;
    for (idx, ch) in after.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let target = &after[1..idx];
                    if target.is_empty() || target.contains('\n') { return None; }
                    return Some((label, 2 + close_bracket + idx + 1));
                }
            }
            '\n' => return None,
            _ => {}
        }
    }
    None
}

fn find_delim(rest: &str, delim: &str) -> Option<usize> {
    let mut pos = 0;
    while let Some(found) = rest[pos..].find(delim) {
        let idx = pos + found;
        let inner = &rest[..idx];
        if !inner.is_empty() && !inner.starts_with(char::is_whitespace) && !inner.ends_with(char::is_whitespace) {
            return Some(idx);
        }
        pos = idx + delim.len();
    }
    None
}

fn find_italic(rest: &str, delim: char) -> Option<usize> {
    if rest.starts_with(char::is_whitespace) { return None; }
    for (idx, ch) in rest.char_indices() {
        if ch == delim {
            let inner = &rest[..idx];
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return Some(idx);
            }
        }
    }
    None
}

/// Renders a Markdown block into wrapped ratatui lines prefixed with `indent`.
pub(super) fn render(text: &str, indent: &str, width: usize, base: Style) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let (mut code, mut lang) = (String::new(), Lang::Plain);
    let block = |lines: &mut Vec<Line<'static>>, code: &mut String, lang| {
        if !code.is_empty() { lines.extend(code::rows(&std::mem::take(code), lang, &format!("{indent}│ "), width)); }
    };

    for raw in text.lines() {
        let trimmed = raw.trim();
        if let Some((ch, len, name)) = fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = len;
                lang = Lang::of(name.split_whitespace().next().unwrap_or(""));
                if !name.is_empty() { lines.push(Line::styled(head_fit(&format!("{indent}{name}"), width), theme::dim())); }
                continue;
            } else if ch == fence_char && len >= fence_len && name.is_empty() {
                in_fence = false;
                block(&mut lines, &mut code, lang);
                continue;
            }
        }

        if in_fence {
            code.push_str(raw);
            code.push('\n');
            continue;
        }

        if trimmed.is_empty() {
            lines.push(Line::raw(""));
            continue;
        }

        if is_hr(trimmed) {
            let indent_w = Span::raw(indent).width().min(width.saturating_sub(1));
            let rule_w = width.saturating_sub(indent_w).clamp(1, 40);
            lines.push(Line::from(vec![
                Span::styled(head_fit(indent, indent_w), base),
                Span::styled("─".repeat(rule_w), theme::line()),
            ]));
            continue;
        }

        if let Some((level, heading)) = parse_heading(trimmed) {
            let style = if level <= 2 {
                base.patch(theme::accent()).add_modifier(Modifier::BOLD)
            } else {
                base.add_modifier(Modifier::BOLD)
            };
            push_prefixed(&mut lines, inline(heading, style), indent, indent, style, width);
            continue;
        }

        if let Some(quoted) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
            let bar = format!("{indent}│ ");
            let style = base.add_modifier(Modifier::ITALIC);
            push_prefixed(&mut lines, inline(quoted.trim_start(), style), &bar, &bar, theme::dim(), width);
            continue;
        }

        if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2 {
            let cells: Vec<&str> = trimmed[1..trimmed.len() - 1].split('|').map(str::trim).collect();
            if cells.iter().all(|cell| !cell.is_empty() && cell.chars().all(|c| matches!(c, '-' | ':' | ' '))) {
                let indent_w = Span::raw(indent).width().min(width.saturating_sub(1));
                let rule_w = width.saturating_sub(indent_w).clamp(1, 40);
                lines.push(Line::from(vec![
                    Span::styled(head_fit(indent, indent_w), base),
                    Span::styled("─".repeat(rule_w), theme::line()),
                ]));
                continue;
            }
            let mut spans = Vec::new();
            for (idx, cell) in cells.iter().enumerate() {
                if idx > 0 { spans.push(Span::styled(" │ ", theme::dim())); }
                spans.extend(inline(cell, base));
            }
            push_prefixed(&mut lines, spans, indent, indent, base, width);
            continue;
        }

        let leading = raw.bytes().take_while(|b| *b == b' ').count().min(8);
        let nest = " ".repeat(leading);
        let after = &raw[leading..];
        if let Some(item) = after.strip_prefix("- ").or_else(|| after.strip_prefix("* ")).or_else(|| after.strip_prefix("+ ")) {
            let first = format!("{indent}{nest}• ");
            let cont = format!("{indent}{nest}  ");
            push_prefixed(&mut lines, inline(item, base), &first, &cont, theme::dim(), width);
            continue;
        }
        if let Some((num, item)) = parse_ordered_item(after) {
            let first = format!("{indent}{nest}{num} ");
            let cont = format!("{indent}{nest}{}", " ".repeat(num.len() + 1));
            push_prefixed(&mut lines, inline(item, base), &first, &cont, theme::dim(), width);
            continue;
        }

        push_prefixed(&mut lines, inline(raw.trim_end(), base), indent, indent, base, width);
    }

    block(&mut lines, &mut code, lang);
    if lines.is_empty() {
        lines.push(Line::raw(head_fit(indent, width)));
    }
    lines
}

fn push_prefixed(
    out: &mut Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    width: usize,
) {
    let max_prefix = width.saturating_sub(1);
    let first_w = Span::raw(first_prefix).width().min(max_prefix);
    let cont_w = Span::raw(cont_prefix).width().min(max_prefix);
    let body_w = width.saturating_sub(first_w.max(cont_w)).max(1);
    let wrapped = wrap_line(&Line::from(spans), body_w);
    for (idx, line) in wrapped.into_iter().enumerate() {
        let prefix = if idx == 0 { head_fit(first_prefix, first_w) } else { head_fit(cont_prefix, cont_w) };
        let mut row = Vec::with_capacity(line.spans.len() + 1);
        if !prefix.is_empty() {
            row.push(Span::styled(prefix, prefix_style));
        }
        row.extend(line.spans);
        out.push(Line::from(row));
    }
}

fn fence_marker(trimmed: &str) -> Option<(char, usize, &str)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' { return None; }
    let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    if len < 3 { return None; }
    let rest = trimmed[len..].trim();
    if ch == '`' && rest.contains('`') { return None; }
    Some((ch, len, rest))
}

fn is_hr(trimmed: &str) -> bool {
    let mut ch = None;
    let mut count = 0usize;
    for c in trimmed.chars() {
        if c == ' ' { continue; }
        if !matches!(c, '-' | '*' | '_') { return false; }
        if *ch.get_or_insert(c) != c { return false; }
        count += 1;
    }
    count >= 3
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) { return None; }
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    let rest = rest.trim();
    (!rest.is_empty()).then_some((hashes, rest))
}

fn parse_ordered_item(after: &str) -> Option<(&str, &str)> {
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=4).contains(&digits) { return None; }
    let rest = &after[digits..];
    if !(rest.starts_with(". ") || rest.starts_with(") ")) { return None; }
    Some((&after[..digits + 1], &rest[2..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_text(lines: &[Line<'_>]) -> String {
        lines.iter().map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn renders_headings_inline_lists_code_and_preserves_snake_case() {
        let md = "# Plan\n\nCheck **bold**, *italics*, `foo_bar` and snake_case_name in [guide](file:///tmp/g.md).\n\n- First item\n  - Nested\n1. Step one\n\n```sh\necho **raw**\n```\n";
        let lines = render(md, "  ", 80, theme::plain());
        let text = plain_text(&lines);
        assert!(text.contains("  Plan"), "{text}");
        assert!(!text.contains("# Plan"), "{text}");
        assert!(text.contains("Check bold, italics, foo_bar and snake_case_name in guide."), "{text}");
        assert!(!text.contains("file:///tmp/g.md"), "{text}");
        assert!(text.contains("  • First item"), "{text}");
        assert!(text.contains("    • Nested"), "{text}");
        assert!(text.contains("  1. Step one"), "{text}");
        assert!(text.contains("  sh\n  │ echo **raw**"), "{text}");
        assert!(!text.contains("```"), "{text}");
        // Verify heading is bold and inline bold has BOLD modifier.
        assert!(lines[0].spans.iter().any(|s| s.content.contains("Plan") && s.style.add_modifier.contains(Modifier::BOLD)));
        assert!(lines[2].spans.iter().any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD)));
        assert!(lines[2].spans.iter().any(|s| s.content == "italics" && s.style.add_modifier.contains(Modifier::ITALIC)));
    }
}

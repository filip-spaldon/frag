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

    let mut rest = text.lines().peekable();
    while let Some(raw) = rest.next() {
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

        if let Some(first) = table_row(trimmed) {
            let mut rows = vec![first];
            while let Some(row) = rest.peek().and_then(|next| table_row(next.trim())) {
                rows.push(row);
                rest.next();
            }
            table(&mut lines, rows, indent, width, base);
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

/// The cells of a line of a table.
fn table_row(trimmed: &str) -> Option<Vec<String>> {
    let inner = trimmed.strip_prefix('|')?.strip_suffix('|')?;
    let mut cells = vec![String::new()];
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.next_if_eq(&'|').is_some() => cells.last_mut()?.push('|'),
            '|' => cells.push(String::new()),
            _ => cells.last_mut()?.push(c),
        }
    }
    for cell in &mut cells { *cell = cell.trim().to_owned(); }
    Some(cells)
}

/// Draws a table with its columns below each other. One that is too wide breaks the text of its widest columns; where not even that
/// leaves room, each row stands as a list of `heading: text`.
fn table(out: &mut Vec<Line<'static>>, mut rows: Vec<Vec<String>>, indent: &str, width: usize, base: Style) {
    /// A column is not made narrower than this.
    const LEAST: usize = 8;
    let rules = |row: &Vec<String>| row.iter().all(|cell| cell.contains('-') && cell.chars().all(|c| matches!(c, '-' | ':')));
    let right: Vec<bool> = rows.iter().find(|row| rules(row)).map(|row| row.iter().map(|cell| cell.ends_with(':') && !cell.starts_with(':')).collect()).unwrap_or_default();
    let headed = rows.get(1).is_some_and(rules);
    rows.retain(|row| !rules(row));
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let style = |n: usize| if headed && n == 0 { base.add_modifier(Modifier::BOLD) } else { base };
    let cells: Vec<Vec<Line<'static>>> = rows.iter().enumerate()
        .map(|(n, row)| (0..count).map(|at| Line::from(inline(row.get(at).map_or("", String::as_str), style(n)))).collect()).collect();
    let natural: Vec<usize> = (0..count).map(|at| cells.iter().map(|row| row[at].width()).max().unwrap_or(0).max(1)).collect();
    let indent_w = Span::raw(indent).width().min(width.saturating_sub(1));
    let room = (width - indent_w).saturating_sub(3 * count.saturating_sub(1));
    if natural.iter().map(|w| (*w).min(LEAST)).sum::<usize>() > room {
        let heads = if headed { cells.first() } else { None };
        for (n, row) in cells.iter().enumerate().skip(usize::from(headed && cells.len() > 1)) {
            if n > 1 { out.push(Line::raw("")); }
            for (at, cell) in row.iter().enumerate().filter(|(_, cell)| cell.width() > 0) {
                let mut spans = Vec::new();
                if n > 0 && let Some(head) = heads.map(|heads| &heads[at]).filter(|head| head.width() > 0) {
                    spans.extend(head.spans.iter().cloned());
                    spans.push(Span::styled(": ", base));
                }
                spans.extend(cell.spans.iter().cloned());
                push_prefixed(out, spans, indent, indent, base, width);
            }
        }
        return;
    }
    let mut widths = natural;
    let mut over = widths.iter().sum::<usize>().saturating_sub(room);
    while over > 0 && let Some(widest) = widths.iter_mut().max() {
        *widest -= 1;
        over -= 1;
    }
    let start = Span::styled(head_fit(indent, indent_w), base);
    for (n, row) in cells.iter().enumerate() {
        let parts: Vec<Vec<Line<'static>>> = row.iter().zip(&widths).map(|(cell, w)| wrap_line(cell, *w)).collect();
        for line in 0..parts.iter().map(Vec::len).max().unwrap_or(0) {
            let mut spans = vec![start.clone()];
            for (at, part) in parts.iter().enumerate() {
                if at > 0 { spans.push(Span::styled(" │ ", theme::line())); }
                let text = part.get(line).cloned().unwrap_or_default();
                let gap = Span::styled(" ".repeat(widths[at].saturating_sub(text.width())), base);
                let end = at + 1 == count;
                match right.get(at) {
                    Some(true) => { spans.push(gap); spans.extend(text.spans); }
                    _ => { spans.extend(text.spans); if !end { spans.push(gap); } }
                }
            }
            out.push(Line::from(spans));
        }
        if headed && n == 0 {
            let rule = widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("─┼─");
            out.push(Line::from(vec![start.clone(), Span::styled(rule, theme::line())]));
        }
    }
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

    #[test]
    fn the_columns_of_a_table_stand_below_each_other() {
        let md = "Before\n| Feature | Nase PR | Od |\n|---|:---:|---:|\n| Poradie **stlpcov** | #407, #587, #779 | 0.6.0 |\n| `a\\|b` 表 | #1 | 10 |\n| kratky |\nAfter";
        let show = |width| {
            let lines = render(md, "  ", width, theme::plain());
            assert!(lines.iter().all(|line| line.width() <= width), "{width}\n{}", plain_text(&lines));
            plain_text(&lines).lines().map(str::trim_end).collect::<Vec<_>>().join("\n")
        };
        assert_eq!(show(80), "  Before
  Feature         │ Nase PR          │    Od
  ────────────────┼──────────────────┼──────
  Poradie stlpcov │ #407, #587, #779 │ 0.6.0
  a|b 表          │ #1               │    10
  kratky          │                  │
  After");
        // Too wide: the widest columns break, and what belongs together stays in its column.
        assert_eq!(show(34), "  Before
  Feature     │ Nase PR    │    Od
  ────────────┼────────────┼──────
  Poradie     │ #407,      │ 0.6.0
  stlpcov     │ #587, #779 │
  a|b 表      │ #1         │    10
  kratky      │            │
  After");
        // No room for columns: a list.
        assert_eq!(show(24), "  Before
  Feature: Poradie
  stlpcov
  Nase PR: #407, #587,
  #779
  Od: 0.6.0

  Feature: a|b 表
  Nase PR: #1
  Od: 10

  Feature: kratky
  After");
        for width in 4..60 { show(width); }
        // One that is still being written, rows without a heading, and only a rule.
        for (md, shown) in [("| a | bb |", "a │ bb"), ("| a | b |\n| ccc | d |", "a   │ b\nccc │ d"), ("|---|---|", ""), ("||", "")] {
            assert_eq!(plain_text(&render(md, "", 40, theme::plain())), shown, "{md}");
        }
    }
}

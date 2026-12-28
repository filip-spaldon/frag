//! Code in rows: with line numbers, and colors from a small reader of common languages. The colors only help to
//! read; the text is always whole and as it is.

use super::theme::{self, Code, dim};
use super::ui::wrap_line;
use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lang { Shell, Script, Python, Rust, Blood, Lua, Sql, Data, Style, Markup, Plain }

/// Below this width numbers would take too much of the row.
const NUMBERS: usize = 40;

impl Lang {
    /// By the word after a fence, a file's ending or a program's name.
    pub fn of(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "sh" | "bash" | "zsh" | "fish" | "shell" | "console" => Self::Shell,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "javascript" | "typescript" | "node" | "bun" | "deno" | "java" | "go" | "c" | "h"
                | "cpp" | "hpp" | "cc" | "cs" | "kt" | "swift" | "php" | "qml" => Self::Script,
            "py" | "python" | "python3" => Self::Python,
            "rs" | "rust" => Self::Rust,
            "blood" => Self::Blood,
            "lua" => Self::Lua,
            "sql" | "sqlite3" | "psql" => Self::Sql,
            "json" | "jsonc" | "jsonl" | "toml" | "yaml" | "yml" | "ini" | "conf" | "env" | "service" => Self::Data,
            "css" | "scss" => Self::Style,
            "html" | "htm" | "xml" | "svg" | "vue" => Self::Markup,
            _ => Self::Plain,
        }
    }

    pub fn of_path(path: &std::path::Path) -> Self {
        path.extension().and_then(|end| end.to_str()).map_or(Self::Plain, Self::of)
    }

    fn comments(self) -> &'static [&'static str] {
        match self {
            Self::Shell | Self::Python => &["#"],
            Self::Data => &["#", "//", ";"],
            Self::Script | Self::Rust | Self::Blood => &["//"],
            Self::Lua | Self::Sql => &["--"],
            Self::Style | Self::Markup | Self::Plain => &[],
        }
    }

    /// Start and end of what goes over several lines, and what it is.
    fn blocks(self) -> &'static [(&'static str, &'static str, Code)] {
        match self {
            Self::Script => &[("/*", "*/", Code::Comment), ("`", "`", Code::Text)],
            Self::Rust | Self::Style | Self::Sql => &[("/*", "*/", Code::Comment)],
            Self::Python => &[("\"\"\"", "\"\"\"", Code::Text), ("'''", "'''", Code::Text)],
            Self::Lua => &[("--[[", "]]", Code::Comment), ("[[", "]]", Code::Text)],
            Self::Data | Self::Blood => &[("\"\"\"", "\"\"\"", Code::Text)],
            Self::Markup => &[("<!--", "-->", Code::Comment)],
            Self::Shell | Self::Plain => &[],
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Shell => " if then else elif fi for while until do done case esac in function return local export set unset exit break continue ",
            Self::Script => " abstract as async await break case catch class const continue default defer delete do else enum export extends false final \
                finally for from func function if implements import in instanceof interface let namespace new nil null of package private protected \
                public return static struct super switch this throw true try type typeof undefined using var void while yield ",
            Self::Python => " and as assert async await break class continue def del elif else except False finally for from global if import in is \
                lambda None nonlocal not or pass raise return self True try while with yield ",
            Self::Rust => " as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref \
                return self Self static struct super trait true type unsafe use where while ",
            Self::Blood => " as break catch const continue copy defer else ensures enum errdefer export extern fail fails false fn for fork if import in is layer \
                let linear loop match move mut needs priv provide pub requires return struct test trait true try type unsafe use view while with ",
            Self::Lua => " and break do else elseif end false for function goto if in local nil not or repeat return then true until while ",
            Self::Sql => " add all alter and as asc between by case create delete desc distinct drop else end exists foreign from group having if in \
                index insert into is join key left like limit not null on or order primary references select set table then union unique update \
                values view when where with ",
            Self::Data => " true false null yes no on off ",
            Self::Style | Self::Markup | Self::Plain => " ",
        }
    }

    fn is_word(self, word: &str) -> bool {
        let find = |word: &str| self.words().split_whitespace().any(|known| known == word);
        if self == Self::Sql { find(&word.to_ascii_lowercase()) } else { find(word) }
    }
}

/// Reads line by line and knows what is still open from the lines before.
pub(super) struct Reader {
    lang: Lang,
    /// What ends the open text, what it is, and whether a backslash keeps the next letter in it.
    open: Option<(String, Code, bool)>,
    /// Heredocs that begin below this line: the end word, and whether tabs may stand before it.
    here: VecDeque<(String, bool)>,
    body: Option<Box<Reader>>,
    parts: Vec<(String, Code)>,
}

impl Reader {
    pub fn new(lang: Lang) -> Self { Self { lang, open: None, here: VecDeque::new(), body: None, parts: Vec::new() } }

    fn put(&mut self, text: impl IntoIterator<Item = char>, code: Code) {
        let text: String = text.into_iter().collect();
        if text.is_empty() { return; }
        match self.parts.last_mut() {
            Some((last, of)) if *of == code && code != Code::Joint => last.push_str(&text),
            _ => self.parts.push((text, code)),
        }
    }

    /// The parts of the line; together they are the line.
    pub fn line(&mut self, line: &str) -> Vec<(String, Code)> {
        if let Some((end, tabs)) = self.here.front() {
            let word = if *tabs { line.trim_start_matches('\t') } else { line };
            if word == end {
                self.here.pop_front();
                self.body = None;
                return vec![(line.to_owned(), Code::Mark)];
            }
            return self.body.get_or_insert_with(|| Box::new(Reader::new(Lang::Plain))).line(line);
        }
        let c: Vec<char> = line.chars().collect();
        self.read(&c);
        if !self.here.is_empty() { self.body = Some(Box::new(Reader::new(body(line)))); }
        std::mem::take(&mut self.parts)
    }

    fn read(&mut self, c: &[char]) {
        let lang = self.lang;
        let at = |i: usize, text: &str| text.chars().enumerate().all(|(n, letter)| c.get(i + n) == Some(&letter));
        let name = |i: usize| c.get(i).is_some_and(|letter| letter.is_alphanumeric() || *letter == '_');
        let (mut i, mut command) = (0, true);
        while i < c.len() {
            if let Some((end, code, escapes)) = self.open.clone() {
                let from = i;
                let mut ended = false;
                while i < c.len() && !ended {
                    if escapes && c[i] == '\\' { i = (i + 2).min(c.len()); continue; }
                    // A variable in a text of the shell stands out.
                    if lang == Lang::Shell && escapes && c[i] == '$' && variable(c, i) > 1 { break; }
                    ended = at(i, &end);
                    i += if ended { end.chars().count() } else { 1 };
                }
                self.put(c[from..i].iter().copied(), code);
                if ended { self.open = None; } else if i < c.len() {
                    let to = i + variable(c, i);
                    self.put(c[i..to].iter().copied(), Code::Name);
                    i = to;
                }
                command = false;
                continue;
            }
            let letter = c[i];
            let first = i == 0 || c[i - 1].is_whitespace();
            // In the shell and in data a mark inside a word is no comment.
            if lang.comments().iter().any(|mark| at(i, mark)) && (first || matches!(lang, Lang::Script | Lang::Rust | Lang::Sql | Lang::Python))
                && !lang.blocks().iter().any(|(start, ..)| start.len() > 2 && at(i, start)) {
                self.put(c[i..].iter().copied(), Code::Comment);
                return;
            }
            if let Some((start, end, code)) = lang.blocks().iter().find(|(start, ..)| at(i, start)) {
                let to = i + start.chars().count();
                self.put(c[i..to].iter().copied(), *code);
                self.open = Some(((*end).into(), *code, *code == Code::Text));
                i = to;
                continue;
            }
            if letter == '"' || letter == '\'' && !matches!(lang, Lang::Plain | Lang::Markup) {
                if lang == Lang::Plain { self.put([letter], Code::Plain); i += 1; continue; }
                // A lifetime of Rust is no text.
                if letter == '\'' && lang == Lang::Rust && c.get(i + 1) != Some(&'\\') && c.get(i + 2) != Some(&'\'') {
                    self.put([letter], Code::Plain);
                    i += 1;
                    continue;
                }
                let long = lang == Lang::Shell || lang == Lang::Rust && letter == '"';
                let escapes = lang != Lang::Shell || letter == '"';
                if long {
                    self.put([letter], Code::Text);
                    self.open = Some((letter.into(), Code::Text, escapes));
                    i += 1;
                    continue;
                }
                let from = i;
                i += 1;
                while i < c.len() && c[i] != letter { i += if c[i] == '\\' { 2 } else { 1 }; }
                i = (i + 1).min(c.len());
                let first = c[..from].iter().rfind(|letter| !letter.is_whitespace()).is_none_or(|letter| matches!(letter, '{' | ','));
                let key = (lang == Lang::Data || lang == Lang::Script && first) && c[i..].iter().find(|letter| !letter.is_whitespace()) == Some(&':');
                self.put(c[from..i].iter().copied(), if key { Code::Name } else { Code::Text });
                continue;
            }
            if lang == Lang::Shell {
                if at(i, "<<") && !at(i, "<<<") && (i == 0 || c[i - 1] != '<') && let Some((to, end, tabs)) = heredoc(c, i) {
                    self.here.push_back((end, tabs));
                    self.put(c[i..to].iter().copied(), Code::Mark);
                    i = to;
                    continue;
                }
                let joint = ["&&", "||", ";;", ";", "|"].into_iter().find(|joint| at(i, joint));
                if let Some(joint) = joint {
                    self.put(joint.chars(), Code::Joint);
                    i += joint.len();
                    command = true;
                    continue;
                }
                if letter == '$' && variable(c, i) > 1 {
                    let to = i + variable(c, i);
                    self.put(c[i..to].iter().copied(), Code::Name);
                    i = to;
                    command = false;
                    continue;
                }
                if matches!(letter, '(' | '{' | '!') || letter == '$' && at(i + 1, "(") { command = true; }
                if letter.is_alphanumeric() || matches!(letter, '-' | '_' | '.' | '/' | '~') {
                    let from = i;
                    while i < c.len() && !c[i].is_whitespace() && !matches!(c[i], '"' | '\'' | '$' | ';' | '|' | '&' | '(' | ')' | '<' | '>' | '=' | '`') {
                        i += if c[i] == '\\' { 2 } else { 1 };
                    }
                    i = i.min(c.len());
                    let word: String = c[from..i].iter().collect();
                    let set = command && c.get(i) == Some(&'=');
                    let code = if set || word.starts_with('-') && word.len() > 1 { Code::Name } else if lang.is_word(&word) && command { Code::Word }
                        else if command { Code::Call } else if word.chars().all(|letter| letter.is_ascii_digit()) { Code::Number } else { Code::Plain };
                    // After `if` and the like, and after `X=1`, comes a command again.
                    command = set || code == Code::Word && !matches!(word.as_str(), "for" | "case" | "in" | "export" | "local" | "set" | "unset" | "function");
                    self.put(word.chars(), code);
                    if set {
                        self.put(['='], Code::Plain);
                        i += 1;
                        // The value is no command.
                        let from = i;
                        while i < c.len() && !c[i].is_whitespace() && !matches!(c[i], '"' | '\'' | '$' | ';' | '|' | '&' | '(' | ')' | '`') { i += 1; }
                        self.put(c[from..i].iter().copied(), Code::Plain);
                    }
                    continue;
                }
                if matches!(letter, '>' | '<') { command = false; }
                self.put([letter], Code::Plain);
                i += 1;
                continue;
            }
            if letter.is_ascii_digit() && (i == 0 || !name(i - 1)) {
                let from = i;
                while name(i) || c.get(i) == Some(&'.') && c.get(i + 1).is_some_and(char::is_ascii_digit) { i += 1; }
                self.put(c[from..i].iter().copied(), if lang == Lang::Plain { Code::Plain } else { Code::Number });
                continue;
            }
            if name(i) {
                let from = i;
                let dashes = matches!(lang, Lang::Data | Lang::Style | Lang::Markup);
                while name(i) || dashes && c.get(i) == Some(&'-') && name(i + 1) { i += 1; }
                let word: String = c[from..i].iter().collect();
                let next = c[i..].iter().find(|letter| !letter.is_whitespace());
                let begins = c[..from].iter().all(|letter| letter.is_whitespace() || *letter == '-');
                let code = match lang {
                    Lang::Plain => Code::Plain,
                    Lang::Markup if from > 0 && (c[from - 1] == '<' || from > 1 && c[from - 1] == '/' && c[from - 2] == '<') => Code::Word,
                    Lang::Markup => if next == Some(&'=') { Code::Name } else { Code::Plain },
                    Lang::Data | Lang::Style if begins && matches!(next, Some(':' | '=')) => Code::Name,
                    _ if lang.is_word(&word) => Code::Word,
                    _ if c.get(i) == Some(&'(') || lang == Lang::Rust && c.get(i) == Some(&'!') && c.get(i + 1) != Some(&'=') => Code::Call,
                    _ => Code::Plain,
                };
                self.put(word.chars(), code);
                continue;
            }
            self.put([letter], Code::Plain);
            i += 1;
        }
    }
}

/// Letters of the variable that begins at the dollar sign, with it.
fn variable(c: &[char], i: usize) -> usize {
    match c.get(i + 1) {
        Some('{') => c[i..].iter().position(|letter| *letter == '}').map_or(1, |end| end + 1),
        Some(letter) if letter.is_ascii_digit() || matches!(letter, '?' | '!' | '#' | '@' | '*' | '$') => 2,
        _ => 1 + c[i + 1..].iter().take_while(|letter| letter.is_ascii_alphanumeric() || **letter == '_').count(),
    }
}

/// Where the mark of a heredoc ends, its end word, and whether tabs may stand before that.
fn heredoc(c: &[char], i: usize) -> Option<(usize, String, bool)> {
    let tabs = c.get(i + 2) == Some(&'-');
    let mut at = i + 2 + usize::from(tabs);
    while c.get(at) == Some(&' ') { at += 1; }
    let quote = c.get(at).copied().filter(|letter| matches!(letter, '"' | '\''));
    if quote.is_some() { at += 1; }
    let from = at;
    while c.get(at).is_some_and(|letter| quote.map_or(letter.is_alphanumeric() || matches!(letter, '_' | '-' | '.'), |quote| *letter != quote)) { at += 1; }
    let word: String = c[from..at].iter().collect();
    (!word.is_empty()).then(|| ((at + usize::from(quote.is_some())).min(c.len()), word, tabs))
}

/// What a heredoc holds: by the file it goes to, else by the program that reads it.
fn body(line: &str) -> Lang {
    let bare = |word: &str| word.trim_matches(|letter| matches!(letter, '"' | '\'' | ';' | '&' | '|' | ')')).to_owned();
    let to = line.rsplit('>').next().filter(|_| line.contains('>')).and_then(|rest| rest.split_whitespace().next()).map(bare);
    let file = to.map_or(Lang::Plain, |to| Lang::of_path(std::path::Path::new(&to)));
    if file != Lang::Plain { return file; }
    line.split("<<").next().unwrap_or("").split_whitespace().rev()
        .map(|word| Lang::of(bare(word).rsplit('/').next().unwrap_or(""))).find(|lang| *lang != Lang::Plain).unwrap_or(Lang::Plain)
}

/// The spans of one line, without a control letter.
pub(super) fn spans(reader: &mut Reader, line: &str) -> Vec<Span<'static>> {
    reader.line(&line.replace('\t', "    ")).into_iter().map(|(text, code)| Span::styled(text, theme::code(code))).collect()
}

/// A line behind its gutter: what does not fit goes on below, beside an empty gutter.
pub(super) fn hang(gutter: Span<'static>, spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let used = gutter.width();
    let empty = " ".repeat(used);
    wrap_line(&Line::from(spans), width.saturating_sub(used)).into_iter().enumerate().map(|(n, line)| {
        let mut row = vec![if n == 0 { gutter.clone() } else { Span::raw(empty.clone()) }];
        row.extend(line.spans);
        Line::from(row)
    }).collect()
}

/// A line that may have a gutter with a number.
pub(super) fn wrap(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    match line.spans.split_first() {
        Some((gutter, spans)) if gutter.content.ends_with("│ ") => hang(gutter.clone(), spans.to_vec(), width),
        _ => wrap_line(line, width),
    }
}

/// A long line of commands with a break after each `;` and before each `&&`. A pipe stays in one row if it fits.
fn commands(spans: Vec<Span<'static>>, room: usize) -> Vec<Vec<Span<'static>>> {
    let wide = |row: &[Span]| row.iter().map(Span::width).sum::<usize>() > room;
    if !wide(&spans) { return vec![spans]; }
    let split = |spans: Vec<Span<'static>>, before: &[&str], after: &[&str]| {
        let mut rows = vec![Vec::new()];
        let mut ended = false;
        for mut span in spans {
            let joint = if span.style == theme::code(Code::Joint) { span.content.trim().to_owned() } else { String::new() };
            if ended {
                // The space between two commands stays in the row above.
                let text = span.content.trim_start().to_owned();
                let space = span.content[..span.content.len() - text.len()].to_owned();
                if let Some(row) = rows.last_mut().filter(|_| !space.is_empty()) { row.push(Span::styled(space, span.style)); }
                if text.is_empty() { continue; }
                span.content = text.into();
            }
            if (ended || before.contains(&&*joint)) && rows.last().is_some_and(|row: &Vec<Span>| !row.is_empty()) { rows.push(Vec::new()); }
            ended = after.contains(&&*joint);
            if let Some(row) = rows.last_mut() { row.push(span); }
        }
        rows
    };
    split(spans, &["&&", "||"], &[";", "&"]).into_iter().flat_map(|row| if wide(&row) { split(row, &["|", "|&"], &[]) } else { vec![row] }).collect()
}

/// Code in rows of `width`. Several lines have numbers; one line has `mark` before it.
pub(super) fn rows(text: &str, lang: Lang, mark: &str, width: usize) -> Vec<Line<'static>> {
    let mut reader = Reader::new(lang);
    let lines: Vec<&str> = text.trim_end().split('\n').collect();
    let digits = lines.len().to_string().len();
    let numbered = lines.len() > 1;
    lines.iter().enumerate().flat_map(|(n, line)| {
        let gutter = if !numbered { mark.to_owned() } else if width < NUMBERS { "  │ ".into() } else { format!("  {:>digits$} │ ", n + 1) };
        let shell = lang == Lang::Shell && reader.here.is_empty();
        let spans = spans(&mut reader, line);
        let room = width.saturating_sub(gutter.width());
        let parts = if shell { commands(spans, room) } else { vec![spans] };
        let empty = " ".repeat(gutter.width());
        let last = parts.len() - 1;
        parts.into_iter().enumerate().flat_map(move |(part, spans)| {
            let mut rows = hang(Span::styled(if part == 0 { gutter.clone() } else { empty.clone() }, dim()), spans, width);
            // The line goes on: copied, it is one.
            if part < last && let Some(row) = rows.last_mut() { row.push_span(Span::raw("")); }
            rows
        }).collect::<Vec<_>>()
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lang: Lang, text: &str) -> Vec<Vec<(String, Code)>> {
        let mut reader = Reader::new(lang);
        text.split('\n').map(|line| {
            let parts = reader.line(line);
            assert_eq!(parts.iter().map(|(text, _)| text.as_str()).collect::<String>(), line, "{lang:?}");
            parts
        }).collect()
    }

    fn has(parts: &[(String, Code)], text: &str, code: Code) -> bool { parts.iter().any(|(part, of)| part.contains(text) && *of == code) }

    #[test]
    fn a_script_in_a_heredoc_has_the_colors_of_its_own_language() {
        let lines = read(Lang::Shell, "V=~/x; mkdir -p $V && cat > $V/ui.js <<'EOF'\n'use strict';\n// a note\nconst port = open(3210);\n\nEOF\nnode ui.js | grep -c \"n $V\"");
        assert!(has(&lines[0], "mkdir", Code::Call) && has(&lines[0], "-p", Code::Name) && has(&lines[0], "$V", Code::Name) && has(&lines[0], "&&", Code::Joint));
        assert!(has(&lines[1], "'use strict'", Code::Text) && has(&lines[2], "// a note", Code::Comment));
        assert!(has(&lines[3], "const", Code::Word) && has(&lines[3], "open", Code::Call) && has(&lines[3], "3210", Code::Number));
        assert!(has(&lines[5], "EOF", Code::Mark) && has(&lines[6], "grep", Code::Call) && has(&lines[6], "$V", Code::Name));
        let python = read(Lang::Shell, "python3 -I - <<'EOF'\ndef sub(a):\n    \"\"\"doc\n    more\"\"\"\n    return a # end\nEOF");
        assert!(has(&python[1], "def", Code::Word) && has(&python[3], "more", Code::Text) && has(&python[4], "# end", Code::Comment));
    }

    #[test]
    fn blood_has_colors_of_its_own() {
        let read = read(Lang::of("blood"), "pub fn main() -> u8 { // starts\n  let s = \"\"\"\n  fn /* text\n  \"\"\"\n  provide { x }");
        assert!(has(&read[0], "fn", Code::Word) && has(&read[0], "// starts", Code::Comment));
        assert!(has(&read[2], "fn /* text", Code::Text) && has(&read[4], "provide", Code::Word));
        assert_eq!(Lang::of_path(std::path::Path::new("src/main.blood")), Lang::Blood);
    }

    #[test]
    fn every_text_stays_as_it_is() {
        let texts = ["", "'", "\"", "`", "\\", "$", "${", "<<", "<<'", "/*", "a\\", "\"a\\", "'a\\'b'", "🦀 = \"č\" # x", "cat <<EOF >", "x<<-  'E F' y", "<a b=\"c\">t</a>",
            "fn a<'b>(c: &'b str) -> char { '\\'' }", "echo a#b;;", "a: b\n- c: \"d\"\n[e]\nf = 1.5", "--[[ a\nb ]] c", "=", "A=", "A=1 B=2 c", "\"\"\"", "x\n\"\ny"];
        for lang in [Lang::Shell, Lang::Script, Lang::Python, Lang::Rust, Lang::Lua, Lang::Sql, Lang::Data, Lang::Style, Lang::Markup, Lang::Plain] {
            for text in texts { read(lang, text); }
        }
    }

    #[test]
    fn rows_have_numbers_and_long_commands_break_between_commands() {
        let text = |lines: &[Line]| lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>();
        assert_eq!(text(&rows("a\n\nb", Lang::Shell, "  $ ", 60)), ["  1 │ a", "  2 │ ", "  3 │ b"]);
        assert_eq!(text(&rows("a\nb", Lang::Plain, "  $ ", 30)), ["  │ a", "  │ b"]);
        assert_eq!(text(&rows("cargo test", Lang::Shell, "  $ ", 60)), ["  $ cargo test"]);
        assert_eq!(text(&rows("cargo test --quiet && cargo clippy --quiet | tail", Lang::Shell, "  $ ", 30)), ["  $ cargo test --quiet ", "    && cargo clippy --quiet ", "    | tail"]);
        assert_eq!(text(&rows("git status --short; ls public | head -3; cat server.js", Lang::Shell, "  $ ", 30)), ["  $ git status --short; ", "    ls public | head -3; ", "    cat server.js"]);
    }
}

//! Changes one key or one list element in the text of a JSON or TOML config. Every other byte stays:
//! order, comments, spacing and numbers of the user's file are never written anew.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::Range;
use toml_edit::{DocumentMut, Item, TableLike};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    Toml,
}

/// A table or list that is empty without what frag put in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Holder {
    pub at: Vec<String>,
    /// Its text before; `None` when frag made it.
    pub was: Option<String>,
}

pub struct Put {
    pub text: String,
    /// The text of the value that stood at the key.
    pub was: Option<String>,
    pub holders: Vec<Holder>,
}

fn reject_bom(text: &str) -> Result<()> {
    ensure!(!text.starts_with('\u{feff}'), "the file starts with a UTF-8 BOM, which frag does not edit");
    Ok(())
}

/// The parsed file, for comparing. A blank JSON file counts as `{}`.
pub fn values(format: Format, text: &str) -> Result<Value> {
    reject_bom(text)?;
    Ok(match format {
        Format::Json if text.trim().is_empty() => serde_json::json!({}),
        Format::Json => serde_json::from_str(text)?,
        // The error's own text quotes the line, and a login may stand there.
        Format::Toml => toml::from_str(text).map_err(|e| {
            let line = text[..e.span().map_or(0, |span| span.start)].matches('\n').count() + 1;
            anyhow!("{} at line {line}", e.message())
        })?,
    })
}

pub fn lookup<'a>(all: &'a Value, at: &[String]) -> Option<&'a Value> {
    at.iter().try_fold(all, |value, key| value.get(key))
}

/// Sets the key `at`, or appends `value` to the list `at` when `item` is true.
pub fn put(format: Format, text: &str, at: &[String], item: bool, value: &Value) -> Result<Put> {
    reject_bom(text)?;
    match format {
        Format::Json => put_json(text, at, item, value),
        Format::Toml => put_toml(text, at, item, value),
    }
}

/// Takes the key or the element out again, or brings back the text that `put` replaced.
pub fn take(format: Format, text: &str, at: &[String], item: bool, value: &Value, was: Option<&str>) -> Result<String> {
    reject_bom(text)?;
    match format {
        Format::Json => take_json(text, at, item, value, was),
        Format::Toml => take_toml(text, at, was),
    }
}

/// After the last `take`: an empty holder gets its old text back, or goes if frag made it.
pub fn tidy(format: Format, text: &str, holder: &Holder) -> Result<String> {
    reject_bom(text)?;
    match format {
        Format::Json => tidy_json(text, holder),
        Format::Toml => tidy_toml(text, holder),
    }
}

// ---------- JSON ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Object,
    List,
    Other,
}

/// Where a value is in the text.
struct Node {
    kind: Kind,
    span: Range<usize>,
    kids: Vec<Kid>,
}

struct Kid {
    /// Empty for a list element.
    key: String,
    /// Start of the key, or of the element.
    start: usize,
    node: Node,
}

impl Node {
    /// The parser takes the last one of equal keys, so this does too.
    fn position(&self, key: &str) -> Option<usize> {
        if self.kind != Kind::Object {
            return None;
        }
        self.kids.iter().rposition(|k| k.key == key)
    }

    fn find(&self, at: &[String]) -> Option<&Node> {
        at.iter().try_fold(self, |node, key| node.position(key).map(|i| &node.kids[i].node))
    }
}

/// The positions in a text. serde_json checks it first, so the scanner meets only valid JSON.
fn parse(text: &str) -> Result<Node> {
    serde_json::from_str::<Value>(text)?;
    scan(text, &mut 0)
}

fn blank(bytes: &[u8], at: &mut usize) {
    while bytes.get(*at).is_some_and(u8::is_ascii_whitespace) {
        *at += 1;
    }
}

fn scan(text: &str, at: &mut usize) -> Result<Node> {
    let bytes = text.as_bytes();
    blank(bytes, at);
    let start = *at;
    let kind = match bytes[start] {
        b'{' => Kind::Object,
        b'[' => Kind::List,
        _ => Kind::Other,
    };
    let mut kids = Vec::new();
    if kind == Kind::Other {
        scan_scalar(bytes, at);
        return Ok(Node { kind, span: start..*at, kids });
    }
    *at += 1;
    loop {
        blank(bytes, at);
        match bytes[*at] {
            b'}' | b']' => break,
            b',' => *at += 1,
            _ => {
                let start = *at;
                let mut key = String::new();
                if kind == Kind::Object {
                    scan_scalar(bytes, at);
                    key = serde_json::from_str(&text[start..*at])?;
                    blank(bytes, at);
                    *at += 1; // the colon
                }
                kids.push(Kid { key, start, node: scan(text, at)? });
            }
        }
    }
    *at += 1;
    Ok(Node { kind, span: start..*at, kids })
}

fn scan_scalar(bytes: &[u8], at: &mut usize) {
    if bytes[*at] != b'"' {
        while bytes.get(*at).is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(b)) {
            *at += 1;
        }
        return;
    }
    *at += 1;
    while bytes[*at] != b'"' {
        *at += if bytes[*at] == b'\\' { 2 } else { 1 };
    }
    *at += 1;
}

fn splice(text: &str, span: Range<usize>, new: &str) -> String {
    format!("{}{new}{}", &text[..span.start], &text[span.end..])
}

/// The indentation of the line on which `at` stands, if only blanks stand before it.
fn indent_of(text: &str, at: usize) -> Option<&str> {
    let line = &text[text[..at].rfind('\n').map_or(0, |n| n + 1)..at];
    line.trim().is_empty().then_some(line)
}

/// How the file is laid out.
struct Style<'a> {
    /// Everything on one line.
    flat: bool,
    unit: &'a str,
    newline: &'static str,
}

impl<'a> Style<'a> {
    fn of(text: &'a str, root: &Node) -> Self {
        let first = root.kids.first().and_then(|k| text[root.span.start..k.start].rsplit_once('\n'));
        Style {
            flat: !root.kids.is_empty() && !text[root.span.clone()].contains('\n'),
            unit: first.map_or("  ", |(_, unit)| unit),
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
        }
    }

    /// A value, with its key in an object. Without an indentation it stays on one line.
    fn print(&self, key: Option<&str>, value: &Value, indent: Option<&str>) -> Result<String> {
        let body = match indent {
            Some(indent) => {
                let mut out = Vec::new();
                let pretty = serde_json::ser::PrettyFormatter::with_indent(self.unit.as_bytes());
                value.serialize(&mut serde_json::Serializer::with_formatter(&mut out, pretty))?;
                String::from_utf8(out)?.replace('\n', &format!("{}{indent}", self.newline))
            }
            None => serde_json::to_string(value)?,
        };
        let colon = if self.flat { ":" } else { ": " };
        Ok(match key {
            Some(key) => format!("{}{colon}{body}", serde_json::to_string(key)?),
            None => body,
        })
    }
}

/// Appends a member (with a key) or an element to an object or a list.
fn insert(text: &str, root: &Node, holder: &Node, key: Option<&str>, value: &Value) -> Result<String> {
    let style = Style::of(text, root);
    let Some(last) = holder.kids.last() else {
        let (open, close) = if holder.kind == Kind::Object { ('{', '}') } else { ('[', ']') };
        if style.flat {
            return Ok(splice(text, holder.span.clone(), &format!("{open}{}{close}", style.print(key, value, None)?)));
        }
        let line = &text[text[..holder.span.start].rfind('\n').map_or(0, |n| n + 1)..];
        let outer = &line[..line.len() - line.trim_start().len()];
        let (indent, nl) = (format!("{outer}{}", style.unit), style.newline);
        let new = format!("{open}{nl}{indent}{}{nl}{outer}{close}", style.print(key, value, Some(&indent))?);
        return Ok(splice(text, holder.span.clone(), &new));
    };
    // The new one stands apart from the last one as the last one does from what is before it.
    let gap = match holder.kids.iter().rev().nth(1) {
        Some(previous) => text[previous.node.span.end..last.start].split_once(',').map_or("", |(_, gap)| gap),
        None => &text[holder.span.start + 1..last.start],
    };
    let new = match gap.rsplit_once('\n') {
        Some((_, indent)) => format!(",{}{indent}{}", style.newline, style.print(key, value, Some(indent))?),
        None if gap.is_empty() && !style.flat => format!(", {}", style.print(key, value, None)?),
        None => format!(",{gap}{}", style.print(key, value, None)?),
    };
    Ok(splice(text, last.node.span.end..last.node.span.end, &new))
}

/// The reverse of `insert`.
fn remove(text: &str, holder: &Node, at: usize) -> String {
    let kids = &holder.kids;
    if at > 0 {
        splice(text, kids[at - 1].node.span.end..kids[at].node.span.end, "")
    } else if let Some(next) = kids.get(1) {
        splice(text, kids[0].start..next.start, "")
    } else {
        splice(text, holder.span.clone(), if holder.kind == Kind::Object { "{}" } else { "[]" })
    }
}

fn put_json(text: &str, at: &[String], item: bool, value: &Value) -> Result<Put> {
    let mut holders = Vec::new();
    let mut base = text.to_string();
    if text.trim().is_empty() {
        base.insert_str(0, "{}");
        holders.push(Holder { at: Vec::new(), was: Some(String::new()) });
    }
    let text = base.as_str();
    let root = parse(text)?;
    let (last, tables) = at.split_last().context("no key")?;
    let parents = if item { at } else { tables };
    let mut holder = &root;
    let mut depth = 0;
    loop {
        let list = item && depth == parents.len();
        ensure!(
            holder.kind == if list { Kind::List } else { Kind::Object },
            "`{}` is not {}",
            if depth == 0 { "the file".into() } else { at[..depth].join(".") },
            if list { "a list" } else { "an object" }
        );
        let Some(i) = parents.get(depth).and_then(|key| holder.position(key)) else { break };
        holder = &holder.kids[i].node;
        depth += 1;
    }
    if holder.kids.is_empty() && holders.is_empty() {
        holders.push(Holder { at: at[..depth].to_vec(), was: Some(text[holder.span.clone()].into()) });
    }
    if depth < parents.len() {
        let inner = if item { serde_json::json!([value]) } else { serde_json::json!({ last: value }) };
        let value = parents[depth + 1..].iter().rev().fold(inner, |inner, key| serde_json::json!({ key: inner }));
        holders.extend((depth..parents.len()).map(|i| Holder { at: at[..=i].to_vec(), was: None }));
        return Ok(Put { text: insert(text, &root, holder, Some(&parents[depth]), &value)?, was: None, holders });
    }
    if !item && let Some(i) = holder.position(last) {
        let Kid { start, node, .. } = &holder.kids[i];
        let new = Style::of(text, &root).print(None, value, indent_of(text, *start))?;
        return Ok(Put { text: splice(text, node.span.clone(), &new), was: Some(text[node.span.clone()].into()), holders });
    }
    Ok(Put { text: insert(text, &root, holder, (!item).then_some(last), value)?, was: None, holders })
}

fn take_json(text: &str, at: &[String], item: bool, value: &Value, was: Option<&str>) -> Result<String> {
    let root = parse(text)?;
    let (last, tables) = at.split_last().context("no key")?;
    let holder = root.find(if item { at } else { tables }).context("no such key")?;
    let i = if item {
        holder.kids.iter().position(|k| serde_json::from_str::<Value>(&text[k.node.span.clone()]).is_ok_and(|v| v == *value))
    } else {
        holder.position(last)
    };
    let i = i.context("no such key")?;
    Ok(match was {
        Some(was) => splice(text, holder.kids[i].node.span.clone(), was),
        None => remove(text, holder, i),
    })
}

fn tidy_json(text: &str, holder: &Holder) -> Result<String> {
    if text.trim().is_empty() {
        return Ok(text.into());
    }
    let root = parse(text)?;
    let Some(node) = root.find(&holder.at).filter(|n| n.kind != Kind::Other && n.kids.is_empty()) else {
        return Ok(text.into());
    };
    if let Some(was) = &holder.was {
        return Ok(splice(text, node.span.clone(), was));
    }
    let (key, parent) = holder.at.split_last().context("no key")?;
    let parent = root.find(parent).context("no such key")?;
    Ok(remove(text, parent, parent.position(key).context("no such key")?))
}

// ---------- TOML ----------

fn parse_toml(text: &str) -> Result<DocumentMut> {
    reject_bom(text)?;
    let doc: DocumentMut = text.parse()?;
    if render_toml(&doc, text) != text {
        let uniform_crlf = text.contains("\r\n") && !text.replace("\r\n", "").contains('\n');
        if uniform_crlf && (text.contains("\"\"\"") || text.contains("'''")) {
            bail!("the file uses CRLF line endings with a multi-line string, which frag does not edit");
        }
        bail!("its line endings are mixed, frag cannot keep them");
    }
    Ok(doc)
}

/// toml_edit ends every line with `\n` and the file with a newline; the file keeps its own way.
fn render_toml(doc: &DocumentMut, like: &str) -> String {
    let mut out = doc.to_string();
    if !like.is_empty() && !like.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    if like.contains("\r\n") { out.replace('\n', "\r\n") } else { out }
}

fn table_at<'a>(doc: &'a mut DocumentMut, at: &[String]) -> Option<&'a mut dyn TableLike> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for key in at {
        table = table.get_mut(key)?.as_table_like_mut()?;
    }
    Some(table)
}

/// `key = value` as a document of its own: the form in which a replaced value is kept.
fn alone(key: &str, item: Item) -> String {
    let mut doc = DocumentMut::new();
    doc.insert(key, item);
    doc.to_string()
}

fn from_alone(key: &str, text: &str) -> Result<Item> {
    text.parse::<DocumentMut>()?.remove(key).context("no such key")
}

/// Gives a table and those in it the place of the one it replaces; else they go elsewhere in the file.
fn place(item: &mut Item, at: Option<isize>) {
    if let Item::Table(table) = item {
        table.set_position(at);
        for (_, kid) in table.iter_mut() {
            place(kid, at);
        }
    }
}

fn put_toml(text: &str, at: &[String], item: bool, value: &Value) -> Result<Put> {
    ensure!(!item, "frag adds to no list in TOML");
    let mut doc = parse_toml(text)?;
    let (last, parents) = at.split_last().context("no key")?;
    let mut new = from_alone(last, &toml::to_string(&serde_json::json!({ last: value }))?)?;
    let mut holders = Vec::new();
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for (i, key) in parents.iter().enumerate() {
        if !table.contains_key(key) {
            let mut made = toml_edit::Table::new();
            made.set_implicit(value.is_object());
            table.insert(key, Item::Table(made));
            holders.push(Holder { at: at[..=i].to_vec(), was: None });
        }
        let Some(next) = table.get_mut(key).and_then(Item::as_table_like_mut) else {
            bail!("`{}` is not a table", at[..=i].join("."));
        };
        table = next;
    }
    let was = table.get(last).cloned();
    // The comments around the old value stay; a new table gets a blank line before it.
    match (&was, &mut new) {
        (Some(Item::Table(old)), Item::Table(table)) => *table.decor_mut() = old.decor().clone(),
        (Some(Item::Value(old)), Item::Value(value)) => *value.decor_mut() = old.decor().clone(),
        (_, Item::Table(table)) => table.decor_mut().clear(),
        _ => {}
    }
    if let Some(Item::Table(old)) = &was {
        place(&mut new, old.position());
    }
    table.insert(last, new);
    Ok(Put { text: render_toml(&doc, text), was: was.map(|old| alone(last, old)), holders })
}

fn take_toml(text: &str, at: &[String], was: Option<&str>) -> Result<String> {
    let mut doc = parse_toml(text)?;
    let (last, parents) = at.split_last().context("no key")?;
    let table = table_at(&mut doc, parents).context("no such key")?;
    if let Some(was) = was {
        let mut old = from_alone(last, was)?;
        if let Some(Item::Table(now)) = table.get(last) {
            place(&mut old, now.position());
        }
        table.insert(last, old);
    } else {
        table.remove(last);
    }
    Ok(render_toml(&doc, text))
}

fn tidy_toml(text: &str, holder: &Holder) -> Result<String> {
    let mut doc = parse_toml(text)?;
    let (key, parents) = holder.at.split_last().context("no key")?;
    if let Some(table) = table_at(&mut doc, parents)
        && table.get(key).and_then(Item::as_table_like).is_some_and(|t| t.is_empty())
    {
        table.remove(key);
    }
    Ok(render_toml(&doc, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(path: &str) -> Vec<String> {
        path.split('.').map(str::to_string).collect()
    }

    /// Puts all, checks the parsed result, takes all out again and returns the text between.
    fn there_and_back(format: Format, text: &str, puts: &[(&str, bool, Value)]) -> String {
        let mut now = text.to_string();
        let mut done = Vec::new();
        let mut holders = Vec::new();
        for (path, item, value) in puts {
            let put = put(format, &now, &at(path), *item, value).unwrap_or_else(|e| panic!("{e:#}: {now}"));
            now = put.text;
            let all = values(format, &now).unwrap_or_else(|e| panic!("{e}: {now}"));
            let found = lookup(&all, &at(path)).unwrap();
            assert!(if *item { found.as_array().unwrap().contains(value) } else { found == value }, "{now}");
            done.push(put.was);
            holders.extend(put.holders);
        }
        let mut back = now.clone();
        for ((path, item, value), was) in puts.iter().zip(done).rev() {
            back = take(format, &back, &at(path), *item, value, was.as_deref()).unwrap();
        }
        holders.sort_by_key(|h| std::cmp::Reverse(h.at.len()));
        for holder in &holders { back = tidy(format, &back, holder).unwrap(); }
        assert_eq!(back, text, "through {now}");
        now
    }

    #[test]
    fn json_edits_keep_every_other_byte() {
        let puts = [
            ("permissions.allow", true, json!("one")),
            ("permissions.allow", true, json!("two")),
            ("mcpServers.frag", false, json!({"command": "/x", "args": ["mcp"], "env": {}})),
            ("dir", false, json!("~/m")),
        ];
        for text in [
            "",
            "\n",
            "{}",
            "{ }\n",
            "{\n}\n",
            r#"{"a":1.0,"permissions":{"allow":["x"]},"z":[]}"#,
            r#"{"a": 1, "permissions": {"allow": []}, "dir": {"was": [1, 2]}}"#,
            "{\n  \"b\": 1e3,\n  \"a\": \"\\t \\\" } \\\\\\\"\"\n}\n",
            "{\n\t\"permissions\": {\n\t\t\"deny\": [\"Bash(rm:*)\"]\n\t},\n\t\"dir\": \"/old\"\n}",
            "{\n    \"permissions\": { \"allow\": [ \"x\", \"y\" ] },\n    \"mcpServers\": {\n        \"frag\": {\n            \"command\": \"old\"\n        }\n    }\n}\n",
            "{\r\n  \"permissions\": {\r\n    \"allow\": [\r\n      \"x\"\r\n    ]\r\n  }\r\n}\r\n",
            "{\n  \"mcpServers\": {},\n  \"permissions\": {\"allow\": [ ]}\n}\n",
        ] {
            there_and_back(Format::Json, text, &puts);
        }
    }

    #[test]
    fn json_edits_follow_the_layout_of_the_file() {
        let text = "{\n  \"mcpServers\": {\n    \"a\": {}\n  },\n  \"allow\": [\"x\"]\n}\n";
        let puts = [("mcpServers.frag", false, json!({"args": ["mcp"], "command": "/x"})), ("allow", true, json!("y"))];
        assert_eq!(there_and_back(Format::Json, text, &puts), r#"{
  "mcpServers": {
    "a": {},
    "frag": {
      "args": [
        "mcp"
      ],
      "command": "/x"
    }
  },
  "allow": ["x", "y"]
}
"#);
        assert_eq!(there_and_back(Format::Json, r#"{"a":1}"#, &[("b.c", false, json!(true))]), r#"{"a":1,"b":{"c":true}}"#);
    }

    #[test]
    fn a_json_value_of_the_wrong_kind_is_an_error() {
        for (text, path, item) in [
            (r#"{"a": []}"#, "a.b", false),
            (r#"{"a": null}"#, "a.b", false),
            (r#"{"a": {}}"#, "a", true),
            ("[]", "a", false),
            ("{,}", "a", false),
            ("{} // note", "a", false),
        ] {
            assert!(put(Format::Json, text, &at(path), item, &json!(1)).is_err(), "{text}");
        }
    }

    #[test]
    fn toml_edits_keep_every_other_byte() {
        let puts = [
            ("mcp_servers.frag", false, json!({"command": "/x", "args": ["mcp"]})),
            ("features.memories", false, json!(false)),
        ];
        for text in [
            "",
            "# only a comment\n",
            "model = \"x\"",
            "model = \"x\"\r\n[features]\r\na = true\r\n",
            "model = \"x\" # c\n\n# servers\n[mcp_servers.a]\ncommand = \"a\"\n\n[mcp_servers.a.env]\nK = \"v\"\n\n[projects.\"/x\"]\ntrust_level = \"trusted\"\n\n[features] # f\nweb = true\n\n# end\n",
            "features = { web = true }\nmcp_servers = { a = { command = \"a\" } }\n",
            "features.web = true\n[mcp_servers]\n[mcp_servers.a]\ncommand='a'\n",
            "[features]\nmemories = true  # mine\nb = 1\n",
            "a = 1\n\n# old frag\n[mcp_servers.frag] # x\ncommand = 'frag-old' # y\n\n[mcp_servers.frag.env]\nA = \"1\"\n\n# next\n[z]\nb = 2\n",
        ] {
            there_and_back(Format::Toml, text, &puts);
        }
        let text = there_and_back(Format::Toml, "a = 1\n\n[b]\nc = 2\n", &puts);
        assert_eq!(text, "a = 1\n\n[b]\nc = 2\n\n[mcp_servers.frag]\nargs = [\"mcp\"]\ncommand = \"/x\"\n\n[features]\nmemories = false\n");
        assert!(put(Format::Toml, "a = 1\nb = 2\r\n", &at("c"), false, &json!(1)).is_err());
        assert!(put(Format::Toml, "features = 1\n", &at("features.memories"), false, &json!(1)).is_err());
    }

    #[test]
    fn finding_12_bom_and_crlf_multiline_refused_with_clear_reason() {
        let bom_toml = put(Format::Toml, "\u{feff}model = \"gpt-6\"\n", &at("features.memories"), false, &json!(false))
            .err().unwrap().to_string();
        assert!(bom_toml.contains("BOM") && !bom_toml.contains("mixed"), "{bom_toml}");
        let bom_json = put(Format::Json, "\u{feff}{}\n", &at("autoMemoryDirectory"), false, &json!("~/.agents/memory"))
            .err().unwrap().to_string();
        assert!(bom_json.contains("BOM"), "{bom_json}");
        let crlf_ml = put(Format::Toml, "model = \"gpt-6\"\r\nnote = \"\"\"\r\nhello\r\n\"\"\"\r\n", &at("features.memories"), false, &json!(false))
            .err().unwrap().to_string();
        assert!(crlf_ml.contains("CRLF") && crlf_ml.contains("multi-line"), "{crlf_ml}");
    }
}

//! What the crew changed, over all its turns: files with their diff and undo, and moved refs.

use super::code::{self, Lang, Reader};
use super::crew_detail::made;
use super::crew_talk::ruled;
use super::theme::{self, accent, bold, dim, warn};
use super::ui::{plural, spread, truncate_left};
use crate::cli::plain as printable;
use crate::crew::db::{self, Command, Kind};
use crate::crew::record::{ChangedFile, Recorder, RefMove, Undo};
use crate::crew::view::View;
use crate::store::Store;
use anyhow::{Context, Result, bail};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::path::{Path, PathBuf};

/// Bytes of one diff.
const DIFF: usize = 256 << 10;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place { Project, Outside, Also }

struct File {
    path: PathBuf,
    place: Place,
    /// In each turn that changed it: the turn, its role and time, and whether it was brought back.
    by: Vec<(i64, String, i64, ChangedFile, bool)>,
}

#[derive(Clone, Copy)]
enum Row { Gap, Title(&'static str, usize), File(usize), Fold(usize), Ref(usize) }

/// The first line of a part of a diff, before and after.
fn hunk(line: &str) -> Option<(usize, usize)> {
    let mut words = line.strip_prefix("@@ -")?.split_whitespace();
    let start = |word: &str| word.split(',').next()?.parse().ok();
    Some((start(words.next()?)?, start(words.next()?.strip_prefix('+')?)?))
}

/// A diff on the screen, with what `y` brings back.
pub(super) struct Diff {
    pub title: String,
    pub lines: Vec<Line<'static>>,
    pub undo: Option<(Command, Option<String>)>,
}

pub(super) struct Changes {
    recorder: Recorder,
    files: Vec<File>,
    refs: Vec<RefMove>,
    unfolded: bool,
    pub sel: usize,
    pub diff: Option<Diff>,
}

impl Changes {
    pub fn open(store: &Store, session: &str, view: &View) -> Result<Self> {
        let recorder = db::load(&store.conn, session)?.recorder;
        let (mut files, mut refs) = (Vec::<File>::new(), Vec::<RefMove>::new());
        let mut events: Vec<_> = view.turns.iter().flat_map(|turn| &turn.events).collect();
        events.sort_by_key(|event| event.id);
        for event in events {
            if event.kind == Kind::Undo && let Some(path) = event.payload["path"].as_str() {
                let undone = files.iter_mut().find(|file| file.path == Path::new(path));
                if let Some(by) = undone.and_then(|file| file.by.iter_mut().rev().find(|by| !by.4 && event.parent.is_none_or(|turn| by.0 == turn))) {
                    by.4 = true;
                }
            }
            if event.kind != Kind::Changes { continue; }
            let turn = event.parent.unwrap_or_default();
            let role = event.role.clone().unwrap_or_default();
            for file in serde_json::from_value::<Vec<ChangedFile>>(event.payload["files"].clone())? {
                let place = match file.named {
                    false => Place::Also,
                    true if file.path.starts_with(recorder.project()) => Place::Project,
                    true => Place::Outside,
                };
                let by = (turn, role.clone(), event.at, file, false);
                match files.iter_mut().find(|known| known.path == by.3.path) {
                    Some(known) => {
                        known.place = known.place.min(place);
                        known.by.push(by);
                    }
                    None => files.push(File { path: by.3.path.clone(), place, by: vec![by] }),
                }
            }
            for moved in serde_json::from_value::<Vec<RefMove>>(event.payload["refs"].clone())? {
                match refs.iter_mut().find(|known| known.name == moved.name) {
                    Some(known) => known.to = moved.to,
                    None => refs.push(moved),
                }
            }
        }
        files.sort_by(|a, b| (a.place, &a.path).cmp(&(b.place, &b.path)));
        Ok(Self { recorder, files, refs, unfolded: false, sel: 0, diff: None })
    }

    /// The same view after the crew went on.
    pub fn renewed(&mut self, store: &Store, session: &str, view: &View) -> Result<()> {
        let new = Self::open(store, session, view)?;
        let (unfolded, sel, diff) = (self.unfolded, self.sel, self.diff.take());
        *self = Self { unfolded, sel, diff, ..new };
        Ok(())
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (place, title) in [(Place::Project, "Project"), (Place::Outside, "Outside the project"), (Place::Also, "")] {
            let files: Vec<usize> = (0..self.files.len()).filter(|&at| self.files[at].place == place).collect();
            if files.is_empty() { continue; }
            if !rows.is_empty() { rows.push(Row::Gap); }
            rows.push(if place == Place::Also { Row::Fold(files.len()) } else { Row::Title(title, files.len()) });
            if place != Place::Also || self.unfolded { rows.extend(files.into_iter().map(Row::File)); }
        }
        if !self.refs.is_empty() {
            if !rows.is_empty() { rows.push(Row::Gap); }
            rows.push(Row::Title("Refs", 0));
        }
        rows.extend((0..self.refs.len()).map(Row::Ref));
        rows
    }

    /// What can be chosen, by the row it stands in.
    fn choices(&self) -> Vec<(usize, Row)> {
        self.rows().into_iter().enumerate().filter(|(_, row)| matches!(row, Row::File(_) | Row::Fold(_))).collect()
    }

    pub fn step(&mut self, down: bool) {
        let last = self.choices().len().saturating_sub(1);
        self.sel = if down { (self.sel + 1).min(last) } else { self.sel.min(last).saturating_sub(1) };
    }

    fn chosen(&self) -> Option<Row> {
        let choices = self.choices();
        choices.get(self.sel.min(choices.len().saturating_sub(1))).map(|(_, row)| *row)
    }

    /// Unfolds, or shows the diff of a file.
    pub fn enter(&mut self, shown: impl Fn(&Path) -> String) -> Result<()> {
        match self.chosen() {
            Some(Row::Fold(_)) => self.unfolded = !self.unfolded,
            Some(Row::File(at)) => {
                let file = &self.files[at];
                let mut lines = Vec::new();
                for (turn, role, when, _, back) in &file.by {
                    let back = if *back { " · brought back" } else { "" };
                    lines.push(Line::styled(format!("{}{back}", made(role, *when)), bold()));
                    lines.extend(self.text(*turn, &file.path)?);
                }
                self.diff = Some(Diff { title: shown(&file.path), lines, undo: None });
            }
            _ => {}
        }
        Ok(())
    }

    fn text(&self, turn: i64, path: &Path) -> Result<Vec<Line<'static>>> {
        let text = self.recorder.diff(Some(turn), Some(path), 0, DIFF + 1)?;
        // The title names the file.
        let names = |line: &&str| ["diff --git ", "index ", "--- ", "+++ "].iter().any(|start| line.starts_with(start));
        let first = text.lines().take_while(|line| !line.starts_with("@@")).count();
        let lang = Lang::of_path(path);
        let mut reader = Reader::new(lang);
        let digits = text.lines().filter_map(hunk).map(|(old, new)| (old.max(new) + text.lines().count()).to_string().len()).max().unwrap_or(1);
        let (mut old, mut new) = (0, 0);
        let mut lines: Vec<Line> = Vec::new();
        for (at, line) in text.lines().enumerate().filter(|(at, line)| *at >= first || !names(line)) {
            let shown = printable(line).replace('\t', "    ");
            let numbered = |n: usize, style: Style, sign: &str, code: Vec<Span<'static>>| {
                let mut spans = vec![Span::styled(format!("{n:>digits$} │ "), style), Span::styled(sign.to_owned(), style)];
                spans.extend(code);
                Line::from(spans)
            };
            match line.as_bytes().first() {
                Some(b'@') if let Some(starts) = hunk(line) => {
                    (old, new) = starts;
                    reader = Reader::new(lang);
                    if at > first { lines.push(Line::default()); }
                    lines.push(Line::styled(shown, accent()));
                }
                // What is new reads as code; what went and what stays keep back.
                Some(b'+') if at >= first => {
                    lines.push(numbered(new, theme::added(), "+", code::spans(&mut reader, &shown[1..])));
                    new += 1;
                }
                Some(b'-') if at >= first => {
                    lines.push(numbered(old, theme::removed(), "-", vec![Span::styled(shown[1..].to_owned(), theme::removed())]));
                    old += 1;
                }
                Some(b' ') if at >= first => {
                    let code = code::spans(&mut reader, &shown[1..]).into_iter().map(|span| span.patch_style(dim())).collect();
                    lines.push(numbered(new, dim(), " ", code));
                    (old, new) = (old + 1, new + 1);
                }
                _ => lines.push(Line::styled(shown, dim())),
            }
        }
        if lines.is_empty() { lines.push(Line::styled("frag kept no content of this change", dim())); }
        if text.len() > DIFF { lines.push(Line::styled("… the rest is left out", warn())); }
        Ok(lines)
    }

    /// Whether the chosen file has a change that frag can bring back.
    pub fn can_undo(&self) -> bool {
        let Some(Row::File(at)) = self.chosen() else { return false };
        self.files[at].by.iter().rev().find(|by| !by.4).is_some_and(|by| !matches!(by.3.undo, Undo::No(_)))
    }

    /// Shows what an undo of the last change takes back. It is done after a yes.
    pub fn undo(&mut self, shown: impl Fn(&Path) -> String) -> Result<()> {
        let Some(Row::File(at)) = self.chosen() else { return Ok(()) };
        let file = &self.files[at];
        let (turn, .., change, _) = file.by.iter().rev().find(|by| !by.4).context("this file was brought back already")?;
        let warning = match &change.undo {
            Undo::No(why) => bail!("{}: {why}", shown(&file.path)),
            Undo::Ask(text) => Some(text.clone()),
            Undo::Yes => None,
        };
        let command = Command::Undo { turn: *turn, path: file.path.clone() };
        self.diff = Some(Diff { title: shown(&file.path), lines: self.text(*turn, &file.path)?, undo: Some((command, warning)) });
        Ok(())
    }

    /// The list in rows, with the number of the choice each holds and the chosen row.
    pub fn lines(&self, shown: impl Fn(&Path) -> String, width: usize) -> (Vec<(Line<'static>, Option<usize>)>, usize) {
        let rows = self.rows();
        if rows.is_empty() { return (vec![(Line::styled("The crew has changed no files.", dim()), None)], 0); }
        let choices = self.choices();
        let chosen = choices.get(self.sel.min(choices.len().saturating_sub(1))).map_or(0, |(row, _)| *row);
        let lines = rows.into_iter().enumerate().map(|(n, row)| {
            let choice = choices.iter().position(|(at, _)| *at == n);
            let mark = if choice.is_some() && n == chosen { Span::styled("▌ ", accent()) } else { Span::raw("  ") };
            let line = match row {
                Row::Gap => Line::default(),
                Row::Title(title, files) => {
                    let count = if files > 0 { plural(files, "file", "files") } else { String::new() };
                    ruled(vec![Span::styled(title, bold())], &count, width)
                }
                Row::Fold(files) => Line::from(vec![mark,
                    Span::raw(format!("{} {} also changed", if self.unfolded { "▾" } else { "▸" }, plural(files, "file", "files")))]),
                Row::Ref(at) => {
                    let moved = &self.refs[at];
                    let side = |id: &Option<String>| id.as_deref().map_or("none".into(), |id| id.chars().take(7).collect::<String>());
                    Line::raw(format!("  {}  {} → {}", printable(&moved.name), side(&moved.from), side(&moved.to)))
                }
                Row::File(at) => self.file(at, mark, &shown, width),
            };
            (line, choice)
        }).collect();
        (lines, chosen)
    }

    fn file(&self, at: usize, mark: Span<'static>, shown: impl Fn(&Path) -> String, width: usize) -> Line<'static> {
        let file = &self.files[at];
        let all = || file.by.iter().map(|by| &by.3);
        // Created by the crew and changed later is still new.
        let last = file.by.last().map_or('M', |by| by.3.status);
        let status = if last == 'M' && all().next().is_some_and(|first| first.status == 'A') { 'A' } else { last };
        let right = if file.by.iter().all(|by| by.4) { vec![Span::styled("brought back", dim())] } else {
            let sum = |count: fn(&ChangedFile) -> u32| all().map(count).sum::<u32>();
            vec![Span::styled(format!("+{}", sum(|file| file.added)), theme::added()), Span::raw(" "),
                Span::styled(format!("−{}", sum(|file| file.removed)), theme::removed())]
        };
        let room = width.saturating_sub(7 + right.iter().map(Span::width).sum::<usize>());
        let left = vec![mark, Span::styled(format!("{status}  "), warn()), Span::raw(truncate_left(&shown(&file.path), room))];
        spread(left, right, width)
    }

    /// How the paths read: from the project's folder, else from the home folder.
    pub fn project(&self) -> PathBuf { self.recorder.project().to_owned() }
}

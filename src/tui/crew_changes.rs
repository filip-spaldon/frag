//! What the crew changed, over all its turns: files with their diff, and moved refs.

use super::code::{self, Lang, Reader};
use super::crew_detail::made;
use super::crew_talk::ruled;
use super::theme::{self, accent, bold, dim, warn};
use super::ui::{plural, spread, truncate_left};
use crate::cli::plain as printable;
use crate::crew::db::{self, Kind};
use crate::crew::record::{ChangedFile, DiffScan, Recorder, RefMove, listed};
use crate::crew::view::View;
use crate::store::Store;
use anyhow::Result;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

/// Bytes of one diff.
const DIFF: usize = 256 << 10;

struct File {
    path: PathBuf,
    /// In each turn that changed it: the turn, its role and time.
    by: Vec<(i64, String, i64, ChangedFile)>,
}

#[derive(Clone, Copy)]
enum Row { Gap, Title(&'static str, usize), File(usize), Ref(usize) }

/// The first line of a part of a diff, before and after.
fn hunk(line: &str) -> Option<(usize, usize)> {
    let mut words = line.strip_prefix("@@ -")?.split_whitespace();
    let start = |word: &str| word.split(',').next()?.parse().ok();
    Some((start(words.next()?)?, start(words.next()?.strip_prefix('+')?)?))
}

/// A diff on the screen.
pub(super) struct Diff {
    pub title: String,
    /// The file. The list behind it can change meanwhile.
    path: PathBuf,
    pub lines: Vec<Line<'static>>,
    pending: mpsc::Receiver<Result<Vec<Line<'static>>>>,
}

pub(super) struct Changes {
    recorder: Arc<Recorder>,
    scan: Arc<DiffScan>,
    files: Vec<File>,
    refs: Vec<RefMove>,
    pub sel: usize,
    pub diff: Option<Diff>,
}

impl Changes {
    pub fn open(store: &Store, session: &str, view: &View) -> Result<Self> {
        let recorder = db::load(&store.conn, session)?.recorder;
        let (mut files, mut refs) = (Vec::<File>::new(), Vec::<RefMove>::new());
        let mut events: Vec<_> = view.turns.iter().flat_map(|turn| turn.events.iter().map(move |event| (turn, event))).filter(|(_, event)| event.kind == Kind::Changes).collect();
        events.sort_by_key(|(_, event)| event.id);
        for (turn, event) in events {
            let role = view.title_in(Some(turn), event.role.as_deref().unwrap_or_default());
            // Earlier versions also listed files outside git, whose contents are not used any more.
            for file in listed(&event.payload["files"])?.into_iter().filter(|file| recorder.holds(&file.path)) {
                let by = (event.parent.unwrap_or_default(), role.clone(), event.at, file);
                match files.iter_mut().find(|known| known.path == by.3.path) {
                    Some(known) => known.by.push(by),
                    None => files.push(File { path: by.3.path.clone(), by: vec![by] }),
                }
            }
            for moved in serde_json::from_value::<Vec<RefMove>>(event.payload["refs"].clone())? {
                match refs.iter_mut().find(|known| known.name == moved.name) {
                    Some(known) => known.to = moved.to,
                    None => refs.push(moved),
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Self { recorder: Arc::new(recorder), scan: Arc::default(), files, refs, sel: 0, diff: None })
    }

    /// The same view after the crew went on.
    pub fn renewed(&mut self, store: &Store, session: &str, view: &View) -> Result<()> {
        let new = Self::open(store, session, view)?;
        let (sel, diff) = (self.sel, self.diff.take());
        *self = Self { sel, diff, scan: self.scan.clone(), ..new };
        Ok(())
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if !self.files.is_empty() {
            rows.push(Row::Title("Files", self.files.len()));
            rows.extend((0..self.files.len()).map(Row::File));
        }
        if !self.refs.is_empty() {
            if !rows.is_empty() { rows.push(Row::Gap); }
            rows.push(Row::Title("Refs", 0));
        }
        rows.extend((0..self.refs.len()).map(Row::Ref));
        rows
    }

    /// The files, by the row each stands in.
    fn choices(&self) -> Vec<(usize, usize)> {
        self.rows().into_iter().enumerate().filter_map(|(row, what)| if let Row::File(at) = what { Some((row, at)) } else { None }).collect()
    }

    /// No file has a diff to show.
    pub fn is_empty(&self) -> bool { self.files.is_empty() }

    pub fn step(&mut self, down: bool) {
        let last = self.choices().len().saturating_sub(1);
        self.sel = if down { (self.sel + 1).min(last) } else { self.sel.min(last).saturating_sub(1) };
    }

    fn chosen(&self) -> Option<&File> { self.files.get(self.sel.min(self.files.len().saturating_sub(1))) }

    /// The chosen file on the disk.
    pub fn path(&self) -> Option<PathBuf> {
        let path = self.diff.as_ref().map(|diff| &diff.path).or_else(|| self.chosen().map(|file| &file.path))?;
        Some(self.recorder.project().join(path))
    }

    /// Shows the diff of the chosen file.
    pub fn enter(&mut self, shown: impl Fn(&Path) -> String) -> Result<()> {
        let Some(file) = self.chosen() else { return Ok(()) };
        let (title, path, of) = (shown(&file.path), file.path.clone(), file.path.clone());
        let turns: Vec<_> = file.by.iter().map(|(turn, role, when, _)| (*turn, role.clone(), *when)).collect();
        let (recorder, scan) = (self.recorder.clone(), self.scan.clone());
        let (send, pending) = mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            for (turn, role, when) in turns {
                let part = recorder.diff_with_scan(&scan, Some(turn), Some(&path), 0, DIFF + 1).map(|text| {
                    let mut lines = vec![Line::styled(made(&role, when), bold())];
                    lines.extend(Self::text(&text, &path));
                    lines
                });
                // Esc or another file drops the receiver.
                if send.send(part).is_err() { break; }
            }
        })?;
        self.diff = Some(Diff { title, path: of, lines: Vec::new(), pending });
        Ok(())
    }

    pub fn poll(&mut self) {
        let Some(diff) = &mut self.diff else { return };
        for part in diff.pending.try_iter() {
            match part {
                Ok(lines) => diff.lines.extend(lines),
                Err(error) => diff.lines.push(Line::styled(format!("{error:#}"), warn())),
            }
        }
    }

    fn text(text: &str, path: &Path) -> Vec<Line<'static>> {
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
        lines
    }

    /// The list in rows, with the number of the choice each holds and the chosen row.
    pub fn lines(&self, shown: impl Fn(&Path) -> String, width: usize) -> (Vec<(Line<'static>, Option<usize>)>, usize) {
        let rows = self.rows();
        if rows.is_empty() {
            let none = if self.recorder.in_git() { "No files have been changed here." } else { "This folder is not in a git repository, so frag follows no changes here." };
            return (vec![(Line::styled(none, dim()), None)], 0);
        }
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
        let sum = |count: fn(&ChangedFile) -> u32| all().map(count).sum::<u32>();
        let right = vec![Span::styled(format!("+{}", sum(|file| file.added)), theme::added()), Span::raw(" "),
            Span::styled(format!("−{}", sum(|file| file.removed)), theme::removed())];
        let room = width.saturating_sub(7 + right.iter().map(Span::width).sum::<usize>());
        let left = vec![mark, Span::styled(format!("{status}  "), warn()), Span::raw(truncate_left(&shown(&file.path), room))];
        spread(left, right, width)
    }

    /// How the paths read: from the project's folder, else from the home folder.
    pub fn project(&self) -> PathBuf { self.recorder.project().to_owned() }
}

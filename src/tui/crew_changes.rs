//! What the crew changed, over all its turns: files with their diff, and moved refs.

use super::code::{self, Lang, Reader};
use super::crew_detail::made;
use super::crew_chosen::Chosen;
use super::crew_list::{self, MARK, Row};
use super::theme::{self, accent, bold, dim, plain, warn};
use super::ui::{head_fit, plural, truncate_left};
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
use unicode_width::UnicodeWidthStr;

/// Bytes of one diff.
const DIFF: usize = 256 << 10;

struct File {
    path: PathBuf,
    /// In each turn that changed it: the turn, its role and time.
    by: Vec<(i64, String, i64, ChangedFile)>,
}

impl File {
    /// Lines added and removed, over all turns.
    fn counts(&self) -> (u32, u32) { self.by.iter().fold((0, 0), |sum, by| (sum.0 + by.3.added, sum.1 + by.3.removed)) }

    /// What became of it, unless it was only changed. Created by the crew and changed later is still new.
    fn what(&self) -> &'static str {
        match (self.by.first().map(|by| by.3.status), self.by.last().map(|by| by.3.status)) {
            (_, Some('D')) => "deleted",
            (Some('A'), _) | (_, Some('A')) => "new",
            _ => "",
        }
    }
}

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
    /// The files, then the refs.
    pub sel: Chosen,
    pub diff: Option<Diff>,
}

impl Changes {
    pub fn open(store: &Store, session: &str, view: &View) -> Result<Self> {
        let recorder = db::load(&store.conn, session)?.recorder;
        let (mut files, mut refs) = (Vec::<File>::new(), Vec::<RefMove>::new());
        let mut events: Vec<_> = view.turns.iter().flat_map(|turn| turn.events.iter().map(move |event| (turn, event))).filter(|(_, event)| event.kind == Kind::Changes).collect();
        events.sort_by_key(|(_, event)| event.id);
        for (turn, event) in events {
            let role = view.title_at(Some(turn), event);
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
        Ok(Self { recorder: Arc::new(recorder), scan: Arc::default(), files, refs, sel: Chosen::default(), diff: None })
    }

    /// The same view after the crew went on.
    pub fn renewed(&mut self, store: &Store, session: &str, view: &View) -> Result<()> {
        let new = Self::open(store, session, view)?;
        let (sel, diff) = (std::mem::take(&mut self.sel), self.diff.take());
        *self = Self { sel, diff, scan: self.scan.clone(), ..new };
        Ok(())
    }

    /// The chosen entry has no diff to show.
    pub fn is_empty(&self) -> bool { self.chosen().is_none() }

    pub fn entries(&self) -> usize { self.files.len() + self.refs.len() }

    /// What tells the entries apart. No path of a file begins like a ref.
    pub fn names(&self) -> Vec<String> {
        self.files.iter().map(|file| file.path.to_string_lossy().into_owned()).chain(self.refs.iter().map(|moved| format!("ref {}", moved.name))).collect()
    }

    pub fn step(&mut self, down: bool) { let names = self.names(); self.sel.step(&names, down); }

    /// The chosen file. A ref has no diff.
    fn chosen(&self) -> Option<&File> { self.files.get(self.sel.now(&self.names())?) }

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

    /// The files, then the refs that moved, and the chosen entry.
    pub fn rows(&mut self, shown: impl Fn(&Path) -> String, width: usize) -> (Vec<Row>, usize) {
        let names = self.names();
        let sel = self.sel.shown(&names);
        let files: Vec<_> = self.files.iter().map(|file| {
            let (added, removed) = file.counts();
            (shown(&file.path), format!("+{added}"), format!("−{removed}"), file.what())
        }).collect();
        let widest = |sizes: &mut dyn Iterator<Item = usize>| sizes.max().unwrap_or(0);
        let (added, removed) = (widest(&mut files.iter().map(|file| file.1.width())), widest(&mut files.iter().map(|file| file.2.width())));
        let what = widest(&mut files.iter().map(|file| file.3.len()));
        let room = width.saturating_sub(MARK + 2 + added + 1 + removed + if what > 0 { what + 2 } else { 0 } + 1);
        let paths = widest(&mut files.iter().map(|file| file.0.width())).min(room);
        let mut rows: Vec<Row> = files.into_iter().enumerate().map(|(at, (path, plus, minus, what))| {
            let path = truncate_left(&path, room);
            let gap = " ".repeat(paths.saturating_sub(path.width()) + 2 + added - plus.width());
            Row::of(at, vec![Span::styled(path, crew_list::name(at == sel, plain())), Span::raw(gap), Span::styled(plus, theme::added()), Span::raw(" ".repeat(1 + removed - minus.width())),
                Span::styled(minus, theme::removed()), Span::styled(format!("  {what}"), dim())])
        }).collect();
        rows.extend(self.refs.iter().enumerate().map(|(at, moved)| {
            let side = |id: &Option<String>| id.as_deref().map_or("none".into(), |id| id.chars().take(7).collect::<String>());
            let at = self.files.len() + at;
            Row::of(at, vec![Span::styled(head_fit(&format!("{}  {} → {}", printable(&moved.name), side(&moved.from), side(&moved.to)), width.saturating_sub(MARK + 1)), crew_list::name(at == sel, dim()))])
        }));
        (rows, sel)
    }

    /// What the list is about: `4 files · +387 −6`, or why there is nothing.
    pub fn about(&self) -> String {
        if self.files.is_empty() && self.refs.is_empty() {
            return if self.recorder.in_git() { "no files have been changed here" } else { "this folder is not in a git repository, so frag follows no changes here" }.into();
        }
        let (added, removed) = self.files.iter().map(File::counts).fold((0, 0), |sum, file| (sum.0 + file.0, sum.1 + file.1));
        format!("{} · +{added} −{removed}", plural(self.files.len(), "file", "files"))
    }

    /// How the paths read: from the project's folder, else from the home folder.
    pub fn project(&self) -> PathBuf { self.recorder.project().to_owned() }
}

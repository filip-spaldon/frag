//! The folder search of a new session. It works like fzf-tab: what is typed filters the folders behind the last `/` and
//! those the user has worked in, letter by letter, and `/` goes on inside the chosen one.

use super::app::folder_path;
use crate::cli::home_rel;
use crate::config::Paths;
use crate::crew::mentions;
use std::path::Path;

/// A folder of an earlier session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recent {
    pub path: String,
    pub branch: String,
    /// The last work there. None: the folder frag was started in.
    pub at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Recent(usize),
    Folder,
    /// It does not exist yet.
    New,
}

/// One row of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// With `~` for the home folder, without a `/` at its end.
    pub path: String,
    /// The letters of it that were typed, counted in characters.
    pub hits: Vec<usize>,
    pub what: What,
}

#[derive(Clone, Debug, Default)]
pub struct FolderList {
    pub recents: Vec<Recent>,
    pub found: Vec<Found>,
    /// The chosen row.
    pub at: usize,
    /// The user chose the row, not the search.
    pub(super) moved: bool,
    /// What is typed names something that is no folder.
    pub is_file: bool,
    /// The folders that were read last: each letter looks through them again, and only another `/` reads the disk.
    listings: Vec<mentions::Listing>,
}

impl FolderList {
    /// The folders for what is typed. Without a text these are the ones of earlier sessions, with `chosen` marked.
    pub fn search(&mut self, typed: &str, chosen: &str, cwd: &Path, paths: &Paths) {
        (self.at, self.moved, self.is_file) = (0, false, false);
        let typed = typed.trim();
        if typed.is_empty() {
            self.listings.clear();
            self.found = self.recents.iter().enumerate().map(|(n, recent)| Found { path: recent.path.clone(), hits: Vec::new(), what: What::Recent(n) }).collect();
            match self.found.iter().position(|found| found.path == chosen) {
                Some(at) => self.at = at,
                None => {
                    let what = if folder_path(&paths.home, chosen).is_some_and(|path| path.is_dir()) { What::Folder } else { What::New };
                    self.found.insert(0, Found { path: chosen.into(), hits: Vec::new(), what });
                }
            }
            return;
        }
        let shown = |folder: &Path| home_rel(paths, &folder.to_string_lossy());
        let pattern = match typed {
            "~" => "~/".to_string(),
            _ if typed.starts_with("~/") || !typed.contains('/') => typed.to_string(),
            _ if typed.starts_with('/') => home_rel(paths, typed),
            _ => format!("{}/{typed}", shown(cwd).trim_end_matches('/')),
        };
        let (folder, name) = pattern.split_at(mentions::folder_of(&pattern).len());
        // A name alone can be in the folder frag was started in, or at home.
        let folders = if folder.is_empty() { vec![format!("{}/", shown(cwd).trim_end_matches('/')), "~/".into()] } else { vec![folder.to_string()] };
        let mut all: Vec<(String, What)> = self.recents.iter().enumerate().map(|(n, recent)| (recent.path.clone(), What::Recent(n))).collect();
        self.listings.retain(|listing| folders.contains(&listing.folder));
        for folder in &folders {
            if !self.listings.iter().any(|listing| listing.folder == *folder) { self.listings.push(mentions::list(folder, cwd, &paths.home)); }
        }
        for listing in &self.listings {
            let folder = &listing.folder;
            all.extend(listing.folders().filter(|known| !known.starts_with('.') || name.starts_with('.')).map(|known| (format!("{folder}{known}"), What::Folder)));
        }
        let (mut found, mut seen): (Vec<(i32, Found)>, _) = (Vec::new(), std::collections::HashSet::new());
        for (path, what) in all {
            if !seen.insert(path.clone()) { continue; }
            let Some((score, mut hits)) = fuzzy(&pattern, &path) else { continue };
            // The folder everything is in tells nothing.
            if path.starts_with(folder) { hits.retain(|at| *at >= folder.chars().count()); }
            found.push((score + if matches!(what, What::Recent(_)) { USED } else { 0 }, Found { path, hits, what }));
        }
        found.sort_by_cached_key(|(score, found)| (-score, found.path.chars().count(), found.path.clone()));
        self.found = found.into_iter().map(|(_, found)| found).collect();
        let Some(whole) = (if folder.is_empty() { Some(cwd.join(typed)) } else { folder_path(&paths.home, &pattern) }) else { return };
        let path = shown(&whole);
        if whole.is_dir() {
            // What is written out comes first, also when it is hidden.
            let known = self.found.iter().position(|found| found.path == path).map(|at| self.found.remove(at));
            self.found.insert(0, known.unwrap_or(Found { path, hits: Vec::new(), what: What::Folder }));
        } else if whole.symlink_metadata().is_ok() {
            self.is_file = true;
        } else {
            self.found.push(Found { path, hits: Vec::new(), what: What::New });
        }
    }

    pub fn chosen(&self) -> Option<&Found> { self.found.get(self.at) }

    pub fn step(&mut self, down: bool) {
        let Some(last) = self.found.len().checked_sub(1) else { return };
        self.moved = true;
        self.at = if down { if self.at >= last { 0 } else { self.at + 1 } } else { self.at.checked_sub(1).unwrap_or(last) };
    }

    /// What `/` makes of the text: it goes on in the chosen folder. None: it is only a letter.
    pub fn inside_chosen(&self, typed: &str, home: &Path) -> Option<String> {
        let written = typed.trim().is_empty() || typed.trim() == "~" || typed.contains('/') && folder_path(home, typed).is_some_and(|path| path.is_dir());
        if written && !self.moved { return None; }
        self.chosen().filter(|found| found.what != What::New).map(|found| format!("{}/", found.path.trim_end_matches('/')))
    }

    /// The rows that show when there is room for `room`: the chosen one is among them.
    pub fn window(&self, room: usize) -> std::ops::Range<usize> {
        let from = (self.at + 1).saturating_sub(room);
        from..(from + room).min(self.found.len())
    }
}

/// How much more a folder counts in which the user has worked.
const USED: i32 = 12;
/// A letter that fits; at the start of a word; right behind the one before.
const LETTER: i32 = 16;
const WORD: i32 = 8;
const NEXT: i32 = 10;
/// A gap between two letters, and each further one it skips.
const GAP: i32 = 3;

/// How well the letters of `typed` are in `text` in their order, whatever the case, and where. None when one is missing.
fn fuzzy(typed: &str, text: &str) -> Option<(i32, Vec<usize>)> {
    let small = |text: &str| -> Vec<char> { text.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect() };
    let (typed, own, text) = (small(typed), text.chars().collect::<Vec<_>>(), small(text));
    if typed.is_empty() || typed.len() > text.len() { return None; }
    let starts = |at: usize| at == 0 || !own[at - 1].is_alphanumeric() || own[at].is_uppercase() && own[at - 1].is_lowercase();
    // The best score with this letter on each place, and the place of the letter before it.
    let mut rows: Vec<Vec<Option<(i32, usize)>>> = Vec::with_capacity(typed.len());
    for (n, letter) in typed.iter().enumerate() {
        let mut row = vec![None; text.len()];
        // The best end of the letters before, with the gap up to here taken off.
        let mut far: Option<(i32, usize)> = None;
        for at in n..text.len() {
            let before = if n == 0 { Some((0, 0)) } else {
                far = far.map(|(score, from)| (score - 1, from));
                if let Some((score, _)) = at.checked_sub(2).and_then(|from| rows[n - 1][from]) && far.is_none_or(|(best, _)| score - GAP > best) { far = Some((score - GAP, at - 2)); }
                let near = at.checked_sub(1).and_then(|from| rows[n - 1][from].map(|(score, _)| (score + NEXT, from)));
                match (near, far) { (Some(near), Some(far)) => Some(if near.0 >= far.0 { near } else { far }), (near, far) => near.or(far) }
            };
            if text[at] == *letter { row[at] = before.map(|(score, from)| (score + LETTER + if starts(at) { WORD } else { 0 }, from)); }
        }
        rows.push(row);
    }
    let (score, mut at) = rows.last()?.iter().enumerate().filter_map(|(at, cell)| cell.map(|(score, _)| (score, at))).max_by_key(|(score, at)| (*score, std::cmp::Reverse(*at)))?;
    let mut hits = vec![0; typed.len()];
    for n in (0..typed.len()).rev() {
        hits[n] = at;
        at = rows[n][at]?.1;
    }
    Some((score, hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(folders: &[&str], recents: &[&str]) -> (tempfile::TempDir, Paths, FolderList) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        for folder in folders { std::fs::create_dir_all(paths.home.join(folder)).unwrap(); }
        let recents = recents.iter().map(|path| Recent { path: path.to_string(), ..Recent::default() }).collect();
        (dir, paths, FolderList { recents, ..FolderList::default() })
    }

    fn found(list: &mut FolderList, paths: &Paths, typed: &str) -> Vec<String> {
        list.search(typed, "~", &paths.home.clone(), paths);
        list.found.iter().map(|found| if found.what == What::New { format!("+{}", found.path) } else { found.path.clone() }).collect()
    }

    #[test]
    fn letters_fit_in_their_order_and_words_count_more() {
        assert!(fuzzy("fgr", "~/frag").is_none() && fuzzy("", "~/frag").is_none());
        let score = |typed: &str, text: &str| fuzzy(typed, text).unwrap().0;
        assert!(score("frag", "~/frag") > score("frag", "~/f-r-a-g"));
        assert!(score("ws", "~/web-shop") > score("ws", "~/news"));
        assert_eq!(fuzzy("PF", "~/Projects/frag").unwrap().1, [2, 11]);
        assert_eq!(fuzzy("app", "~/a-p/app").unwrap().1, [6, 7, 8]);
    }

    #[test]
    fn typing_filters_the_folder_and_the_recent_ones() {
        let (_dir, paths, mut l) = list(&["Projects/frag/src", "Projects/flea", "Projects/api", "Work", ".config/hypr"], &["~/Projects/frag", "~/Work"]);
        std::fs::write(paths.home.join("Projects/frogs.txt"), "").unwrap();
        assert_eq!(found(&mut l, &paths, ""), ["~", "~/Projects/frag", "~/Work"]);
        // Letters from anywhere in the path of a recent one.
        assert_eq!(found(&mut l, &paths, "pfr"), ["~/Projects/frag", "+~/pfr"]);
        assert_eq!(found(&mut l, &paths, "~/Projects/f"), ["~/Projects/frag", "~/Projects/flea", "+~/Projects/f"]);
        assert_eq!(l.found[1].hits, [11], "only what stands behind the folder");
        assert_eq!(found(&mut l, &paths, "~/Projects/fea"), ["~/Projects/flea", "+~/Projects/fea"]);
        // Written out, it is the first; with a `/` its folders follow.
        assert_eq!(found(&mut l, &paths, "~/Projects/api"), ["~/Projects/api"]);
        assert_eq!(found(&mut l, &paths, "~/Projects/frag/"), ["~/Projects/frag", "~/Projects/frag/src"]);
        // Hidden ones need their dot.
        assert_eq!(found(&mut l, &paths, "~/con"), ["+~/con"]);
        assert_eq!(found(&mut l, &paths, "~/.con"), ["~/.config", "+~/.con"]);
        // From where frag was started.
        assert_eq!(found(&mut l, &paths, "Projects/ap"), ["~/Projects/api", "+~/Projects/ap"]);
    }

    #[test]
    fn a_folder_that_is_not_there_can_be_made_but_not_over_a_file() {
        let (_dir, paths, mut l) = list(&["Work"], &[]);
        std::fs::write(paths.home.join("Work/notes"), "").unwrap();
        assert_eq!(found(&mut l, &paths, "~/Work/new/one"), ["+~/Work/new/one"]);
        assert_eq!(found(&mut l, &paths, "~/Work/new/one/"), ["+~/Work/new/one"]);
        assert!(found(&mut l, &paths, "~/Work/notes").is_empty() && l.is_file);
        assert_eq!(found(&mut l, &paths, "plan"), ["+~/plan"]);
    }

    #[test]
    fn a_slash_goes_into_the_chosen_folder() {
        let (_dir, paths, mut l) = list(&["Projects/frag", "Projects/flea"], &["~/Projects/frag"]);
        let mut into = |typed: &str, steps: usize| {
            found(&mut l, &paths, typed);
            for _ in 0..steps { l.step(true); }
            l.inside_chosen(typed, &paths.home)
        };
        assert_eq!(into("fr", 0).as_deref(), Some("~/Projects/frag/"));
        // An absolute path, the home folder, or a path as it is written.
        assert_eq!([into("", 0), into("~", 0), into("~/Projects", 0)], [None, None, None]);
        assert_eq!(into("", 1).as_deref(), Some("~/Projects/frag/"));
        assert_eq!(into("~/new", 0), None, "a new one has nothing in it");
        found(&mut l, &paths, "~/Projects/f");
        l.step(false);
        assert_eq!(l.chosen().unwrap().what, What::New, "it goes round");
        assert_eq!(l.window(2), 1..3);
    }
}

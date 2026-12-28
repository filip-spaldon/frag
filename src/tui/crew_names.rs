//! The list behind an `@` in the crew's line: skills, files and folders.

use crate::crew::commands::Skills;
use crate::crew::mentions::{self, Entry, Listing, Word};

pub(super) struct Names {
    /// Which list the answers of threads are for.
    pub epoch: u64,
    pub dismissed: bool,
    word: Word,
    /// The entry the user went to. Without one, enter takes the first, unless the word is whole.
    chosen: Option<String>,
    /// Of the agent's protocol while it runs.
    live: Option<Skills>,
    folders: Option<Skills>,
    listing: Option<Listing>,
    asked: Option<String>,
    entries: Vec<Entry>,
}

impl Names {
    pub fn new(epoch: u64, word: Word) -> Self {
        Self { epoch, dismissed: false, word, chosen: None, live: None, folders: None, listing: None, asked: None, entries: Vec::new() }
    }

    pub fn is_for(&self, word: &Word) -> bool { self.word.start == word.start }

    /// The word as it stands now. Gives the folder to read when that is another one.
    pub fn typed(&mut self, word: Word, live: Option<Skills>) -> Option<String> {
        if self.word != word { self.chosen = None; }
        (self.word, self.live) = (word, live);
        let folder = mentions::folder_of(&self.word.name);
        let new = (self.asked.as_deref() != Some(folder)).then(|| folder.to_owned());
        if new.is_some() { self.asked.clone_from(&new); }
        self.renew();
        new
    }

    pub fn skills(&mut self, skills: Skills) {
        self.folders = Some(skills);
        self.renew();
    }

    pub fn listed(&mut self, listing: Listing) {
        if self.asked.as_ref() != Some(&listing.folder) { return; }
        self.listing = Some(listing);
        self.renew();
    }

    fn renew(&mut self) {
        let skills: Vec<&Skills> = self.live.iter().chain(&self.folders).collect();
        self.entries = mentions::entries(&self.word.name, &skills, self.listing.as_ref());
    }

    pub fn entries(&self) -> &[Entry] { &self.entries }

    pub fn loading(&self) -> bool {
        self.folders.is_none() || self.listing.as_ref().map(|listing| &listing.folder) != self.asked.as_ref()
    }

    /// Something to choose, or the user has only typed the `@`.
    pub fn has_list(&self) -> bool { !self.dismissed && (!self.entries.is_empty() || self.word.name.is_empty()) }

    pub fn marked(&self) -> usize {
        self.chosen.as_ref().and_then(|name| self.entries.iter().position(|entry| entry.name == *name)).unwrap_or(0)
    }

    /// Enter takes the marked entry; else the word says all already.
    pub fn takes(&self) -> bool {
        !self.entries.is_empty() && (self.chosen.is_some() || !mentions::is_whole(&self.word.name, &self.entries))
    }

    pub fn choose(&mut self, name: String) { self.chosen = Some(name); }

    pub fn step(&mut self, down: bool) {
        let at = self.marked();
        let next = if self.chosen.is_none() && down && !self.takes() { 0 } else if down { at + 1 } else { at.saturating_sub(1) };
        if let Some(entry) = self.entries.get(next.min(self.entries.len().saturating_sub(1))) { self.chosen = Some(entry.name.clone()); }
    }

    /// Where the word begins and what replaces it. `into`: the user goes on in a folder.
    pub fn take(&self, into: bool) -> Option<(usize, String)> { Some((self.word.start, self.entries.get(self.marked())?.text(into))) }
}

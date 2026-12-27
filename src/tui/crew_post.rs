//! What is on its way to a crew, and what did not get there. It belongs to the crew: a window that closes leaves it behind.

use crate::crew::db::{Command, Decision};
use crate::crew::images::numbered;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;

/// A text of the user that nobody got.
#[derive(Default)]
pub(super) struct Draft {
    pub text: String,
    /// The question it says no to. It is no answer to another one, and no message.
    pub refuses: Option<i64>,
    /// It is a message whatever it begins with, no command.
    pub literal: bool,
    /// What the marks in the text stand for.
    pub images: BTreeMap<usize, PathBuf>,
    /// The long texts that were pasted, by their number, each with its mark.
    pub texts: BTreeMap<usize, (String, String)>,
}

impl Draft {
    /// What the user typed of a command, if anything. `typed`: the line of a slash command.
    fn of(command: Command, typed: Option<String>) -> Option<Self> {
        // The images are in the command alone.
        let typed = typed.filter(|_| !matches!(&command, Command::Next { images, .. } if !images.is_empty()));
        if let Some(text) = typed { return Some(Self { text, ..Self::default() }); }
        match command {
            Command::Message(text) => Some(Self { literal: text.starts_with('/'), text, ..Self::default() }),
            Command::Images { text, images, numbers } => Some(Self { literal: text.starts_with('/'), images: numbered(&text, &images, &numbers).into_iter().collect(), text, ..Self::default() }),
            Command::Next { text, images, numbers } => Some(Self { images: numbered(&text, &images, &numbers).into_iter().collect(), text: format!("/next {text}"), ..Self::default() }),
            Command::RunCommand { typed: Some(text), .. } => Some(Self { text, ..Self::default() }),
            Command::Decide { request, decision: Decision::Deny { reason }, .. } if !reason.is_empty() => Some(Self { text: reason, refuses: Some(request), ..Self::default() }),
            _ => None,
        }
    }
}

/// A command for the crew, or none when it only needs its process.
pub(super) struct Outgoing {
    pub command: Option<Command>,
    /// The slash command the user wrote for it.
    pub typed: Option<String>,
    /// The number it had when its process went before it took it.
    pub lost: Option<i64>,
}

/// A command that is in the database.
pub(super) struct Sent {
    pub id: i64,
    pub command: Command,
    pub typed: Option<String>,
}

#[derive(Default)]
pub(super) struct Post {
    /// Waits for the one before it, is on its way, is in the database but not done.
    pub queue: VecDeque<Outgoing>,
    pub under_way: Option<Option<Command>>,
    pub sent: Vec<Sent>,
    /// What was not sent, oldest first. Each stands in the line again once that is empty.
    pub kept: VecDeque<Draft>,
    /// The line of a window that was left.
    pub line: Option<Draft>,
    /// No window looked after it for a while: what no process took is not sent behind the user's back.
    pub left: bool,
}

impl Post {
    pub fn give_back(&mut self, command: Option<Command>, typed: Option<String>) { self.kept.extend(command.and_then(|command| Draft::of(command, typed))); }

    /// The commands the crew has not done yet.
    pub fn pending(&self) -> impl DoubleEndedIterator<Item = &Command> {
        self.sent.iter().map(|sent| &sent.command).chain(self.under_way.iter().flatten())
            .chain(self.queue.iter().filter_map(|out| out.command.as_ref()))
    }
}

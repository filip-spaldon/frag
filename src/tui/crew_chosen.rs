//! The chosen entry of a list that can change while it is shown, by another window or by itself.

/// Its name says which one it is. Its place only says which one is next to it once it is gone.
#[derive(Default)]
pub(super) struct Chosen {
    at: usize,
    name: Option<String>,
}

impl Chosen {
    /// The entry of this name.
    pub fn named(name: &str) -> Self { Self { at: 0, name: Some(name.to_owned()) } }

    /// What tells it apart, once it was drawn or chosen.
    pub fn name(&self) -> Option<&str> { self.name.as_deref() }

    /// The place it has now. None: it has gone since the list was drawn, and nothing is chosen until it is drawn again.
    pub fn now(&self, names: &[String]) -> Option<usize> {
        match &self.name {
            Some(chosen) => names.iter().position(|name| name == chosen),
            None => (self.at < names.len()).then_some(self.at),
        }
    }

    /// The place to draw: the one beside it when it has gone.
    pub fn shown(&mut self, names: &[String]) -> usize {
        let at = self.now(names).unwrap_or(self.at.min(names.len().saturating_sub(1)));
        self.set(names, at);
        at
    }

    pub fn step(&mut self, names: &[String], down: bool) {
        let at = self.shown(names);
        self.set(names, if down { (at + 1).min(names.len().saturating_sub(1)) } else { at.saturating_sub(1) });
    }

    /// Whether it was the chosen one already.
    pub fn click(&mut self, names: &[String], at: usize) -> bool {
        let before = self.now(names);
        self.set(names, at);
        before == Some(at)
    }

    fn set(&mut self, names: &[String], at: usize) { (self.at, self.name) = (at, names.get(at).cloned()); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_that_goes_hands_nothing_on_until_the_list_is_drawn() {
        let names = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let mut chosen = Chosen::default();
        assert_eq!(chosen.now(&names("a b c")), Some(0));
        chosen.step(&names("a b c"), true);
        // It moves with its name.
        assert_eq!((chosen.now(&names("b c")), chosen.now(&names("a c"))), (Some(0), None));
        assert_eq!((chosen.shown(&names("a c")), chosen.now(&names("a c"))), (1, Some(1)));
        assert!(chosen.click(&names("a c"), 1) && !chosen.click(&names("a c"), 0));
        assert_eq!((chosen.now(&[]), chosen.shown(&[])), (None, 0));
    }
}

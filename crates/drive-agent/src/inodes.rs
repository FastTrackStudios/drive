//! Inode numbers for a file system whose files are named by path (the
//! mount's `Devices/` and its adopted folders).
//!
//! The kernel counts the entries it is handed (a lookup, a mkdir, a
//! create) and gives them back with `forget`. A number it holds none of
//! is let go: on its last forget, or, for numbers only listed (a
//! directory listing hands out numbers the kernel never holds), once too
//! many of them pile up. Numbers are never handed out twice, so one the
//! kernel still holds never comes to name another path.
//!
//! Before this, every path either side ever named stayed for the life of
//! the mount: a program walking `Devices/` round a symlink loop (a Wine
//! prefix's `z: -> /`) grew the agent by gigabytes a minute until the
//! machine ran out of swap.

use std::collections::HashMap;

/// Numbers only listed (never handed in an entry) kept before they are
/// let go.
pub(crate) const UNHELD_MAX: usize = 100_000;

pub(crate) struct PathInodes {
    by_ino: HashMap<u64, String>,
    by_path: HashMap<String, u64>,
    /// The kernel's lookup count per number (absent: none).
    held: HashMap<u64, u64>,
    next: u64,
    /// Never let go (the side's top folder).
    pinned: Option<u64>,
    unheld_max: usize,
}

impl PathInodes {
    /// Numbers from `first` up.
    pub(crate) fn new(first: u64) -> PathInodes {
        PathInodes {
            by_ino: HashMap::new(),
            by_path: HashMap::new(),
            held: HashMap::new(),
            next: first,
            pinned: None,
            unheld_max: UNHELD_MAX,
        }
    }

    /// Numbers after `root`, which is `path` and is never let go.
    pub(crate) fn with_root(root: u64, path: &str) -> PathInodes {
        let mut t = PathInodes::new(root + 1);
        t.by_ino.insert(root, path.to_string());
        t.by_path.insert(path.to_string(), root);
        t.pinned = Some(root);
        t
    }

    #[cfg(test)]
    pub(crate) fn with_unheld_max(mut self, n: usize) -> PathInodes {
        self.unheld_max = n;
        self
    }

    /// The number of `path`, for a listing: the kernel does not hold it.
    pub(crate) fn ino(&mut self, path: &str) -> u64 {
        if let Some(i) = self.by_path.get(path) {
            return *i;
        }
        if self.by_ino.len().saturating_sub(self.held.len()) >= self.unheld_max {
            self.prune();
        }
        let i = self.next;
        self.next += 1;
        self.by_ino.insert(i, path.to_string());
        self.by_path.insert(path.to_string(), i);
        i
    }

    /// The number of `path`, handed to the kernel in an entry reply (which
    /// it counts as one lookup, until it forgets it).
    pub(crate) fn looked_up(&mut self, path: &str) -> u64 {
        let i = self.ino(path);
        if self.pinned != Some(i) {
            *self.held.entry(i).or_default() += 1;
        }
        i
    }

    pub(crate) fn path(&self, ino: u64) -> Option<&str> {
        self.by_ino.get(&ino).map(String::as_str)
    }

    /// The kernel gives back `n` lookups of `ino`; at none left, it goes.
    pub(crate) fn forget(&mut self, ino: u64, n: u64) {
        let Some(c) = self.held.get_mut(&ino) else {
            return;
        };
        *c = c.saturating_sub(n);
        if *c > 0 {
            return;
        }
        self.held.remove(&ino);
        if let Some(path) = self.by_ino.remove(&ino)
            && self.by_path.get(&path) == Some(&ino)
        {
            self.by_path.remove(&path);
        }
    }

    /// Let go of every number the kernel holds none of.
    fn prune(&mut self) {
        let (held, pinned) = (&self.held, self.pinned);
        self.by_ino
            .retain(|i, _| held.contains_key(i) || pinned == Some(*i));
        let by_ino = &self.by_ino;
        self.by_path.retain(|_, i| by_ino.contains_key(i));
    }

    /// After a rename: every known path under `from` is under `to` (a
    /// number that named `to` before is let go).
    pub(crate) fn moved(&mut self, from: &str, to: &str) {
        let under = format!("{from}/");
        let hit: Vec<(String, u64)> = self
            .by_path
            .iter()
            .filter(|(k, _)| *k == from || k.starts_with(&under))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (old, i) in hit {
            let new = format!("{to}{}", &old[from.len()..]);
            self.by_path.remove(&old);
            if let Some(prev) = self.by_path.insert(new.clone(), i) {
                self.by_ino.remove(&prev);
            }
            self.by_ino.insert(i, new);
        }
    }

    /// How many numbers are kept.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_ino.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_the_kernel_forgets_is_let_go() {
        let mut t = PathInodes::with_root(1, "");
        let a = t.looked_up("a");
        assert_eq!(t.looked_up("a"), a, "one number per path");
        assert_eq!(t.path(a), Some("a"));
        t.forget(a, 1);
        assert_eq!(t.path(a), Some("a"), "still held once");
        t.forget(a, 1);
        assert_eq!(t.path(a), None);
        assert_eq!(t.len(), 1, "only the top is left");
        let again = t.looked_up("a");
        assert_ne!(again, a, "a number is never handed out twice");
    }

    #[test]
    fn the_top_is_never_let_go() {
        let mut t = PathInodes::with_root(7, "");
        assert_eq!(t.looked_up(""), 7);
        t.forget(7, 1);
        assert_eq!(t.path(7), Some(""));
    }

    #[test]
    fn numbers_only_listed_do_not_pile_up() {
        let mut t = PathInodes::with_root(1, "").with_unheld_max(100);
        let kept = t.looked_up("held");
        for i in 0..10_000 {
            t.ino(&format!("listed/{i}"));
        }
        assert!(t.len() <= 102, "{} numbers kept", t.len());
        assert_eq!(t.path(kept), Some("held"), "held numbers stay");
        assert_eq!(t.path(1), Some(""), "and the top");
    }

    #[test]
    fn a_walk_that_is_forgotten_leaves_nothing() {
        // As the kernel does it: each entry looked up, then forgotten once
        // its dentry goes.
        let mut t = PathInodes::new(1 << 61);
        let mut path = String::from("disk");
        let mut walked = Vec::new();
        for _ in 0..1000 {
            path.push_str("/z:");
            walked.push(t.looked_up(&path));
        }
        assert_eq!(t.len(), 1000);
        for i in walked {
            t.forget(i, 1);
        }
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn a_rename_moves_every_path_under_it() {
        let mut t = PathInodes::new(10);
        let a = t.looked_up("x/a");
        let b = t.looked_up("x/a/b");
        let gone = t.looked_up("y/a");
        t.moved("x/a", "y/a");
        assert_eq!(t.path(a), Some("y/a"));
        assert_eq!(t.path(b), Some("y/a/b"));
        assert_eq!(t.path(gone), None, "the name it replaced");
        // The kernel's late forget of the replaced number is harmless.
        t.forget(gone, 1);
        assert_eq!(t.path(a), Some("y/a"));
    }
}

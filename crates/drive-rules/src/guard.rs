//! Loop protection. A file a rule just touched (moved, copied, tagged) is
//! left alone by every rule for [`COOL_MS`]; what a rule made (a copy, a
//! moved file) is never taken by that same rule again, so a rule that
//! copies into a folder it watches cannot feed itself.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How long every rule leaves a just-touched file alone.
pub const COOL_MS: i64 = 10 * 60 * 1000;
/// How long a rule remembers what it made.
pub const MADE_MS: i64 = 30 * 24 * 3600 * 1000;

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Touch {
    pub at: i64,
    pub rule: String,
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Guard {
    /// Item key → the last touch.
    pub touched: BTreeMap<String, Touch>,
    /// `<rule>|<item key>` and `<rule>|<content>` → when the rule made it.
    pub made: BTreeMap<String, i64>,
    /// `<rule>|<item key>` → the file as the rule last handled it (its
    /// content, size and time): unchanged, the rule leaves it alone, so a
    /// copy rule copies a file once, not on every pass.
    #[serde(default)]
    pub done: BTreeMap<String, String>,
    /// `<rule>|<destination>` → the fingerprint of the file the rule
    /// copied there. Kept when [`Guard::forget_handled`] forgets what a
    /// rule handled, so a rule that handles a file again (edited, "Run
    /// now") never makes a second copy of the same file in the same place.
    #[serde(default)]
    pub copied: BTreeMap<String, String>,
}

/// What a file is, for [`Guard::done`]: changed bytes or a new time make
/// it a new file to the rules.
pub fn fingerprint(content: &str, size: u64, modified: i64) -> String {
    format!("{content}:{size}:{modified}")
}

impl Guard {
    /// Why a rule must leave a file alone now, if it must.
    pub fn holds_off(&self, rule: &str, key: &str, content: &str, now: i64) -> Option<String> {
        if let Some(t) = self.touched.get(key)
            && now - t.at < COOL_MS
        {
            return Some(format!(
                "a rule touched it {} s ago (rules leave a file alone for {} min)",
                (now - t.at) / 1000,
                COOL_MS / 60_000
            ));
        }
        let made = |k: &str| {
            self.made
                .get(&format!("{rule}|{k}"))
                .is_some_and(|at| now - at < MADE_MS)
        };
        if made(key) || (!content.is_empty() && made(content)) {
            return Some("this rule made it (a rule never feeds itself)".into());
        }
        None
    }

    /// Whether a rule already handled this file as it is now.
    pub fn handled(&self, rule: &str, key: &str, fingerprint: &str) -> bool {
        self.done
            .get(&format!("{rule}|{key}"))
            .is_some_and(|f| f == fingerprint)
    }

    /// A rule handled a file (as it was then).
    pub fn did(&mut self, rule: &str, key: &str, fingerprint: &str) {
        self.done
            .insert(format!("{rule}|{key}"), fingerprint.to_string());
    }

    pub fn touch(&mut self, rule: &str, key: &str, now: i64) {
        self.touched.insert(
            key.to_string(),
            Touch {
                at: now,
                rule: rule.to_string(),
            },
        );
    }

    /// A rule made a file (its key, and its content when known).
    pub fn made(&mut self, rule: &str, key: &str, content: &str, now: i64) {
        self.touch(rule, key, now);
        self.made.insert(format!("{rule}|{key}"), now);
        if !content.is_empty() {
            self.made.insert(format!("{rule}|{content}"), now);
        }
    }

    /// Whether this rule already copied this file (as it is now) to `to`
    /// (a destination's key, [`crate::eval::Spot::key`]).
    pub fn has_copied(&self, rule: &str, to: &str, fingerprint: &str) -> bool {
        self.copied
            .get(&format!("{rule}|{to}"))
            .is_some_and(|f| f == fingerprint)
    }

    pub fn did_copy(&mut self, rule: &str, to: &str, fingerprint: &str) {
        self.copied
            .insert(format!("{rule}|{to}"), fingerprint.to_string());
    }

    /// A copy was undone: the rule may copy that content again.
    pub fn forget_copies(&mut self, rule: &str, content: &str) {
        if content.is_empty() {
            return;
        }
        let (prefix, of) = (format!("{rule}|"), format!("{content}:"));
        self.copied
            .retain(|k, f| !(k.starts_with(&prefix) && f.starts_with(&of)));
    }

    /// Forget what a rule handled, so it takes every file again (the rule
    /// was edited, or someone asked it to run now). What it made it still
    /// leaves alone ([`Guard::made`]), and a copy already where it would go
    /// is not made twice (the runner checks the destination's content).
    pub fn forget_handled(&mut self, rule: &str) {
        let prefix = format!("{rule}|");
        self.done.retain(|k, _| !k.starts_with(&prefix));
    }

    /// After a whole pass of a rule: what it handled that it did not see
    /// this time (the file is gone, or no longer in its places) is
    /// forgotten. `seen`: the item keys the pass looked at.
    /// `keep`: given an item key, whether to keep it (it was seen, or
    /// it is in a place this pass did not look at).
    pub fn keep_handled(&mut self, rule: &str, keep: impl Fn(&str) -> bool) {
        let prefix = format!("{rule}|");
        self.done
            .retain(|k, _| k.strip_prefix(&prefix).is_none_or(&keep));
    }

    /// Forget what rules that are gone handled (`rules`: every rule there is).
    pub fn keep_rules(&mut self, rules: &[String]) {
        let live = |k: &String| {
            let rule = k.split_once('|').map_or(k.as_str(), |(r, _)| r);
            rules.iter().any(|r| r == rule)
        };
        self.done.retain(|k, _| live(k));
        self.copied.retain(|k, _| live(k));
    }

    /// Forget what no longer matters.
    pub fn prune(&mut self, now: i64) {
        self.touched.retain(|_, t| now - t.at < COOL_MS);
        self.made.retain(|_, at| now - *at < MADE_MS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_touched_file_cools_down() {
        let mut g = Guard::default();
        g.touch("r1", "loc:a:x.wav", 1_000);
        assert!(
            g.holds_off("r2", "loc:a:x.wav", "", 1_000 + 60_000)
                .is_some()
        );
        assert!(
            g.holds_off("r2", "loc:a:x.wav", "", 1_000 + COOL_MS)
                .is_none()
        );
        assert!(g.holds_off("r2", "loc:a:y.wav", "", 2_000).is_none());
    }

    #[test]
    fn a_rule_never_feeds_itself() {
        let mut g = Guard::default();
        g.made("r1", "loc:a:Copies/x.wav", "h1", 0);
        let later = COOL_MS * 3;
        // Long after the cool-down, r1 still leaves its copy alone, by
        // path or by content (a copy of the copy elsewhere)…
        assert!(g.holds_off("r1", "loc:a:Copies/x.wav", "", later).is_some());
        assert!(g.holds_off("r1", "loc:b:other.wav", "h1", later).is_some());
        // …while other rules may take it.
        assert!(
            g.holds_off("r2", "loc:a:Copies/x.wav", "h1", later)
                .is_none()
        );
        g.prune(later);
        assert!(g.touched.is_empty());
        assert_eq!(g.made.len(), 2);
    }

    #[test]
    fn a_handled_file_is_handled_once_until_it_changes() {
        let mut g = Guard::default();
        let f = fingerprint("h", 10, 5);
        assert!(!g.handled("r1", "k", &f));
        g.did("r1", "k", &f);
        assert!(g.handled("r1", "k", &f));
        assert!(!g.handled("r2", "k", &f), "other rules still may");
        assert!(
            !g.handled("r1", "k", &fingerprint("h2", 10, 6)),
            "changed: again"
        );
    }

    #[test]
    fn what_a_rule_handled_is_pruned() {
        let mut g = Guard::default();
        let f = fingerprint("h", 1, 1);
        g.did("r1", "loc:a:x.wav", &f);
        g.did("r1", "loc:a:gone.wav", &f);
        g.did("r2", "loc:a:x.wav", &f);
        g.did("old", "loc:a:x.wav", &f);
        // A whole pass of r1 saw only x.wav: gone.wav is forgotten, other
        // rules' memory is not touched.
        let seen: std::collections::HashSet<String> =
            ["loc:a:x.wav".to_string()].into_iter().collect();
        g.keep_handled("r1", |k| seen.contains(k));
        assert!(g.handled("r1", "loc:a:x.wav", &f));
        assert!(!g.handled("r1", "loc:a:gone.wav", &f));
        assert!(g.handled("r2", "loc:a:x.wav", &f));
        // A rule that is gone: forgotten.
        g.keep_rules(&["r1".into(), "r2".into()]);
        assert!(!g.handled("old", "loc:a:x.wav", &f));
        assert_eq!(g.done.len(), 2);
        // Edited or run now: r1 takes x.wav again; r2 still remembers it,
        // and what r1 made it still never takes.
        g.made("r1", "loc:a:Copies/x.wav", "h", 0);
        g.forget_handled("r1");
        assert!(!g.handled("r1", "loc:a:x.wav", &f));
        assert!(g.handled("r2", "loc:a:x.wav", &f));
        assert!(
            g.holds_off("r1", "loc:a:Copies/x.wav", "", COOL_MS * 2)
                .is_some()
        );
    }

    #[test]
    fn handling_again_never_copies_twice() {
        let mut g = Guard::default();
        let f = fingerprint("h", 1, 1);
        g.did("r1", "loc:a:x.wav", &f);
        g.did_copy("r1", "loc:b:Archive/x.wav", &f);
        g.forget_handled("r1");
        assert!(!g.handled("r1", "loc:a:x.wav", &f), "handled again…");
        assert!(
            g.has_copied("r1", "loc:b:Archive/x.wav", &f),
            "…but not copied again"
        );
        assert!(
            !g.has_copied("r1", "loc:b:Archive/x.wav", &fingerprint("h2", 1, 2)),
            "a changed file is a new file"
        );
        assert!(!g.has_copied("r2", "loc:b:Archive/x.wav", &f));
        // The copy undone: it may be copied again.
        g.forget_copies("r1", "h");
        assert!(!g.has_copied("r1", "loc:b:Archive/x.wav", &f));
        g.did_copy("gone", "loc:b:x", &f);
        g.keep_rules(&["r1".into()]);
        assert!(g.copied.is_empty());
    }
}

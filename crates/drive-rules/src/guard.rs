//! Loop protection. A file a rule just touched (moved, copied, tagged) is
//! left alone by every rule for [`COOL_MS`]; what a rule made (a copy, a
//! moved file) is never taken by that same rule again, so a rule that
//! copies into a folder it watches cannot feed itself.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// How long every rule leaves a just-touched file alone.
pub const COOL_MS: i64 = 10 * 60 * 1000;
/// How long a rule remembers what it made.
pub const MADE_MS: i64 = 30 * 24 * 3600 * 1000;

/// What a run says when it only learned what is there ([`Guard::unsure`]).
pub const LOST: &str = "what this rule did here before was lost, so it left the files already there as they are (Run now takes them)";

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
    /// `<rule>|<item key>` → the content of what the rule made there. Kept
    /// after [`Guard::made`] has expired, for as long as the rule still
    /// sees the file: a rename rule that took what it named itself would
    /// name it again every [`MADE_MS`].
    #[serde(default)]
    pub made_as: BTreeMap<String, String>,
    /// `<rule>|<item key>` → the file as the rule last handled it (its
    /// content, size and time): unchanged, the rule leaves it alone, so a
    /// copy rule copies a file once, not on every pass.
    #[serde(default)]
    pub done: BTreeMap<String, String>,
    /// `<rule>|<destination>|<fingerprint>` → the fingerprint of a file the
    /// rule copied there: one entry per file, as several may want the same
    /// name (`Song A/Kick.wav`, `Song B/Kick.wav`). Older states hold only
    /// the last one, under `<rule>|<destination>`. Kept when [`Guard::forget_handled`] forgets what a
    /// rule handled, so a rule that handles a file again (edited, "Run
    /// now") never makes a second copy of the same file in the same place.
    #[serde(default)]
    pub copied: BTreeMap<String, String>,
    /// Rules whose memory was lost with the runner's state: what they did
    /// before is not known. Such a rule's next live run only learns which
    /// files are there and leaves them ([`Guard::learned`]).
    #[serde(default)]
    pub unsure: BTreeSet<String>,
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
            && cooling(t, now)
        {
            return Some(format!(
                "a rule touched it {} s ago (rules leave a file alone for {} min)",
                (now - t.at).max(0) / 1000,
                COOL_MS / 60_000
            ));
        }
        let made = |k: &str| {
            self.made
                .get(&format!("{rule}|{k}"))
                .is_some_and(|at| now - at < MADE_MS)
        };
        let made_as_it_is = self
            .made_as
            .get(&format!("{rule}|{key}"))
            .is_some_and(|c| c == content);
        if made(key) || made_as_it_is || (!content.is_empty() && made(content)) {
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
        self.made_as
            .insert(format!("{rule}|{key}"), content.to_string());
        if !content.is_empty() {
            self.made.insert(format!("{rule}|{content}"), now);
        }
    }

    /// Whether this rule already copied this file (as it is now) to `to`
    /// (a destination's key, [`crate::eval::Spot::key`]).
    pub fn has_copied(&self, rule: &str, to: &str, fingerprint: &str) -> bool {
        self.copied
            .contains_key(&format!("{rule}|{to}|{fingerprint}"))
            || self
                .copied
                .get(&format!("{rule}|{to}"))
                .is_some_and(|f| f == fingerprint)
    }

    pub fn did_copy(&mut self, rule: &str, to: &str, fingerprint: &str) {
        self.copied.insert(
            format!("{rule}|{to}|{fingerprint}"),
            fingerprint.to_string(),
        );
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

    /// A rule whose memory was lost ([`Guard::unsure`]) acts as any other
    /// from here on: it has seen every file there is now, or a person
    /// edited it or asked it to act.
    pub fn learned(&mut self, rule: &str) {
        self.unsure.remove(rule);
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
        // What it made just now is not indexed yet, so not seen: `made`
        // still has it.
        let made = &self.made;
        self.made_as.retain(|k, _| {
            k.strip_prefix(&prefix)
                .is_none_or(|key| keep(key) || made.contains_key(k))
        });
    }

    /// Forget what rules that are gone handled (`rules`: every rule there is).
    pub fn keep_rules(&mut self, rules: &[String]) {
        let live = |k: &String| {
            let rule = k.split_once('|').map_or(k.as_str(), |(r, _)| r);
            rules.iter().any(|r| r == rule)
        };
        self.done.retain(|k, _| live(k));
        self.copied.retain(|k, _| live(k));
        self.made_as.retain(|k, _| live(k));
        self.unsure.retain(live);
    }

    /// Forget what no longer matters. A time ahead of now was written while
    /// the clock was wrong: it counts from now.
    pub fn prune(&mut self, now: i64) {
        self.touched.retain(|_, t| cooling(t, now));
        for at in self.made.values_mut() {
            *at = (*at).min(now);
        }
        self.made.retain(|_, at| now - *at < MADE_MS);
    }
}

/// Whether a touch is recent enough to leave the file alone. One further
/// ahead of now than the cool-down was written while the clock was wrong,
/// and would hold the file until then.
fn cooling(t: &Touch, now: i64) -> bool {
    now.abs_diff(t.at) < COOL_MS as u64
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

    #[test]
    fn files_with_one_name_are_each_copied_once() {
        let mut g = Guard::default();
        let (a, b) = (fingerprint("a", 1, 1), fingerprint("b", 1, 1));
        // Song A/Kick.wav and Song B/Kick.wav both go to Archive/Kick.wav.
        g.did_copy("r1", "loc:x:Archive/Kick.wav", &a);
        g.did_copy("r1", "loc:x:Archive/Kick.wav", &b);
        assert!(g.has_copied("r1", "loc:x:Archive/Kick.wav", &a));
        assert!(g.has_copied("r1", "loc:x:Archive/Kick.wav", &b));
        g.forget_copies("r1", "a");
        assert!(!g.has_copied("r1", "loc:x:Archive/Kick.wav", &a));
        assert!(g.has_copied("r1", "loc:x:Archive/Kick.wav", &b));
        // As an older state wrote it.
        g.copied
            .insert("r1|loc:x:Archive/Old.wav".into(), a.clone());
        assert!(g.has_copied("r1", "loc:x:Archive/Old.wav", &a));
        assert!(!g.has_copied("r1", "loc:x:Archive/Old.wav", &b));
    }

    #[test]
    fn what_a_rule_made_stays_its_own_after_its_memory_expires() {
        let mut g = Guard::default();
        g.made("r1", "loc:a:final x.wav", "h", 0);
        let later = MADE_MS + 1;
        g.prune(later);
        assert!(g.made.is_empty());
        assert!(
            g.holds_off("r1", "loc:a:final x.wav", "h", later).is_some(),
            "it would be renamed again"
        );
        assert!(
            g.holds_off("r1", "loc:a:final x.wav", "h2", later)
                .is_none(),
            "changed since: a new file"
        );
        assert!(g.holds_off("r2", "loc:a:final x.wav", "h", later).is_none());
        // Kept while the rule sees the file, forgotten once it is gone.
        g.keep_handled("r1", |_| true);
        assert_eq!(g.made_as.len(), 1);
        g.keep_handled("r1", |_| false);
        assert!(g.made_as.is_empty());
        // Just made, not indexed yet: not seen, and still kept.
        g.made("r1", "loc:a:final y.wav", "h", later);
        g.keep_handled("r1", |_| false);
        assert_eq!(g.made_as.len(), 1);
        g.keep_rules(&[]);
        assert!(g.made_as.is_empty());
    }

    #[test]
    fn times_from_a_clock_that_was_ahead_do_not_hold_files_until_then() {
        let mut g = Guard::default();
        let (now, year) = (MADE_MS * 20, 365 * 24 * 3600 * 1000);
        g.touch("r1", "loc:a:x.wav", now + year);
        assert!(g.holds_off("r1", "loc:a:x.wav", "", now).is_none());
        g.touch("r1", "loc:a:y.wav", now + 1_000);
        assert!(
            g.holds_off("r1", "loc:a:y.wav", "", now).is_some(),
            "a clock set back by a second is no reason to take it"
        );
        // What a rule made while the clock was ahead is still its own, and
        // expires as if it had been made now.
        g.made("r1", "loc:a:Copies/z.wav", "h", now + year);
        assert!(g.holds_off("r1", "loc:b:z.wav", "h", now).is_some());
        g.prune(now);
        assert!(g.holds_off("r1", "loc:b:z.wav", "h", now + 1).is_some());
        g.prune(now + MADE_MS);
        assert!(
            g.holds_off("r1", "loc:b:z.wav", "h", now + MADE_MS)
                .is_none()
        );
    }

    #[test]
    fn a_state_of_an_older_version_is_read() {
        let g: Guard = serde_json::from_str(
            r#"{"touched":{},"made":{"r1|k":5},"done":{},"copied":{"r1|to":"h:1:1"}}"#,
        )
        .unwrap();
        assert!(g.has_copied("r1", "to", "h:1:1"));
        assert!(g.made_as.is_empty() && g.unsure.is_empty());
    }
}

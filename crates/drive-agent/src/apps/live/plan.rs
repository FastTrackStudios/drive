//! What a song needs next: the chunks of its files in the order they are
//! played, and what that says of when it can start. Only arithmetic.

use drive_local::{CHUNK, Part, chunks};

/// No part names it: it comes after everything that is played.
pub const UNPLAYED: u64 = u64::MAX;
/// The most chunks asked for at once: 4 MiB.
pub const RUN_MOST: u32 = 64;
/// The most chunks a plan names (a hundred hours of audio, many times
/// over): a plan past it is a mistake.
const PLAN_MOST: u64 = 8_000_000;
/// Without a plan every file comes from its front, all together: as if
/// each played this many ms per chunk.
const UNTIMED_MS: u64 = 100;

/// A chunk that is to come, and when it is played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub file: u32,
    pub chunk: u32,
    /// The last chunk of the part it is in.
    pub last: u32,
    /// Where on the timeline its first byte plays, in ms ([`UNPLAYED`]).
    pub due: u64,
    /// How long it plays, in ms.
    pub ms: u64,
}

impl Want {
    /// When it has been played.
    pub fn over(&self) -> u64 {
        self.due.saturating_add(self.ms)
    }

    /// How many chunks from this one on to ask for together: a second of
    /// the song, more the further away it is.
    pub fn together(&self, at: u64) -> u32 {
        if self.due == UNPLAYED {
            return RUN_MOST;
        }
        let slack = 1000 + self.due.saturating_sub(at) / 4;
        (slack.div_ceil(self.ms.max(1)) as u32).clamp(1, RUN_MOST)
    }
}

/// The song's files and what plays of them when.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    sizes: Vec<u64>,
    /// By when they are due.
    parts: Vec<Want>,
    /// The parts say when they play (else it is only files, front to back).
    timed: bool,
    parts_only: bool,
    /// Where the last part ends, in ms.
    end: u64,
}

/// Where the song stands ([`Plan::standing`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub bytes: u64,
    pub bytes_done: u64,
    /// See [`drive_local::StreamProgress`].
    pub ready_ms: u64,
    pub wait_ms: Option<u64>,
}

/// The bytes of chunk `c` of a file of `size` bytes.
pub fn chunk_len(size: u64, c: u32) -> u64 {
    size.saturating_sub(u64::from(c) * CHUNK).min(CHUNK)
}

impl Plan {
    /// `sizes`: each file's bytes; 0 for one that needs nothing (it is
    /// here, or cannot be had).
    pub fn new(sizes: Vec<u64>, parts: &[Part], parts_only: bool) -> Result<Plan, String> {
        let named: u64 = parts
            .iter()
            .map(|p| p.end.saturating_sub(p.start) / CHUNK + 2)
            .sum();
        if named > PLAN_MOST {
            return Err("too many parts for one song".into());
        }
        let timed = !parts.is_empty();
        let mut out = Vec::new();
        if timed {
            for p in parts {
                let size = *sizes
                    .get(p.file as usize)
                    .ok_or_else(|| format!("no file {} in this stream", p.file))?;
                part_wants(p, size, &mut out);
            }
        } else {
            for (i, size) in sizes.iter().enumerate() {
                let n = chunks(*size);
                let whole = Part {
                    file: i as u32,
                    start: 0,
                    end: *size,
                    at_ms: 0,
                    len_ms: n * UNTIMED_MS,
                };
                part_wants(&whole, *size, &mut out);
            }
        }
        out.sort_by_key(|w| (w.due, w.file, w.chunk));
        Ok(Plan {
            sizes,
            timed,
            parts_only,
            end: parts
                .iter()
                .map(|p| p.at_ms.saturating_add(p.len_ms))
                .max()
                .unwrap_or(0),
            parts: out,
        })
    }

    /// Every chunk once, in the order it is needed when the song plays
    /// from `at`: each file's front (its header), what plays from there on,
    /// what plays before, and what no part names.
    pub fn order(&self, at: u64) -> Vec<Want> {
        let at = if self.timed { at } else { 0 };
        let mut left: Vec<Vec<bool>> = self
            .sizes
            .iter()
            .map(|s| vec![true; chunks(*s) as usize])
            .collect();
        let mut fresh =
            |w: &Want| -> bool { std::mem::take(&mut left[w.file as usize][w.chunk as usize]) };
        let (gone, coming): (Vec<&Want>, Vec<&Want>) =
            self.parts.iter().partition(|w| w.over() <= at);
        let mut out = Vec::new();
        // The fronts keep the time they are played at, if they are.
        let mut fronts: Vec<Want> = (0..self.sizes.len() as u32)
            .map(|file| unplayed(file, 0, 0))
            .collect();
        for w in coming.iter().rev().filter(|w| w.chunk == 0) {
            fronts[w.file as usize] = Want { last: 0, ..**w };
        }
        fronts.retain(|w| self.sizes[w.file as usize] > 0);
        out.extend(fronts.into_iter().filter(&mut fresh));
        out.extend(coming.into_iter().filter(|w| fresh(*w)).copied());
        out.extend(gone.into_iter().filter(|w| fresh(*w)).copied());
        if !self.parts_only {
            for (file, size) in self.sizes.iter().enumerate() {
                let last = (chunks(*size) as u32).saturating_sub(1);
                for chunk in 0..chunks(*size) as u32 {
                    let w = unplayed(file as u32, chunk, last);
                    if fresh(&w) {
                        out.push(w);
                    }
                }
            }
        }
        out
    }

    /// How it stands, playing from `at`, with `here` saying which chunks
    /// are, and bytes coming at `rate` per second (0: not known).
    pub fn standing(
        &self,
        order: &[Want],
        at: u64,
        rate: u64,
        here: impl Fn(u32, u32) -> bool,
    ) -> Standing {
        let mut s = Standing::default();
        let mut first = None;
        let mut wait = 0u64;
        let mut ahead = 0u64;
        for w in order {
            let len = chunk_len(self.sizes[w.file as usize], w.chunk);
            s.bytes += len;
            if here(w.file, w.chunk) {
                s.bytes_done += len;
                continue;
            }
            ahead += len;
            if w.due == UNPLAYED || w.over() <= at {
                continue;
            }
            let due = w.due.saturating_sub(at);
            first = Some(first.map_or(due, |f: u64| f.min(due)));
            if rate > 0 {
                // A tenth to spare: the line is not always this quick.
                let comes = ahead * 1000 / (rate - rate / 10).max(1);
                wait = wait.max(comes.saturating_sub(due));
            }
        }
        if self.timed {
            s.ready_ms = first.unwrap_or(self.end.saturating_sub(at));
            s.wait_ms = match first {
                None => Some(0),
                Some(_) => (rate > 0).then_some(wait),
            };
        }
        s
    }
}

fn unplayed(file: u32, chunk: u32, last: u32) -> Want {
    Want {
        file,
        chunk,
        last,
        due: UNPLAYED,
        ms: 0,
    }
}

/// The chunks a part plays, each with its time.
fn part_wants(p: &Part, size: u64, out: &mut Vec<Want>) {
    let end = p.end.min(size);
    if p.start >= end {
        return;
    }
    let len = p.end - p.start;
    // (128 bits: a day in ms times a file of a terabyte is past 64.)
    let ms_at =
        |byte: u64| (u128::from(byte - p.start) * u128::from(p.len_ms) / u128::from(len)) as u64;
    let last = ((end - 1) / CHUNK) as u32;
    for chunk in (p.start / CHUNK) as u32..=last {
        let from = (u64::from(chunk) * CHUNK).max(p.start);
        let to = ((u64::from(chunk) + 1) * CHUNK).min(end);
        out.push(Want {
            file: p.file,
            chunk,
            last,
            due: p.at_ms.saturating_add(ms_at(from)),
            ms: (ms_at(to) - ms_at(from)).max(1),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of `n` chunks, playing whole from `at_ms`, a second a chunk.
    fn part(file: u32, n: u64, at_ms: u64) -> Part {
        Part {
            file,
            start: 0,
            end: n * CHUNK,
            at_ms,
            len_ms: n * 1000,
        }
    }

    fn names(order: &[Want]) -> Vec<(u32, u32)> {
        order.iter().map(|w| (w.file, w.chunk)).collect()
    }

    #[test]
    fn a_song_comes_as_it_plays() {
        // Two tracks from the start, a third that comes in at 2 s.
        let sizes = vec![3 * CHUNK, 3 * CHUNK, 2 * CHUNK];
        let parts = [part(0, 3, 0), part(1, 3, 0), part(2, 2, 2000)];
        let plan = Plan::new(sizes, &parts, false).unwrap();
        assert_eq!(
            names(&plan.order(0)),
            [
                (0, 0), // the fronts, for the headers
                (1, 0),
                (2, 0),
                (0, 1), // then as it plays
                (1, 1),
                (0, 2),
                (1, 2),
                (2, 1),
            ]
        );
    }

    #[test]
    fn located_what_plays_from_there_comes_first() {
        let plan = Plan::new(vec![6 * CHUNK], &[part(0, 6, 0)], false).unwrap();
        // 3.5 s is inside the fourth chunk: that one plays first.
        assert_eq!(
            names(&plan.order(3500)),
            [(0, 0), (0, 3), (0, 4), (0, 5), (0, 1), (0, 2)]
        );
    }

    #[test]
    fn only_what_plays_when_asked_so() {
        let clip = Part {
            file: 0,
            start: 2 * CHUNK + 10,
            end: 4 * CHUNK,
            at_ms: 0,
            len_ms: 2000,
        };
        let all = Plan::new(vec![8 * CHUNK], &[clip], false).unwrap();
        let some = Plan::new(vec![8 * CHUNK], &[clip], true).unwrap();
        assert_eq!(names(&some.order(0)), [(0, 0), (0, 2), (0, 3)]);
        assert_eq!(all.order(0).len(), 8, "the rest of the file comes last");
        assert_eq!(names(&all.order(0))[..3], names(&some.order(0))[..]);
    }

    #[test]
    fn files_without_a_plan_come_side_by_side() {
        let plan = Plan::new(vec![3 * CHUNK, 0, 2 * CHUNK], &[], false).unwrap();
        assert_eq!(
            names(&plan.order(0)),
            [(0, 0), (2, 0), (0, 1), (2, 1), (0, 2)]
        );
        let s = plan.standing(&plan.order(0), 0, 1000, |_, _| false);
        assert_eq!((s.bytes, s.bytes_done), (5 * CHUNK, 0));
        assert_eq!(s.wait_ms, None, "nobody said when they play");
    }

    #[test]
    fn it_says_how_much_can_play_and_when_to_start() {
        let plan = Plan::new(vec![10 * CHUNK], &[part(0, 10, 0)], false).unwrap();
        let order = plan.order(0);
        let first = |n: u32| move |_: u32, c: u32| c < n;
        // Three seconds are here.
        let s = plan.standing(&order, 0, 0, first(3));
        assert_eq!((s.ready_ms, s.wait_ms), (3000, None));
        // From 1 s on, two are.
        assert_eq!(plan.standing(&order, 1000, 0, first(3)).ready_ms, 2000);
        // As quick as it plays (and a tenth to spare): start.
        let quick = CHUNK * 10 / 9 + 1;
        assert_eq!(plan.standing(&order, 0, quick, first(3)).wait_ms, Some(0));
        // At half of that the last chunk comes after 14 s and plays at 9.
        let slow = plan
            .standing(&order, 0, quick / 2, first(3))
            .wait_ms
            .unwrap();
        assert!((4900..5100).contains(&slow), "{slow}");
        // All of it: to the end.
        let s = plan.standing(&order, 4000, 0, |_, _| true);
        assert_eq!((s.ready_ms, s.wait_ms), (6000, Some(0)));
    }

    #[test]
    fn far_away_more_is_asked_for_at_once() {
        let w = |due: u64| Want {
            file: 0,
            chunk: 0,
            last: 1000,
            due,
            ms: 250,
        };
        assert_eq!(w(0).together(0), 4, "a second of it");
        assert_eq!(w(8000).together(0), 12);
        assert_eq!(w(10_000_000).together(0), RUN_MOST);
        assert_eq!(unplayed(0, 0, 9).together(0), RUN_MOST);
    }

    #[test]
    fn a_part_past_the_file_or_of_no_file_does_no_harm() {
        let p = Part {
            file: 0,
            start: 5 * CHUNK,
            end: 9 * CHUNK,
            at_ms: 0,
            len_ms: 1000,
        };
        assert_eq!(
            names(&Plan::new(vec![2 * CHUNK], &[p], true).unwrap().order(0)),
            [(0, 0)]
        );
        assert!(Plan::new(vec![], &[p], true).is_err());
        let huge = Part {
            end: u64::MAX,
            start: 0,
            ..p
        };
        assert!(Plan::new(vec![CHUNK], &[huge], true).is_err());
    }
}

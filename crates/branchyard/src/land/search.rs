//! Which children to land together next, so that a check that fails on some
//! of them together costs few runs to find the one that breaks it.
//!
//! All of them are tried at once. When their check fails, half of those it
//! failed on are tried next: if they pass, they land, and the one that breaks
//! it is among the rest; if not, it is among them, and the rest wait. One of
//! sixteen is found in about seven runs instead of sixteen, and in three when
//! the check's output names files it changed: the others are tried first.
//!
//! Nothing is concluded from the others: a child is at fault only once the
//! check failed with nothing but its work added to what had landed. It may
//! have needed a child that landed after that, so it is tried again at the
//! end, as long as others land. Where many are at fault each has one such try,
//! or none if they are more than half as many as landed.

use std::collections::{BTreeSet, VecDeque};

/// So few at fault are tried again each time that others landed after them.
const FEW: usize = 4;

/// Children, by their place in the group, and what is known of them.
#[derive(Debug)]
pub(super) struct Search {
    /// Not tried yet, or not known to have a fault among them.
    fresh: VecDeque<usize>,
    /// The check failed on these with what had landed: at least one of them
    /// breaks it.
    suspects: Vec<usize>,
    /// Those of them that the check's output pointed at.
    named: Vec<usize>,
    /// The check ran into its time limit on them.
    hung: bool,
    /// The last try left out those that the output pointed at, and failed.
    misled: bool,
    /// Put off, until it is known of another child what becomes of it.
    later: Vec<usize>,
    /// At fault if the others are not: each is tried alone, at the end.
    left: VecDeque<usize>,
    /// The check failed on it alone, when so many tries had landed some: the
    /// one that this is longest ago for comes first.
    faulty: VecDeque<(usize, usize)>,
    /// The one of those that is tried again.
    again: Option<usize>,
    /// Those that are known, or as good as known, to be at fault.
    faults: BTreeSet<usize>,
    landings: usize,
    landed: usize,
}

/// What came of trying some children together. Each of them is in one of
/// `landed`, `failed`, `refused` and `later`.
#[derive(Debug, Default)]
pub(super) struct Came {
    pub landed: Vec<usize>,
    /// The check did not pass on these together. One that is here alone is
    /// at fault.
    pub failed: Vec<usize>,
    /// Those of them that the output of the check points at.
    pub named: Vec<usize>,
    /// The check ran into its time limit on them.
    pub hung: bool,
    /// They cannot land as they are, whatever becomes of the others.
    pub refused: Vec<usize>,
    /// They do not go with one that was tried before them, or without one
    /// whose work they carry: to be tried again once more is known.
    pub later: Vec<usize>,
}

impl Search {
    /// A search among `count` children of which nothing is known.
    pub fn new(count: usize) -> Search {
        Search {
            fresh: (0..count).collect(),
            suspects: Vec::new(),
            named: Vec::new(),
            hung: false,
            misled: false,
            later: Vec::new(),
            left: VecDeque::new(),
            faulty: VecDeque::new(),
            again: None,
            faults: BTreeSet::new(),
            landings: 0,
            landed: 0,
        }
    }

    /// The children to try together next; `None` when no try is left.
    pub fn next(&mut self) -> Option<Vec<usize>> {
        self.again = None;
        if let [child] = self.suspects[..] {
            self.suspects.clear();
            self.faults.insert(child);
            self.left.push_back(child);
        }
        if !self.suspects.is_empty() {
            return Some(self.some_suspects());
        }
        if !self.fresh.is_empty() {
            // All of them, until faults are more than an exception: then as
            // many as landed for each.
            let several = match self.faults.len() {
                0 | 1 => self.fresh.len(),
                faults => (self.landed / faults).clamp(1, self.fresh.len()),
            };
            return Some(self.fresh.drain(..several).collect());
        }
        if let Some(child) = self.left.pop_front() {
            return Some(vec![child]);
        }
        let faults = self.faults.len();
        let (child, at) = self.faulty.pop_front()?;
        // If none landed since this one's try, none did since the others'.
        if at == self.landings || faults > FEW && 2 * faults > self.landed {
            return None;
        }
        self.again = Some(child);
        Some(vec![child])
    }

    /// Some of the suspects, the others left where they are.
    fn some_suspects(&mut self) -> Vec<usize> {
        let count = self.suspects.len();
        let hinted = !self.misled && !self.named.is_empty() && 2 * self.named.len() <= count;
        if hinted {
            let named = std::mem::take(&mut self.named);
            let (rest, others) = std::mem::take(&mut self.suspects)
                .into_iter()
                .partition(|child| named.contains(child));
            self.suspects = rest;
            self.misled = true;
            return others;
        }
        self.misled = false;
        self.named.clear();
        // A failure that takes the whole time limit is worth avoiding.
        let several = match self.hung {
            true => count.div_ceil(8),
            false => count.div_ceil(2).min(count - 1).max(1),
        };
        self.suspects.drain(..several).collect()
    }

    /// Take in what came of the children that [`Search::next`] gave.
    pub fn learn(&mut self, came: Came) {
        // Whether it is known of one more what becomes of it.
        let decided = !came.landed.is_empty() || !came.refused.is_empty() || came.failed.len() == 1;
        if !came.landed.is_empty() {
            self.landings += 1;
            self.landed += came.landed.len();
            self.misled = false;
        }
        for child in came.landed.iter().chain(&came.refused) {
            self.faults.remove(child);
        }
        if !came.failed.is_empty() {
            // They explain the failure before, so nothing is known of the
            // rest.
            for child in std::mem::take(&mut self.suspects).into_iter().rev() {
                self.fresh.push_front(child);
            }
        }
        match came.failed[..] {
            [] => {}
            [child] => {
                self.faults.insert(child);
                if self.again != Some(child) || self.faults.len() <= FEW {
                    self.faulty.push_back((child, self.landings));
                }
                self.misled = false;
            }
            _ => {
                self.suspects = came.failed;
                self.named = came.named;
                self.hung = came.hung;
            }
        }
        self.later.extend(came.later);
        if decided {
            self.fresh.extend(self.later.drain(..));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Set = BTreeSet<usize>;

    /// A branch, a check that passes on it or not, and what became of the
    /// children.
    struct Bench<'a> {
        passes: &'a dyn Fn(&Set) -> bool,
        named: &'a dyn Fn(&Set) -> Vec<usize>,
        /// Whether two children conflict.
        clash: &'a dyn Fn(usize, usize) -> bool,
        branch: Set,
        refused: Set,
        /// What the check failed on when a child was last found at fault.
        faults: std::collections::BTreeMap<usize, Set>,
        runs: usize,
    }

    impl<'a> Bench<'a> {
        fn new(passes: &'a dyn Fn(&Set) -> bool, named: &'a dyn Fn(&Set) -> Vec<usize>) -> Self {
            Bench {
                passes,
                named,
                clash: &|_, _| false,
                branch: Set::new(),
                refused: Set::new(),
                faults: Default::default(),
                runs: 0,
            }
        }

        fn land(mut self, count: usize) -> Self {
            let (mut search, mut tries) = (Search::new(count), 0);
            while let Some(group) = search.next() {
                assert!(!group.is_empty(), "{search:?}");
                tries += 1;
                assert!(tries <= 40 * count, "no end: {search:?}");
                let (mut tree, mut tried) = (self.branch.clone(), Vec::new());
                let mut came = Came::default();
                for child in group {
                    let clash = |other: &usize| (self.clash)(*other, child);
                    assert!(!tree.contains(&child), "{child} is tried after it landed");
                    if self.branch.iter().any(clash) {
                        came.refused.push(child);
                    } else if tried.iter().any(clash) {
                        came.later.push(child);
                    } else {
                        tree.insert(child);
                        tried.push(child);
                    }
                }
                for child in &came.refused {
                    self.faults.remove(child);
                    self.refused.insert(*child);
                }
                if !tried.is_empty() {
                    self.runs += 1;
                    if (self.passes)(&tree) {
                        for child in &tried {
                            self.faults.remove(child);
                        }
                        self.branch = tree;
                        came.landed = tried;
                    } else {
                        let named = (self.named)(&tree);
                        came.named = tried.clone();
                        came.named.retain(|child| named.contains(child));
                        if let [alone] = tried[..] {
                            self.faults.insert(alone, tree);
                        }
                        came.failed = tried;
                    }
                }
                search.learn(came);
            }
            self
        }

        /// Everyone lands, is refused for a conflict with what landed, or is
        /// at fault: the check failed with nothing but its work added to
        /// what had landed, and, of a few, to all that landed.
        fn accounts_for(&self, count: usize) {
            let at_fault: Set = self.faults.keys().copied().collect();
            let mut all: Vec<usize> = self.branch.iter().copied().collect();
            all.extend(self.refused.iter().chain(&at_fault));
            all.sort_unstable();
            assert_eq!(all, (0..count).collect::<Vec<_>>(), "each is in one place");
            for child in &self.refused {
                let clash = |other: &usize| (self.clash)(*other, *child);
                assert!(self.branch.iter().any(clash), "{child} is refused");
            }
            for (child, tree) in &self.faults {
                let others: Set = tree.iter().copied().filter(|c| c != child).collect();
                assert!(!(self.passes)(tree) && others.is_subset(&self.branch));
                assert!(self.faults.len() > FEW || others == self.branch, "{child}");
            }
        }
    }

    fn nobody(_: &Set) -> Vec<usize> {
        Vec::new()
    }

    /// Every check there can be on what four children bring, 2^15 of them,
    /// whatever its output points at.
    #[test]
    fn no_child_is_blamed_for_what_others_bring() {
        let first = |tree: &Set| tree.iter().copied().take(1).collect::<Vec<_>>();
        let last = |tree: &Set| tree.iter().copied().skip(1).collect::<Vec<_>>();
        for table in 0_u32..1 << 15 {
            let index = |tree: &Set| tree.iter().map(|child| 1 << child).sum::<u32>() - 1;
            let passes = |tree: &Set| table >> index(tree) & 1 == 1;
            for named in [&nobody as &dyn Fn(&Set) -> Vec<usize>, &first, &last] {
                let done = Bench::new(&passes, named).land(4);
                done.accounts_for(4);
                assert!(done.runs <= 14, "{table:b}: {} runs", done.runs);
            }
        }
    }

    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed as usize
    }

    /// Children that conflict with each other at random, some of which break
    /// the check, alone or in pairs, wherever they are.
    #[test]
    fn everyone_lands_is_refused_or_is_at_fault() {
        let mut seed = 0x9e37;
        for draw in 0..3000 {
            let count = 2 + random(&mut seed) % 14;
            let mut pick = |of: usize| {
                let mut some = BTreeSet::new();
                for a in 0..count {
                    for b in 0..count {
                        if random(&mut seed).is_multiple_of(of) {
                            some.insert((a.min(b), a.max(b)));
                        }
                    }
                }
                some
            };
            let (clashes, wrong) = (pick(3 + draw % 40), pick(20 + draw % 200));
            let clash = |a: usize, b: usize| clashes.contains(&(a.min(b), a.max(b)));
            let passes = |tree: &Set| {
                let breaks = |(a, b): &(usize, usize)| tree.contains(a) && tree.contains(b);
                !wrong.iter().any(breaks)
            };
            let named = |tree: &Set| match draw % 3 {
                0 => Vec::new(),
                1 => wrong.iter().map(|(a, _)| *a).collect(),
                _ => tree.iter().copied().filter(|c| c % 3 == draw % 3).collect(),
            };
            let mut bench = Bench::new(&passes, &named);
            bench.clash = &clash;
            let done = bench.land(count);
            done.accounts_for(count);
            assert!(done.runs <= 3 * count, "{} runs of {count}", done.runs);
        }
    }

    /// The runs it takes on average, over many draws of `bad` children
    /// among `count` that break the check wherever they are.
    fn cost(count: usize, bad: usize, hints: bool) -> f64 {
        let (draws, mut seed, mut runs) = (200, 0x9e37 + (count * 31 + bad) as u64, 0);
        for _ in 0..draws {
            let mut wrong = Set::new();
            while wrong.len() < bad {
                wrong.insert(random(&mut seed) % count);
            }
            let passes = |tree: &Set| tree.is_disjoint(&wrong);
            let named = |tree: &Set| match hints {
                true => tree.intersection(&wrong).copied().collect(),
                false => Vec::new(),
            };
            let done = Bench::new(&passes, &named).land(count);
            assert_eq!(done.faults.into_keys().collect::<Set>(), wrong);
            assert_eq!(done.branch.len(), count - bad);
            runs += done.runs;
        }
        runs as f64 / f64::from(draws)
    }

    #[test]
    fn the_ones_at_fault_are_found_in_few_runs() {
        for count in [1, 2, 16, 64, 1000] {
            assert_eq!(cost(count, 0, false), 1.0, "all of {count} land at once");
        }
        // One at a time takes as many runs as there are children.
        for (count, bad, hints, most) in [
            (4, 1, false, 5.0),
            (4, 1, true, 3.0),
            (16, 1, false, 7.0),
            (16, 1, true, 3.0),
            (16, 2, false, 14.0),
            (16, 2, true, 4.0),
            (64, 1, false, 9.5),
            (64, 3, false, 24.0),
            (1000, 1, false, 13.5),
            // Hopeless ones cost little more than one at a time.
            (16, 8, false, 24.0),
            (16, 16, false, 24.0),
            (64, 32, false, 76.0),
        ] {
            let runs = cost(count, bad, hints);
            assert!(
                runs <= most,
                "{bad} of {count} at fault (hints: {hints}): {runs} runs"
            );
        }
    }

    /// One that fails until another has landed is not sent back for it.
    #[test]
    fn a_child_that_needs_a_later_one_lands_after_it() {
        // 0 needs 7, and 5 breaks the check.
        let passes = |tree: &Set| !tree.contains(&5) && (!tree.contains(&0) || tree.contains(&7));
        let done = Bench::new(&passes, &nobody).land(8);
        assert_eq!(done.faults.into_keys().collect::<Vec<_>>(), [5]);
        assert!(done.branch.contains(&0));
    }

    /// A check that fails now and then blames nobody it passes on.
    #[test]
    fn a_check_that_fails_once_sends_nobody_back() {
        let ran = std::cell::Cell::new(0);
        let passes = |_: &Set| ran.replace(ran.get() + 1) > 0;
        let done = Bench::new(&passes, &nobody).land(16);
        assert_eq!((done.branch.len(), done.faults.len()), (16, 0));
    }

    /// Of two that conflict, the one that comes later is kept out only if
    /// the other landed.
    #[test]
    fn a_conflict_with_one_at_fault_keeps_no_one_out() {
        let clash = |a: usize, b: usize| a.abs_diff(b) == 1 && a.max(b) < 4;
        // 0 to 3 each conflict with the next, and 0 breaks the check.
        let passes = |tree: &Set| !tree.contains(&0);
        let mut bench = Bench::new(&passes, &nobody);
        bench.clash = &clash;
        let done = bench.land(12);
        done.accounts_for(12);
        assert_eq!(done.faults.into_keys().collect::<Vec<_>>(), [0]);
        assert_eq!(done.branch.len() + done.refused.len(), 11);
        assert!(done.refused.is_subset(&Set::from([1, 2, 3])));
    }
}

//! Landing children together, in as few runs of their check as it takes:
//! [`Search`] says which to try next, and this merges them, runs the check
//! once on the result and acts on what came of it.

use std::collections::{BTreeMap, BTreeSet};

use super::search::{Came, Search};
use super::{head_of, hints, pending, to_review, Fix, Pass};
use crate::integrate::{Group, Rule, Tried, Unfit};
use crate::state::Record;
use crate::{git, history, scope, Error};

/// The most children that land together. Nothing else can use a child while
/// it is held to land, and the check may run for minutes.
pub(super) const TOGETHER: usize = 64;

/// How often the parent's branch may move under one try before that counts
/// as a failure ([`unless_moved`]).
const MOVES: u32 = 3;

/// Among children that share their parent's check, this many at fault alone
/// and none that landed say that the check does not tell them apart.
const HOPELESS: usize = 4;

/// `merge`, made again when the parent's branch moved under it, by a commit
/// of someone else: what it merged and checked is not what would land.
pub(super) fn unless_moved<T>(mut merge: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    let mut moves = 0;
    loop {
        match merge() {
            Err(Error::TargetMoved { .. }) if moves < MOVES => moves += 1,
            made => return made,
        }
    }
}

/// Children that are landing together.
struct Round<'p, 'a> {
    pass: &'p Pass<'a>,
    group: Group<'a>,
    search: Search,
    /// They share their parent's check, which may pass only with all of
    /// them.
    shared: bool,
    landed: BTreeSet<usize>,
    /// How the check failed on each that is at fault.
    faults: BTreeMap<usize, Error>,
    /// The siblings whose work each of these has merged, and that land before
    /// it.
    needs: BTreeMap<usize, Vec<String>>,
    /// The parent's branch as the last try left it.
    head: String,
    /// What was in the parent's branch of them, and tried on top, each time
    /// their check failed on several, since anyone else moved that branch.
    broken: Vec<BTreeSet<usize>>,
    /// The paths each changed, once one of its checks failed.
    changed: BTreeMap<usize, Vec<String>>,
    progress: bool,
}

impl Pass<'_> {
    /// Land as many of `children` as can, together where they can, and send
    /// the others back.
    ///
    /// `failed` is how the check they share with their parent failed on all
    /// of them, when that was tried, and where the parent's branch was then.
    /// If none of them lands alone, they are left for the parent: they may
    /// need each other.
    pub(super) fn land_group(
        &self,
        children: &[&Record],
        failed: Option<(Error, String)>,
    ) -> Result<bool, Error> {
        let names: Vec<String> = children.iter().map(|c| c.info.name.clone()).collect();
        let target = &self.parent.info.git_branch;
        // As it is now: another engine may have acted on it since.
        let fit = |child: &Record| pending(child) && to_review(child).is_none();
        let group = Group::of_fit(self.yard, &names, target, fit)?;
        let shared = failed.is_some();
        let (error, head) = failed.unzip();
        let mut round = Round {
            pass: self,
            search: Search::new(group.len()),
            shared,
            landed: BTreeSet::new(),
            faults: BTreeMap::new(),
            needs: BTreeMap::new(),
            head: head.unwrap_or_default(),
            broken: Vec::new(),
            changed: BTreeMap::new(),
            progress: false,
            group,
        };
        // It says something of the others only if all of them are here.
        if let Some(error) = error.filter(|_| round.group.len() == children.len()) {
            if let Some(all) = round.search.next() {
                let mut came = Came::default();
                round.failed(all, error, &mut came)?;
                round.search.learn(came);
            }
        }
        while !round.hopeless(HOPELESS) {
            let Some(which) = round.search.next() else {
                break;
            };
            round.attempt(which)?;
        }
        round.end()
    }
}

impl Round<'_, '_> {
    /// Try `which` together.
    fn attempt(&mut self, which: Vec<usize>) -> Result<(), Error> {
        // Without those that would only fail again: a sibling whose work they
        // have does not land in this round.
        let may_land = |child: &usize| self.needs.get(child).is_none_or(|on| self.may_land(on));
        let (which, refused): (Vec<usize>, Vec<usize>) = which.into_iter().partition(may_land);
        let mut came = Came {
            refused,
            ..Came::default()
        };
        if which.is_empty() {
            self.search.learn(came);
            return Ok(());
        }
        self.needs.retain(|child, _| !which.contains(child));
        let tried = unless_moved(|| self.group.integrate(&which, Rule::Each));
        let tried = match (tried, &which[..]) {
            (Ok(tried), _) => tried,
            // Their work is in the branch, and one of them could not be
            // recorded: the next look does that.
            (Err(error), _) if !which.iter().all(|child| self.group.holds(*child)) => {
                return Err(error)
            }
            (Err(error), [child]) => {
                self.leave(*child, format!("integrating it failed: {error}"))?;
                came.refused.push(*child);
                self.search.learn(came);
                return Ok(());
            }
            // It may be one of them, and the others land without it.
            (Err(error), _) => {
                self.pass.note_of_all(format!(
                    "integrating {} together failed: {error}; landing fewer at a time",
                    scope::named(&self.names(which.iter()))
                ));
                came.failed = which;
                self.search.learn(came);
                return Ok(());
            }
        };
        let Tried {
            merged,
            landed,
            refused,
            needs,
            later,
            failed,
        } = tried;
        if merged.previous != self.head {
            self.broken.clear();
        }
        self.head.clone_from(&merged.commit);
        if !landed.is_empty() {
            self.progress = true;
            self.landed.extend(&landed);
            for child in &landed {
                self.faults.remove(child);
            }
            self.pass.landed(&merged)?;
            self.doubt_the_check();
        }
        came.landed = landed;
        came.later = later;
        for (child, unfit) in refused {
            came.refused.push(child);
            let why = match unfit {
                Unfit::Conflict { files } => Fix::Conflict {
                    files,
                    against: Vec::new(),
                },
                Unfit::Stray(stray) => stray.into(),
                Unfit::Failed(error) => {
                    self.leave(child, format!("integrating it failed: {error}"))?;
                    continue;
                }
            };
            self.send_back(child, why)?;
        }
        for (child, on) in needs {
            self.put_off(child, on, &mut came);
        }
        if let Some((children, error)) = failed {
            self.failed(children, error, &mut came)?;
        }
        self.search.learn(came);
        Ok(())
    }

    /// Whether all of the siblings `on` have landed or may still land in this
    /// round.
    fn may_land(&self, on: &[String]) -> bool {
        on.iter().all(|name| {
            self.group.position(name).is_some_and(|sibling| {
                self.landed.contains(&sibling)
                    || self.group.holds(sibling) && !self.faults.contains_key(&sibling)
            })
        })
    }

    /// `child` has merged the work of its siblings `on`, and lands after them.
    fn put_off(&mut self, child: usize, on: Vec<String>, came: &mut Came) {
        match self.may_land(&on) {
            true => came.later.push(child),
            false => came.refused.push(child),
        }
        self.needs.insert(child, on);
    }

    /// Their check did not pass on `children` together, or on the one: put
    /// that in `came`.
    fn failed(&mut self, children: Vec<usize>, error: Error, came: &mut Came) -> Result<(), Error> {
        came.hung = matches!(error, Error::CheckTimedOut { .. });
        if let [child] = children[..] {
            // It may have failed on the work of a sibling that it merged.
            let on = match self.group.record(child) {
                Some(record) => history::merged_siblings(self.pass.yard, record, &self.head)?,
                None => Vec::new(),
            };
            if !on.is_empty() {
                self.put_off(child, on, came);
                return Ok(());
            }
            self.faults.insert(child, error);
        } else {
            came.named = self.named(&children, &error)?;
            self.pass.note_of_all(format!(
                "their check {} on {} together: landing fewer at a time",
                match came.hung {
                    true => "ran out of time",
                    false => "failed",
                },
                scope::named(&self.names(children.iter()))
            ));
            let mut broken = self.landed.clone();
            broken.extend(&children);
            self.broken.push(broken);
        }
        came.failed = children;
        Ok(())
    }

    /// Those of `children` whose files the output of the failed check names.
    fn named(&mut self, children: &[usize], error: &Error) -> Result<Vec<usize>, Error> {
        let output = super::output_of(error);
        let mut changed = BTreeMap::new();
        for child in children {
            let paths = match self.changed.remove(child) {
                Some(paths) => paths,
                None => self
                    .group
                    .record(*child)
                    .map_or_else(|| Ok(Vec::new()), |r| super::changed(self.pass.yard, r))?,
            };
            changed.insert(*child, paths);
        }
        let named = hints::named(output, &changed);
        self.changed.append(&mut changed);
        Ok(named)
    }

    /// Say so when the parent's branch has just what their check failed on
    /// before: it does not give the same answer each time.
    fn doubt_the_check(&mut self) {
        if let Some(index) = self.broken.iter().position(|b| *b == self.landed) {
            self.broken.remove(index);
            self.pass.note_of_all(format!(
                "their check failed on {} together before, and passes now with the same work: \
                 it does not give the same answer each time",
                scope::named(&self.names(self.landed.iter()))
            ));
        }
    }

    /// Whether `least` of them are at fault alone, and none landed, under a
    /// check that may pass only with all of them.
    fn hopeless(&self, least: usize) -> bool {
        self.shared && self.landed.is_empty() && self.faults.len() >= least
    }

    /// Give each child that did not land a turn to fix its work, or all of
    /// them to their parent.
    fn end(mut self) -> Result<bool, Error> {
        // What landed after one failed may have brought its work in.
        for child in self.faults.keys().copied().collect::<Vec<_>>() {
            if self.is_in(child)? {
                self.attempt(vec![child])?;
            }
        }
        let faults = std::mem::take(&mut self.faults);
        if self.shared && self.landed.is_empty() && faults.len() > 1 {
            let target = &self.pass.parent.info.git_branch;
            for child in 0..self.group.len() {
                if !self.group.holds(child) {
                    continue;
                }
                let others = self.names(faults.keys().filter(|other| **other != child));
                let others = scope::named(&others);
                let why = match (faults.get(&child), self.needs.get(&child)) {
                    (Some(error), _) => {
                        let (summary, tail) = super::check_failure(error, target);
                        format!(
                            "{summary}, as on {others}, each alone{}",
                            super::excerpt(&tail)
                        )
                    }
                    (None, Some(on)) => format!(
                        "its check failed on {others}, each alone, and it has merged the work of {}",
                        on.join(", ")
                    ),
                    (None, None) => {
                        format!("its check failed on {others}, each alone, and it was not tried")
                    }
                };
                self.leave(
                    child,
                    format!(
                        "{why}. It passes without any of them, so they may need each other: \
                         integrate them yourself once fixed"
                    ),
                )?;
            }
            return Ok(self.progress);
        }
        let at_fault: Vec<usize> = faults.keys().copied().collect();
        for (child, error) in faults {
            let others = self.names(at_fault.iter().filter(|other| **other != child));
            let Some(record) = self.group.record(child) else {
                continue;
            };
            let why = self.pass.broken_check(record, &error, others);
            self.send_back(child, why)?;
        }
        // Whether they wait depends on what became of those.
        for (child, on) in std::mem::take(&mut self.needs) {
            self.group.give_back(child)?;
            if let Some(record) = self.group.record(child) {
                self.progress |= self.pass.goes_with(record, on)?;
            }
        }
        Ok(self.progress)
    }

    /// Whether the parent's branch has the work of `child`.
    fn is_in(&self, child: usize) -> Result<bool, Error> {
        let candidate = self
            .group
            .record(child)
            .and_then(|r| r.info.candidate.as_ref());
        let Some(candidate) = candidate else {
            return Ok(false);
        };
        let root = self.pass.yard.root();
        let target = head_of(self.pass.yard, &self.pass.parent.info.git_branch)?;
        git::test(
            root,
            &["merge-base", "--is-ancestor", &candidate.commit, &target],
        )
    }

    fn names<'i>(&self, children: impl Iterator<Item = &'i usize>) -> Vec<String> {
        children
            .filter_map(|child| Some(self.group.record(*child)?.info.name.clone()))
            .collect()
    }

    /// Give `child` a turn to fix its work.
    fn send_back(&mut self, child: usize, why: Fix) -> Result<(), Error> {
        self.group.give_back(child)?;
        if let Some(record) = self.group.record(child) {
            self.progress |= self.pass.fix(record, why)?;
        }
        Ok(())
    }

    /// Leave `child` for its parent.
    fn leave(&mut self, child: usize, why: String) -> Result<(), Error> {
        self.group.give_back(child)?;
        if let Some(record) = self.group.record(child) {
            self.progress |= super::leave(self.pass.yard, self.pass.parent, record, why)?;
        }
        Ok(())
    }
}

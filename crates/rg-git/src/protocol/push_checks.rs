//! Asking git about all refs of a push at once (card_b66ea260e2d8).
//!
//! A push names as many refs as its author likes, and every question about one
//! of them used to be a process of its own: 4000 tags took eleven seconds. What
//! is here keeps the number of processes apart from the number of refs, without
//! any ref being judged by what another one brought:
//!
//! - [`tip_kinds`] looks all new values up in one go;
//! - [`Suspects`] finds the refs that fail a check which the push as a whole
//!   has failed, and stops asking at a ceiling;
//! - [`PushedHistory`] is the commits the push is about, read once, from which
//!   the answers for each ref are worked out here.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};

use super::receive_pack::NULL_SHA1;
use crate::cli_gateway::{global_gateway, GitCommandGateway};

fn gateway() -> Result<&'static GitCommandGateway> {
    global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// `values`, one a line, the way git reads them from its standard input.
fn lines<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    values
        .into_iter()
        .flat_map(|value| [value, "\n"])
        .collect::<String>()
}

/// What each of `tips` is in the object store that `env` describes, or `None`
/// for one it does not have.
pub(super) fn tip_kinds(
    repo_path: &Path,
    tips: &[&str],
    env: &[(&str, &str)],
) -> Result<Vec<Option<String>>> {
    let output = gateway()?.run_with_input(
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(repo_path),
        env,
        lines(tips.iter().copied()).as_bytes(),
    )?;
    output
        .ensure_success()
        .context("git cat-file could not inspect the pushed tips")?;
    let answer = output.stdout_str();
    let mut answers = answer.lines();
    tips.iter()
        .map(|tip| {
            let kind = answers
                .next()
                .and_then(|line| line.split_once(' '))
                // Git repeats an id its own way, in small letters.
                .filter(|(id, _)| id.eq_ignore_ascii_case(tip))
                .map(|(_, kind)| kind)
                .with_context(|| format!("git cat-file did not answer for {tip}"))?;
            Ok((kind != "missing").then(|| kind.to_string()))
        })
        .collect()
}

/// The commit each of `values` names, following a tag to its own, or `None` for
/// one that leads to no commit or does not exist.
pub(super) fn commits_named(
    repo_path: &Path,
    values: &[&str],
    env: &[(&str, &str)],
) -> Result<Vec<Option<String>>> {
    let asked: Vec<String> = values
        .iter()
        .map(|value| format!("{value}^{{commit}}"))
        .collect();
    let output = gateway()?.run_with_input(
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(repo_path),
        env,
        lines(asked.iter().map(String::as_str)).as_bytes(),
    )?;
    output
        .ensure_success()
        .context("git cat-file could not look up the commits of a push")?;
    let answer = output.stdout_str();
    let commits: Vec<Option<String>> = answer
        .lines()
        .map(|line| line.strip_suffix(" commit").map(str::to_string))
        .collect();
    anyhow::ensure!(
        commits.len() == values.len(),
        "git cat-file answered {} of {} values",
        commits.len(),
        values.len()
    );
    Ok(commits)
}

/// How many questions [`Suspects`] puts. Up to 33 refs are always told apart,
/// even if every one of them fails; a single bad one is among thousands.
const SUSPECT_QUESTIONS: usize = 64;

enum Group<'a> {
    /// At least one of these fails.
    Failing(&'a [String]),
    Unknown(&'a [String]),
}

/// Finds which of many tips fail a check that says no to a group if it would say
/// no to any one of it. The group is halved until the culprits stand alone:
///
/// ```text
/// while let Some(group) = suspects.question() { suspects.answer(check(group)) }
/// ```
///
/// A push can be made to fail everywhere, so the questions are counted. What is
/// still open when they run out is [`Self::unsettled`], to be refused as well:
/// it was not found good.
pub(super) struct Suspects<'a> {
    groups: Vec<Group<'a>>,
    asked: Option<&'a [String]>,
    /// The other half, if `asked` is one half of a failing group.
    other_half: Option<&'a [String]>,
    questions: usize,
    pub failing: HashSet<&'a str>,
    pub unsettled: HashSet<&'a str>,
}

impl<'a> Suspects<'a> {
    /// `tips` as a whole has failed the check.
    pub fn among(tips: &'a [String]) -> Self {
        Self {
            groups: vec![Group::Failing(tips)],
            asked: None,
            other_half: None,
            questions: 0,
            failing: HashSet::new(),
            unsettled: HashSet::new(),
        }
    }

    /// The next group to check, or `None` when there is nothing more to ask.
    pub fn question(&mut self) -> Option<&'a [String]> {
        while let Some(group) = self.groups.pop() {
            let (group, other_half) = match group {
                Group::Failing([tip]) => {
                    self.failing.insert(tip);
                    continue;
                }
                Group::Failing(group) => {
                    let (left, right) = group.split_at(group.len() / 2);
                    (left, Some(right))
                }
                Group::Unknown(group) => (group, None),
            };
            if self.questions == SUSPECT_QUESTIONS {
                self.unsettled.extend(
                    group
                        .iter()
                        .chain(other_half.unwrap_or_default())
                        .map(String::as_str),
                );
                continue;
            }
            self.questions += 1;
            self.asked = Some(group);
            self.other_half = other_half;
            return Some(group);
        }
        None
    }

    /// Whether the group [`Self::question`] has given passes the check.
    pub fn answer(&mut self, passes: bool) {
        let Some(group) = self.asked.take() else {
            return;
        };
        match (passes, self.other_half.take()) {
            (true, None) => {}
            // One of the two halves fails, and it is not this one.
            (true, Some(other)) => self.groups.push(Group::Failing(other)),
            (false, other) => {
                self.groups.extend(other.map(Group::Unknown));
                self.groups.push(Group::Failing(group));
            }
        }
    }
}

/// One ref of a push: the commit it has and the one it gets. The old one is
/// [`NULL_SHA1`] for a ref that is created. A tag has to be followed to its
/// commit first ([`commits_named`]): git lists commits, so the tag's own id is
/// not to be found among them.
pub(super) type Move<'a> = (&'a str, &'a str);

/// The commits that decide what the moves of a push do: everything reachable
/// from their old and new values, except what all of the old ones have behind
/// them anyway.
pub(super) struct PushedHistory {
    /// Children before their parents.
    commits: Vec<String>,
    /// For each commit, where in `commits` its parents are. One left out has
    /// nothing in it that these moves differ in.
    parents: Vec<Vec<usize>>,
    places: HashMap<String, usize>,
}

/// How many starting points [`PushedHistory::reached_from`] follows at once.
const AT_ONCE: usize = u64::BITS as usize;

impl PushedHistory {
    /// Without what is behind any of `behind`, and those commits themselves.
    pub fn read(
        repo_path: &Path,
        moves: &[Move<'_>],
        behind: &[String],
        env: &[(&str, &str)],
    ) -> Result<Self> {
        let olds: HashSet<&str> = moves.iter().map(|(old, _)| *old).collect();
        let shared = if olds.contains(NULL_SHA1) {
            None
        } else {
            shared_ancestor(repo_path, &olds, env)
        };
        let mut input = lines(
            olds.iter()
                .copied()
                .filter(|old| *old != NULL_SHA1)
                .chain(moves.iter().map(|(_, new)| *new)),
        );
        if let Some(shared) = shared {
            // Its parents, not itself: it may be the old value of a ref.
            input.push_str(&format!("^{shared}^@\n"));
        }
        for commit in behind {
            input.push_str(&format!("^{commit}\n"));
        }
        let output = gateway()?.run_with_input(
            &["rev-list", "--topo-order", "--parents", "--stdin"],
            Some(repo_path),
            env,
            input.as_bytes(),
        )?;
        output
            .ensure_success()
            .context("git rev-list could not read the pushed history")?;

        let listing = output.stdout_str();
        let commits: Vec<String> = listing
            .lines()
            .filter_map(|line| line.split(' ').next())
            .map(str::to_string)
            .collect();
        let places: HashMap<String, usize> = commits
            .iter()
            .enumerate()
            .map(|(place, commit)| (commit.clone(), place))
            .collect();
        let parents = listing
            .lines()
            .map(|line| {
                line.split(' ')
                    .skip(1)
                    .filter_map(|parent| places.get(parent).copied())
                    .collect()
            })
            .collect();
        Ok(Self {
            commits,
            parents,
            places,
        })
    }

    /// For every commit, from which of `starts` it is reached, as bits. A start
    /// that is not a commit in here reaches nothing.
    fn reached_from<'a>(&self, starts: impl Iterator<Item = &'a str>) -> Vec<u64> {
        let mut reached = vec![0u64; self.commits.len()];
        for (bit, start) in starts.enumerate().take(AT_ONCE) {
            if let Some(place) = self.places.get(start) {
                reached[*place] |= 1 << bit;
            }
        }
        // Children come first, so whatever reaches a commit is known when its
        // turn comes.
        for (place, parents) in self.parents.iter().enumerate() {
            for parent in parents {
                reached[*parent] |= reached[place];
            }
        }
        reached
    }

    /// For every move, whether its old value is an ancestor of the new one.
    pub fn fast_forwards(&self, moves: &[Move<'_>]) -> Vec<bool> {
        let mut answers = Vec::with_capacity(moves.len());
        for moves in moves.chunks(AT_ONCE) {
            let reached = self.reached_from(moves.iter().map(|(_, new)| *new));
            answers.extend(moves.iter().enumerate().map(|(bit, (old, _))| {
                self.places
                    .get(*old)
                    .is_some_and(|place| reached[*place] & (1 << bit) != 0)
            }));
        }
        answers
    }

    /// For every move, the first of the commits it brings to its ref for which
    /// `find` has something to say.
    pub fn first_brought<T>(
        &self,
        moves: &[Move<'_>],
        mut find: impl FnMut(&str) -> Option<T>,
    ) -> Vec<Option<T>> {
        let mut answers = Vec::with_capacity(moves.len());
        for moves in moves.chunks(AT_ONCE) {
            let new = self.reached_from(moves.iter().map(|(_, new)| *new));
            let old = self.reached_from(moves.iter().map(|(old, _)| *old));
            for bit in 0..moves.len() {
                answers.push(
                    self.commits
                        .iter()
                        .enumerate()
                        .filter(|(place, _)| new[*place] & !old[*place] & (1 << bit) != 0)
                        .find_map(|(_, commit)| find(commit)),
                );
            }
        }
        answers
    }
}

/// The best commit that all of `olds` have in their history, or are. Without one
/// the whole history is read: it only spares work, so failing to find it is no
/// failure.
fn shared_ancestor(repo_path: &Path, olds: &HashSet<&str>, env: &[(&str, &str)]) -> Option<String> {
    let mut args = vec!["merge-base", "--octopus"];
    args.extend(olds.iter().copied());
    let output = gateway()
        .and_then(|git| git.run_with_env(&args, Some(repo_path), env))
        .ok()?;
    let shared = output.stdout_str().trim().to_string();
    (output.success() && !shared.is_empty()).then_some(shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tips(count: usize) -> Vec<String> {
        (0..count).map(|number| number.to_string()).collect()
    }

    /// Settle `tips`, of which `bad` fail, and count the questions.
    fn settle<'a>(tips: &'a [String], bad: &[usize]) -> (Suspects<'a>, usize) {
        let bad: HashSet<String> = bad.iter().map(usize::to_string).collect();
        let mut suspects = Suspects::among(tips);
        let mut questions = 0;
        while let Some(group) = suspects.question() {
            questions += 1;
            suspects.answer(!group.iter().any(|tip| bad.contains(tip)));
        }
        (suspects, questions)
    }

    #[test]
    fn suspects_are_told_apart_with_few_questions() {
        for (count, bad) in [
            (1, vec![0]),
            (2, vec![1]),
            (33, (0..33).collect()),
            (4000, vec![0]),
            (4000, vec![3999]),
            (4000, vec![17, 2500]),
        ] {
            let tips = tips(count);
            let (suspects, questions) = settle(&tips, &bad);
            let expected: HashSet<String> = bad.iter().map(usize::to_string).collect();
            let found: HashSet<String> =
                suspects.failing.iter().map(|tip| tip.to_string()).collect();
            assert_eq!(found, expected, "{count} tips");
            assert!(suspects.unsettled.is_empty(), "{count} tips, {bad:?} bad");
            assert!(questions <= SUSPECT_QUESTIONS);
        }
    }

    /// Out of questions, no failing tip may be left out of both answers.
    #[test]
    fn what_is_not_settled_is_said_to_be_so() {
        let tips = tips(4000);
        let bad: Vec<usize> = (0..4000).filter(|number| number % 3 == 0).collect();
        let (suspects, questions) = settle(&tips, &bad);
        assert_eq!(questions, SUSPECT_QUESTIONS);
        for number in bad {
            let tip = number.to_string();
            assert!(
                suspects.failing.contains(tip.as_str())
                    || suspects.unsettled.contains(tip.as_str()),
                "{tip} passes"
            );
        }
        for tip in &suspects.failing {
            assert_eq!(tip.parse::<usize>().unwrap() % 3, 0, "{tip} is good");
        }
    }

    /// More moves than fit into one pass, so every answer has to come from the
    /// right one.
    #[test]
    fn moves_beyond_one_pass_get_their_own_answers() {
        // A line of commits, the newest first.
        let commits: Vec<String> = (0..200).map(|number| format!("c{number}")).collect();
        let history = PushedHistory {
            parents: (0..200)
                .map(|place| {
                    if place == 199 {
                        vec![]
                    } else {
                        vec![place + 1]
                    }
                })
                .collect(),
            places: commits
                .iter()
                .enumerate()
                .map(|(place, commit)| (commit.clone(), place))
                .collect(),
            commits: commits.clone(),
        };
        let moves: Vec<Move<'_>> = (0..199)
            .map(|place| {
                let (newer, older) = (commits[place].as_str(), commits[place + 1].as_str());
                if place % 2 == 0 {
                    (older, newer)
                } else {
                    (newer, older)
                }
            })
            .collect();

        let forwards = history.fast_forwards(&moves);
        let brought = history.first_brought(&moves, |commit| Some(commit.to_string()));

        for (place, (_, new)) in moves.iter().enumerate() {
            let forward = place % 2 == 0;
            assert_eq!(forwards[place], forward, "move {place}");
            assert_eq!(
                brought[place].as_deref(),
                forward.then_some(*new),
                "move {place}"
            );
        }
    }
}

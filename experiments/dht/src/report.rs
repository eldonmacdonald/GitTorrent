//! Sums up how the lookups went.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use crate::node::Lookup;

/// How long a lookup may take to count for the goal.
const GOAL_TIME: Duration = Duration::from_secs(60);
/// How many of 100 lookups must be that fast.
const GOAL_PERCENT: usize = 90;

/// One lookup that was tried.
#[derive(Debug, Clone)]
pub struct Trial {
    pub found: bool,
    pub took: Duration,
    /// How it went, unless it was given up.
    pub lookup: Option<Lookup>,
}

impl Trial {
    fn meets_goal(&self) -> bool {
        self.found && self.took <= GOAL_TIME
    }
}

impl fmt::Display for Trial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let took = seconds(self.took);
        match &self.lookup {
            None => write!(f, "given up after {took}"),
            Some(lookup) => {
                let result = if self.found { "found" } else { "not found" };
                let answered = lookup.answers.len();
                let (steps, failed) = (lookup.steps, lookup.failed);
                write!(
                    f,
                    "{result} in {took}, steps: {steps}, nodes that answered: {answered}, that failed: {failed}"
                )
            }
        }
    }
}

/// The lookups before and after some of the nodes were stopped.
pub struct Report {
    pub before: Vec<Trial>,
    pub after: Vec<Trial>,
}

impl Report {
    pub fn meets_goal(&self) -> bool {
        let (fast, total) = (self.fast(), self.before.len() + self.after.len());
        total > 0 && fast * 100 >= total * GOAL_PERCENT
    }

    fn fast(&self) -> usize {
        let trials = self.before.iter().chain(&self.after);
        trials.filter(|trial| trial.meets_goal()).count()
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all: Vec<_> = self.before.iter().chain(&self.after).cloned().collect();
        let columns = [&self.before, &self.after, &all];
        writeln!(
            f,
            "{:<26}{:>12}{:>12}{:>12}",
            "", "Before stop", "After stop", "All"
        )?;
        let mut row = |name: &str, value: &dyn Fn(&[Trial]) -> String| {
            let [before, after, all] = columns.map(|trials| value(trials));
            writeln!(f, "{name:<26}{before:>12}{after:>12}{all:>12}")
        };
        row("Lookups", &|trials| trials.len().to_string())?;
        row("Succeeded", &|trials| {
            count(trials, |trial| trial.found).to_string()
        })?;
        row("Succeeded within 1 minute", &|trials| {
            count(trials, Trial::meets_goal).to_string()
        })?;
        // The rest is about those that succeeded.
        row("Typical time", &|trials| {
            show(percentile(&times(trials), 50))
        })?;
        row("9 of 10 took at most", &|trials| {
            show(percentile(&times(trials), 90))
        })?;
        row("Slowest time", &|trials| {
            show(percentile(&times(trials), 100))
        })?;
        for steps in steps(&all).into_keys() {
            let name = format!("Took {steps} step{}", if steps == 1 { "" } else { "s" });
            row(&name, &|trials| {
                let taken = self::steps(trials);
                taken.get(&steps).unwrap_or(&0).to_string()
            })?;
        }
        row("Typical answer of a node", &|trials| {
            let lookups = trials.iter().filter_map(|trial| trial.lookup.as_ref());
            let answers: Vec<_> = lookups.flat_map(|lookup| lookup.answers.clone()).collect();
            show(percentile(&answers, 50))
        })?;
        row("Nodes that didn't answer", &|trials| {
            let lookups = trials.iter().filter_map(|trial| trial.lookup.as_ref());
            lookups
                .map(|lookup| lookup.failed)
                .sum::<usize>()
                .to_string()
        })?;
        let result = if self.meets_goal() { "met" } else { "MISSED" };
        write!(
            f,
            "\nGoal: at least {GOAL_PERCENT} of 100 lookups succeed within 1 minute. It was {result}, with {} of {}.",
            self.fast(),
            all.len()
        )
    }
}

fn count(trials: &[Trial], matches: impl Fn(&Trial) -> bool) -> usize {
    trials.iter().filter(|trial| matches(trial)).count()
}

fn times(trials: &[Trial]) -> Vec<Duration> {
    let found = trials.iter().filter(|trial| trial.found);
    found.map(|trial| trial.took).collect()
}

/// How many of the successful lookups took how many steps.
fn steps(trials: &[Trial]) -> BTreeMap<usize, usize> {
    let mut steps = BTreeMap::new();
    for trial in trials.iter().filter(|trial| trial.found) {
        if let Some(lookup) = &trial.lookup {
            *steps.entry(lookup.steps).or_default() += 1;
        }
    }
    steps
}

/// The shortest time that at least this many percent of `times` don't exceed.
fn percentile(times: &[Duration], percent: usize) -> Option<Duration> {
    let mut times = times.to_vec();
    times.sort();
    let rank = (times.len() * percent).div_ceil(100);
    times.get(rank.checked_sub(1)?).copied()
}

fn show(time: Option<Duration>) -> String {
    time.map_or("-".to_owned(), seconds)
}

fn seconds(time: Duration) -> String {
    format!("{:.1} s", time.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(found: bool, seconds: u64, steps: usize) -> Trial {
        let lookup = Lookup {
            steps,
            answers: vec![Duration::from_secs(2); steps],
            failed: 1,
            ..Lookup::default()
        };
        Trial {
            found,
            took: Duration::from_secs(seconds),
            lookup: Some(lookup),
        }
    }

    #[test]
    fn the_goal_counts_only_lookups_that_succeed_in_time() {
        let report = |fast, slow, lost| Report {
            before: vec![trial(true, 60, 1); fast],
            after: [
                vec![trial(true, 61, 1); slow],
                vec![trial(false, 5, 1); lost],
            ]
            .concat(),
        };
        assert!(report(90, 5, 5).meets_goal());
        assert!(!report(89, 11, 0).meets_goal());
        assert!(!report(89, 0, 11).meets_goal());
        assert!(!report(0, 0, 0).meets_goal());
    }

    #[test]
    fn percentiles_are_times_that_were_measured() {
        let times: Vec<_> = (1..=10).rev().map(Duration::from_secs).collect();
        for (percent, expected) in [(50, 5), (90, 9), (100, 10), (1, 1)] {
            let expected = Some(Duration::from_secs(expected));
            assert_eq!(percentile(&times, percent), expected);
        }
        assert_eq!(percentile(&[], 50), None);
    }

    #[test]
    fn the_table_compares_before_and_after() {
        let given_up = Trial {
            found: false,
            took: Duration::from_secs(180),
            lookup: None,
        };
        let report = Report {
            before: vec![trial(true, 10, 1), trial(true, 20, 3)],
            after: vec![trial(true, 70, 3), given_up],
        };
        let report = report.to_string();
        let rows: Vec<_> = report
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        for row in [
            "Before stop After stop All",
            "Lookups 2 2 4",
            "Succeeded 2 1 3",
            "Succeeded within 1 minute 2 0 2",
            "Typical time 10.0 s 70.0 s 20.0 s",
            "Slowest time 20.0 s 70.0 s 70.0 s",
            "Took 1 step 1 0 1",
            "Took 3 steps 1 1 2",
            "Typical answer of a node 2.0 s 2.0 s 2.0 s",
            "Nodes that didn't answer 2 1 3",
            "Goal: at least 90 of 100 lookups succeed within 1 minute. It was MISSED, with 2 of 4.",
        ] {
            assert!(rows.iter().any(|line| line == row), "{row}\n{report}");
        }
    }

    #[test]
    fn a_trial_says_how_it_went() {
        assert_eq!(
            trial(true, 12, 2).to_string(),
            "found in 12.0 s, steps: 2, nodes that answered: 2, that failed: 1"
        );
        assert!(trial(false, 12, 2).to_string().starts_with("not found in"));
    }
}

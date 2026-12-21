//! Known-failure files: the cases that a target may fail, and the EIP that each waits for.
//!
//! A run compares its results with the file: every case in the file must fail, every case
//! outside it must pass, and every entry must name a case that the target selects. A run that
//! differs fails with the exact cases that differ. The file is data, not a filter: a failure
//! that the file does not list is a finding, not something to record by rewriting.

use std::{
	collections::{BTreeMap, BTreeSet},
	fmt,
	path::{Path, PathBuf},
};

use crate::{CaseResult, RunSummary};

/// EIP-7702, set code for EOAs: the runner cannot execute an authorization list yet.
pub const EIP_7702: &str = "EIP-7702";

/// EIP-2537, the BLS12-381 precompiles at `0x0b` to `0x11`.
pub const EIP_2537: &str = "EIP-2537";

/// The EIPs that a known failure may wait for.
pub const LABELS: [&str; 2] = [EIP_7702, EIP_2537];

/// One case that a target is allowed to fail, and the EIP that it waits for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KnownFailure {
	pub id: String,
	pub eip: &'static str,
}

#[derive(Debug)]
pub enum KnownFailureError {
	Line {
		line: usize,
		reason: String,
	},
	Order {
		line: usize,
		id: String,
		previous: String,
	},
	Read {
		path: PathBuf,
		source: std::io::Error,
	},
	Write {
		path: PathBuf,
		source: std::io::Error,
	},
	Unlabelled {
		id: String,
	},
	Mismatch {
		unexpected: Vec<(String, String)>,
		passed: Vec<String>,
		missing: Vec<String>,
	},
}

impl fmt::Display for KnownFailureError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Line { line, reason } => {
				write!(f, "known-failure file line {line}: {reason}")
			}
			Self::Order { line, id, previous } => write!(
				f,
				"known-failure file line {line}: {id:?} does not follow {previous:?}; the file is \
				 sorted by case ID and lists each case once"
			),
			Self::Read { path, source } => {
				write!(f, "failed to read {}: {source}", path.display())
			}
			Self::Write { path, source } => {
				write!(f, "failed to write {}: {source}", path.display())
			}
			Self::Unlabelled { id } => write!(
				f,
				"case {id:?} fails and has no known-failure label; add it to the file with the \
				 EIP that it waits for"
			),
			Self::Mismatch {
				unexpected,
				passed,
				missing,
			} => {
				writeln!(
					f,
					"the run does not match the known-failure file: {} unlisted failures, {} \
					 listed cases passed, {} listed cases are missing",
					unexpected.len(),
					passed.len(),
					missing.len()
				)?;
				for (id, detail) in unexpected {
					writeln!(f, "  unlisted failure: {id}\n    {detail}")?;
				}
				for id in passed {
					writeln!(f, "  listed case passed: {id}")?;
				}
				for id in missing {
					writeln!(f, "  listed case is missing: {id}")?;
				}
				Ok(())
			}
		}
	}
}

impl std::error::Error for KnownFailureError {}

/// Parses a known-failure file: one `<case id> <EIP>` line per case, sorted by case ID.
pub fn parse(text: &str) -> Result<Vec<KnownFailure>, KnownFailureError> {
	let mut failures: Vec<KnownFailure> = Vec::new();
	for (index, line) in text.lines().enumerate() {
		let number = index + 1;
		let line = line.trim();
		if line.is_empty() {
			continue;
		}
		// The EIP label is the last token, since a case ID can itself contain a space.
		let Some((id, label)) = line.rsplit_once(' ') else {
			return Err(KnownFailureError::Line {
				line: number,
				reason: format!("{line:?} is not a case ID followed by an EIP"),
			});
		};
		let Some(eip) = LABELS.iter().copied().find(|candidate| *candidate == label) else {
			return Err(KnownFailureError::Line {
				line: number,
				reason: format!("unknown EIP label {label:?}; the labels are {LABELS:?}"),
			});
		};
		if let Some(previous) = failures.last()
			&& previous.id.as_str() >= id
		{
			return Err(KnownFailureError::Order {
				line: number,
				id: id.to_owned(),
				previous: previous.id.clone(),
			});
		}
		failures.push(KnownFailure {
			id: id.to_owned(),
			eip,
		});
	}
	Ok(failures)
}

/// Formats a known-failure file, one line per case.
pub fn format(failures: &[KnownFailure]) -> String {
	let mut text = String::new();
	for failure in failures {
		text.push_str(&failure.id);
		text.push(' ');
		text.push_str(failure.eip);
		text.push('\n');
	}
	text
}

/// Reads and parses a known-failure file.
pub fn read(path: &Path) -> Result<Vec<KnownFailure>, KnownFailureError> {
	let text = std::fs::read_to_string(path).map_err(|source| KnownFailureError::Read {
		path: path.to_owned(),
		source,
	})?;
	parse(&text)
}

/// Formats and writes a known-failure file.
pub fn write(path: &Path, failures: &[KnownFailure]) -> Result<(), KnownFailureError> {
	std::fs::write(path, format(failures)).map_err(|source| KnownFailureError::Write {
		path: path.to_owned(),
		source,
	})
}

fn labels(listed: &[KnownFailure]) -> BTreeMap<&str, &'static str> {
	listed
		.iter()
		.map(|failure| (failure.id.as_str(), failure.eip))
		.collect()
}

/// Checks a run against a known-failure file. A run of part of a target checks the cases that
/// it selects, and only a run of the complete target also requires every listed case to be
/// selected.
pub fn check(
	summary: &RunSummary,
	listed: &[KnownFailure],
	complete: bool,
) -> Result<(), KnownFailureError> {
	let labels = labels(listed);
	let mut unexpected = Vec::new();
	let mut passed = Vec::new();
	let mut selected = BTreeSet::new();
	for result in &summary.results {
		selected.insert(result.id());
		match result {
			CaseResult::Passed { id } if labels.contains_key(id.as_str()) => {
				passed.push(id.clone())
			}
			CaseResult::Failed { id, detail } if !labels.contains_key(id.as_str()) => {
				unexpected.push((id.clone(), detail.clone()));
			}
			_ => {}
		}
	}
	let missing = if complete {
		labels
			.keys()
			.filter(|id| !selected.contains(**id))
			.map(|id| (*id).to_owned())
			.collect::<Vec<_>>()
	} else {
		Vec::new()
	};
	if unexpected.is_empty() && passed.is_empty() && missing.is_empty() {
		Ok(())
	} else {
		Err(KnownFailureError::Mismatch {
			unexpected,
			passed,
			missing,
		})
	}
}

/// Rewrites the file from a run: every case that failed keeps the label that the file gives it,
/// and a case that now passes is dropped. A failing case that the file does not label is
/// refused, because only a reviewer can say which EIP it waits for.
pub fn rewrite(
	summary: &RunSummary,
	listed: &[KnownFailure],
) -> Result<Vec<KnownFailure>, KnownFailureError> {
	let labels = labels(listed);
	let mut failures = Vec::new();
	for result in &summary.results {
		if let CaseResult::Failed { id, .. } = result {
			let eip = labels
				.get(id.as_str())
				.copied()
				.ok_or_else(|| KnownFailureError::Unlabelled { id: id.clone() })?;
			failures.push(KnownFailure {
				id: id.clone(),
				eip,
			});
		}
	}
	failures.sort_by(|left, right| left.id.cmp(&right.id));
	Ok(failures)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::CaseResult;

	fn summary(results: &[(&str, bool)]) -> RunSummary {
		let results = results
			.iter()
			.map(|(id, passed)| {
				if *passed {
					CaseResult::Passed {
						id: (*id).to_owned(),
					}
				} else {
					CaseResult::Failed {
						id: (*id).to_owned(),
						detail: "detail".to_owned(),
					}
				}
			})
			.collect::<Vec<_>>();
		let passed = results.iter().filter(|result| result.passed()).count();
		RunSummary {
			target: "Prague".to_owned(),
			selected: results.len(),
			passed,
			failed: results.len() - passed,
			results,
		}
	}

	fn listed(entries: &[(&str, &'static str)]) -> Vec<KnownFailure> {
		entries
			.iter()
			.map(|(id, eip)| KnownFailure {
				id: (*id).to_owned(),
				eip,
			})
			.collect()
	}

	#[test]
	fn an_exact_match_passes() {
		let summary = summary(&[("a", false), ("b", true)]);
		let file = listed(&[("a", EIP_7702)]);
		assert!(check(&summary, &file, true).is_ok());
	}

	#[test]
	fn a_listed_case_that_passes_fails_the_run() {
		let summary = summary(&[("a", true)]);
		let file = listed(&[("a", EIP_7702)]);
		assert!(matches!(
			check(&summary, &file, true),
			Err(KnownFailureError::Mismatch { passed, .. }) if passed == ["a"]
		));
	}

	#[test]
	fn an_unlisted_failure_fails_the_run() {
		let summary = summary(&[("a", false), ("b", false)]);
		let file = listed(&[("a", EIP_7702)]);
		assert!(matches!(
			check(&summary, &file, true),
			Err(KnownFailureError::Mismatch { unexpected, .. })
				if unexpected.len() == 1 && unexpected[0].0 == "b"
		));
	}

	#[test]
	fn a_partial_run_checks_only_the_cases_that_it_selects() {
		let summary = summary(&[("a", false)]);
		let file = listed(&[("a", EIP_7702), ("b", EIP_2537)]);
		assert!(check(&summary, &file, false).is_ok());
	}

	#[test]
	fn a_listed_case_that_the_target_lacks_fails_the_run() {
		let summary = summary(&[("a", false)]);
		let file = listed(&[("a", EIP_7702), ("b", EIP_2537)]);
		assert!(matches!(
			check(&summary, &file, true),
			Err(KnownFailureError::Mismatch { missing, .. }) if missing == ["b"]
		));
	}

	#[test]
	fn parsing_round_trips_through_formatting() {
		let text = format(&listed(&[("a", EIP_7702), ("b", EIP_2537)]));
		assert_eq!(text, "a EIP-7702\nb EIP-2537\n");
		assert_eq!(
			parse(&text).unwrap(),
			listed(&[("a", EIP_7702), ("b", EIP_2537)])
		);
		// A case ID can contain a space, so the label is the last token.
		let spaced = listed(&[("a b-] e(P,Q)!= 1", EIP_2537)]);
		assert_eq!(parse(&format(&spaced)).unwrap(), spaced);
		assert_eq!(parse("").unwrap(), vec![]);
	}

	#[test]
	fn parsing_refuses_unknown_labels_and_unsorted_files() {
		assert!(matches!(
			parse("a EIP-9999\n"),
			Err(KnownFailureError::Line { line: 1, .. })
		));
		assert!(matches!(
			parse("b EIP-7702\na EIP-2537\n"),
			Err(KnownFailureError::Order { line: 2, .. })
		));
		assert!(matches!(
			parse("a EIP-7702\na EIP-2537\n"),
			Err(KnownFailureError::Order { line: 2, .. })
		));
		assert!(matches!(
			parse("a\n"),
			Err(KnownFailureError::Line { line: 1, .. })
		));
	}

	#[test]
	fn rewriting_keeps_labels_and_drops_cases_that_pass() {
		let summary = summary(&[("a", false), ("b", true), ("c", false)]);
		let file = listed(&[("a", EIP_2537), ("b", EIP_7702), ("c", EIP_7702)]);
		assert_eq!(
			rewrite(&summary, &file).unwrap(),
			listed(&[("a", EIP_2537), ("c", EIP_7702)])
		);
	}

	#[test]
	fn the_committed_known_failure_files_parse() {
		let cancun = parse(include_str!("../known-failures/Cancun.txt")).unwrap();
		assert!(cancun.is_empty());
		let prague = parse(include_str!("../known-failures/Prague.txt")).unwrap();
		assert!(!prague.is_empty());
		assert!(
			prague
				.iter()
				.all(|failure| failure.eip == EIP_2537 || failure.eip == EIP_7702)
		);
	}

	#[test]
	fn rewriting_refuses_a_failure_without_a_label() {
		let summary = summary(&[("new", false)]);
		assert!(matches!(
			rewrite(&summary, &[]),
			Err(KnownFailureError::Unlabelled { id }) if id == "new"
		));
	}
}

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use spectests::{CaseResult, RunOptions, RunSummary, exit_code, known, run};

#[derive(Debug, Parser)]
#[command(about = "Run pinned EELS state-test fixtures against rust-evm")]
struct Args {
	/// Extracted fixture root containing `.meta/index.json`.
	#[arg(long)]
	fixtures: PathBuf,
	/// Pinned fixture target.
	#[arg(long, default_value = "Cancun")]
	target: String,
	/// Run an exact fixture ID. Repeat to select multiple cases.
	#[arg(long = "case")]
	cases: Vec<String>,
	/// Number of fixture files to execute concurrently.
	#[arg(long)]
	jobs: Option<usize>,
	/// Known-failure file to compare the run with. By default the runner reads
	/// `spectests/known-failures/<target>.txt` from its working directory.
	#[arg(long)]
	known_failures: Option<PathBuf>,
	/// Rewrite the known-failure file from this run, keeping the label of every case that
	/// still fails.
	#[arg(long)]
	rewrite_known_failures: bool,
}

fn main() -> ExitCode {
	let args = Args::parse();
	let result = run(&RunOptions {
		fixtures: args.fixtures.clone(),
		target: args.target.clone(),
		cases: args.cases.clone(),
		jobs: args.jobs,
	});
	let summary = match &result {
		Ok(summary) => summary,
		Err(error) => {
			eprintln!("fixture error: {error}");
			return ExitCode::from(2);
		}
	};
	if !args.cases.is_empty() {
		if args.rewrite_known_failures {
			eprintln!("rewriting a known-failure file needs a run of the complete target");
			return ExitCode::from(2);
		}
		for result in &summary.results {
			if let CaseResult::Failed { id, detail } = result {
				eprintln!("FAILED {id}\n  {detail}");
			}
		}
		print_summary(summary);
		return ExitCode::from(exit_code(&result));
	}

	let path = args
		.known_failures
		.clone()
		.unwrap_or_else(|| default_known_failures(&args.target));
	if args.rewrite_known_failures {
		let listed = match known::read(&path) {
			Ok(listed) => listed,
			Err(error) => {
				eprintln!("{error}");
				return ExitCode::from(2);
			}
		};
		let updated = match known::rewrite(summary, &listed) {
			Ok(updated) => updated,
			Err(error) => {
				eprintln!("{error}");
				return ExitCode::from(1);
			}
		};
		if let Err(error) = known::write(&path, &updated) {
			eprintln!("{error}");
			return ExitCode::from(2);
		}
		print_summary(summary);
		println!(
			"wrote {} known failures to {}",
			updated.len(),
			path.display()
		);
		return ExitCode::from(0);
	}
	let listed = match known::read(&path) {
		Ok(listed) => listed,
		Err(error) => {
			eprintln!("{error}");
			return ExitCode::from(2);
		}
	};
	match known::check(summary, &listed) {
		Ok(()) => {
			print_summary(summary);
			ExitCode::from(0)
		}
		Err(error) => {
			eprintln!("{error}");
			print_summary(summary);
			ExitCode::from(1)
		}
	}
}

fn print_summary(summary: &RunSummary) {
	println!(
		"{}: selected={} passed={} failed={} skipped=0",
		summary.target, summary.selected, summary.passed, summary.failed
	);
}

fn default_known_failures(target: &str) -> PathBuf {
	PathBuf::from("spectests")
		.join("known-failures")
		.join(format!("{target}.txt"))
}

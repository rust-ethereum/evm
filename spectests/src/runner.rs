use std::{
	collections::{BTreeMap, BTreeSet},
	fs::File,
	io::BufReader,
	path::{Component, Path, PathBuf},
};

use rayon::prelude::*;

use crate::{
	execute::execute_case,
	schema::{FixtureFile, FixtureIndex, FixtureIndexEntry, ReleaseManifest, ReleaseTarget},
};

const RELEASE_MANIFEST: &str = include_str!("../fixtures-release.json");

#[derive(Clone, Debug)]
pub struct RunOptions {
	pub fixtures: PathBuf,
	pub target: String,
	pub cases: Vec<String>,
	pub jobs: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaseResult {
	Passed { id: String },
	Failed { id: String, detail: String },
}

impl CaseResult {
	pub fn id(&self) -> &str {
		match self {
			Self::Passed { id } | Self::Failed { id, .. } => id,
		}
	}

	pub fn passed(&self) -> bool {
		matches!(self, Self::Passed { .. })
	}
}

#[derive(Clone, Debug)]
pub struct RunSummary {
	pub target: String,
	pub selected: usize,
	pub passed: usize,
	pub failed: usize,
	pub results: Vec<CaseResult>,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
	#[error("failed to parse embedded fixture release manifest: {0}")]
	Manifest(serde_json::Error),
	#[error("unknown target {target:?}; manifest targets: {available}")]
	UnknownTarget { target: String, available: String },
	#[error("invalid worker count 0")]
	ZeroJobs,
	#[error("failed to open {path}: {source}")]
	Open {
		path: PathBuf,
		source: std::io::Error,
	},
	#[error("failed to parse {path}: {source}")]
	Json {
		path: PathBuf,
		source: serde_json::Error,
	},
	#[error("fixture index root hash {actual} does not match pinned release root {expected}")]
	IndexRoot { actual: String, expected: String },
	#[error("fixture index selected no cases for target {0}")]
	NoCases(String),
	#[error("requested case IDs were not found: {0}")]
	MissingCases(String),
	#[error("target {target} selected {actual} cases; pinned release requires {expected}")]
	Count {
		target: String,
		actual: usize,
		expected: usize,
	},
	#[error("unsafe fixture index path {0:?}")]
	UnsafePath(String),
	#[error("fixture file {path} does not contain indexed case {id:?}")]
	MissingIndexedFixture { path: PathBuf, id: String },
	#[error("fixture hash for {id:?} is {actual:?}, index requires {expected:?}")]
	FixtureHash {
		id: String,
		actual: String,
		expected: String,
	},
	#[error("failed to create worker pool: {0}")]
	WorkerPool(String),
}

pub fn release_manifest() -> Result<ReleaseManifest, RunError> {
	serde_json::from_str(RELEASE_MANIFEST).map_err(RunError::Manifest)
}

pub fn run(options: &RunOptions) -> Result<RunSummary, RunError> {
	if options.jobs == Some(0) {
		return Err(RunError::ZeroJobs);
	}
	let manifest = release_manifest()?;
	let target = manifest
		.targets
		.get(&options.target)
		.ok_or_else(|| RunError::UnknownTarget {
			target: options.target.clone(),
			available: manifest
				.targets
				.keys()
				.cloned()
				.collect::<Vec<_>>()
				.join(", "),
		})?;
	let index_path = options.fixtures.join(".meta/index.json");
	let index: FixtureIndex = read_json(&index_path)?;
	if index.root_hash != manifest.index_root_hash {
		return Err(RunError::IndexRoot {
			actual: index.root_hash,
			expected: manifest.index_root_hash,
		});
	}
	let selected = select_entries(&index, &options.target, target, &options.cases)?;
	let groups = group_entries(selected);
	let execute = || {
		groups
			.par_iter()
			.map(|(path, entries)| run_file(&options.fixtures, path, entries, &options.target))
			.collect::<Result<Vec<Vec<CaseResult>>, RunError>>()
	};
	let chunks = match options.jobs {
		Some(jobs) => rayon::ThreadPoolBuilder::new()
			.num_threads(jobs)
			.build()
			.map_err(|error| RunError::WorkerPool(error.to_string()))?
			.install(execute)?,
		None => execute()?,
	};
	let mut results = chunks.into_iter().flatten().collect::<Vec<_>>();
	results.sort_by(|left, right| left.id().cmp(right.id()));
	let passed = results.iter().filter(|result| result.passed()).count();
	let failed = results.len() - passed;
	Ok(RunSummary {
		target: options.target.clone(),
		selected: results.len(),
		passed,
		failed,
		results,
	})
}

/// The process exit status of a run: 0 when every selected case passed, 1 when a case failed,
/// and 2 when the fixtures or the release manifest could not be run at all.
pub fn exit_code(result: &Result<RunSummary, RunError>) -> u8 {
	match result {
		Ok(summary) if summary.failed == 0 => 0,
		Ok(_) => 1,
		Err(_) => 2,
	}
}

fn select_entries<'a>(
	index: &'a FixtureIndex,
	target_name: &str,
	target: &ReleaseTarget,
	case_ids: &[String],
) -> Result<Vec<&'a FixtureIndexEntry>, RunError> {
	let prefix = format!("{}/", target.path.trim_end_matches('/'));
	let requested = case_ids.iter().map(String::as_str).collect::<BTreeSet<_>>();
	let mut selected = index
		.test_cases
		.iter()
		.filter(|entry| {
			entry.fork == target_name
				&& entry.format == target.format
				&& entry.json_path.starts_with(&prefix)
				&& (requested.is_empty() || requested.contains(entry.id.as_str()))
		})
		.collect::<Vec<_>>();
	selected.sort_by(|left, right| left.id.cmp(&right.id));
	if !requested.is_empty() {
		let found = selected
			.iter()
			.map(|entry| entry.id.as_str())
			.collect::<BTreeSet<_>>();
		let missing = requested.difference(&found).copied().collect::<Vec<_>>();
		if !missing.is_empty() {
			return Err(RunError::MissingCases(missing.join(", ")));
		}
	} else if selected.is_empty() {
		return Err(RunError::NoCases(target_name.to_owned()));
	} else if selected.len() != target.expected_count {
		return Err(RunError::Count {
			target: target_name.to_owned(),
			actual: selected.len(),
			expected: target.expected_count,
		});
	}
	Ok(selected)
}

fn group_entries(entries: Vec<&FixtureIndexEntry>) -> BTreeMap<String, Vec<&FixtureIndexEntry>> {
	let mut groups = BTreeMap::<String, Vec<&FixtureIndexEntry>>::new();
	for entry in entries {
		groups
			.entry(entry.json_path.clone())
			.or_default()
			.push(entry);
	}
	groups
}

fn run_file(
	fixtures_root: &Path,
	json_path: &str,
	entries: &[&FixtureIndexEntry],
	target: &str,
) -> Result<Vec<CaseResult>, RunError> {
	let relative = Path::new(json_path);
	if relative.is_absolute()
		|| relative.components().any(|component| {
			matches!(
				component,
				Component::ParentDir | Component::RootDir | Component::Prefix(_)
			)
		}) {
		return Err(RunError::UnsafePath(json_path.to_owned()));
	}
	let path = fixtures_root.join(relative);
	let file: FixtureFile = read_json(&path)?;
	entries
		.iter()
		.map(|entry| {
			let fixture = file
				.get(&entry.id)
				.ok_or_else(|| RunError::MissingIndexedFixture {
					path: path.clone(),
					id: entry.id.clone(),
				})?;
			let actual_hash = fixture
				.info
				.get("hash")
				.and_then(serde_json::Value::as_str)
				.unwrap_or_default();
			if !equal_hex_integer(actual_hash, &entry.fixture_hash) {
				return Err(RunError::FixtureHash {
					id: entry.id.clone(),
					actual: actual_hash.to_owned(),
					expected: entry.fixture_hash.clone(),
				});
			}
			Ok(match execute_case(fixture, target) {
				Ok(()) => CaseResult::Passed {
					id: entry.id.clone(),
				},
				Err(error) => CaseResult::Failed {
					id: entry.id.clone(),
					detail: error.detail,
				},
			})
		})
		.collect()
}

fn equal_hex_integer(left: &str, right: &str) -> bool {
	fn normalized(value: &str) -> Option<&str> {
		let digits = value.strip_prefix("0x")?;
		if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
			return None;
		}
		let digits = digits.trim_start_matches('0');
		Some(if digits.is_empty() { "0" } else { digits })
	}
	match (normalized(left), normalized(right)) {
		(Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
		_ => false,
	}
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, RunError> {
	let file = File::open(path).map_err(|source| RunError::Open {
		path: path.to_owned(),
		source,
	})?;
	serde_json::from_reader(BufReader::new(file)).map_err(|source| RunError::Json {
		path: path.to_owned(),
		source,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn target() -> ReleaseTarget {
		ReleaseTarget {
			path: "state_tests/for_cancun".into(),
			format: "state_test".into(),
			expected_count: 2,
		}
	}

	fn index() -> FixtureIndex {
		FixtureIndex {
			root_hash: "root".into(),
			created_at: None,
			test_count: 3,
			test_cases: vec![
				FixtureIndexEntry {
					id: "case-b".into(),
					fixture_hash: "b".into(),
					fork: "Cancun".into(),
					format: "state_test".into(),
					json_path: "state_tests/for_cancun/b.json".into(),
				},
				FixtureIndexEntry {
					id: "case-a".into(),
					fixture_hash: "a".into(),
					fork: "Cancun".into(),
					format: "state_test".into(),
					json_path: "state_tests/for_cancun/a.json".into(),
				},
				FixtureIndexEntry {
					id: "wrong-format".into(),
					fixture_hash: "c".into(),
					fork: "Cancun".into(),
					format: "blockchain_test".into(),
					json_path: "state_tests/for_cancun/c.json".into(),
				},
			],
		}
	}

	#[test]
	fn selection_is_strict_and_sorted() {
		let index = index();
		let selected = select_entries(&index, "Cancun", &target(), &[]).unwrap();
		assert_eq!(
			selected
				.iter()
				.map(|entry| entry.id.as_str())
				.collect::<Vec<_>>(),
			["case-a", "case-b"]
		);
	}

	#[test]
	fn missing_exact_case_is_an_error() {
		let error = select_entries(&index(), "Cancun", &target(), &["absent".into()]).unwrap_err();
		assert!(matches!(error, RunError::MissingCases(_)));
	}

	#[test]
	fn embedded_release_manifest_is_valid() {
		let manifest = release_manifest().unwrap();
		assert_eq!(manifest.repository, "ethereum/execution-specs");
		assert_eq!(manifest.release, "tests@v21.0.3");
		assert_eq!(
			manifest.asset,
			"https://github.com/ethereum/execution-specs/releases/download/tests%40v21.0.3/fixtures.tar.gz"
		);
		assert_eq!(
			manifest.sha256,
			"46bd48fb71a23da084218fe856fe442ab0c8d00c85c1c1aead0d2a965804fd24"
		);
		assert_eq!(
			manifest.index_root_hash,
			"0xb48ee192e6a5ebc40a8ca0367d32f4b561e678811ae2fc257dc3628c0789c025"
		);
		let cancun = &manifest.targets["Cancun"];
		assert_eq!(cancun.path, "state_tests/for_cancun");
		assert_eq!(cancun.format, "state_test");
		assert_eq!(cancun.expected_count, 11_569);
		let prague = &manifest.targets["Prague"];
		assert_eq!(prague.path, "state_tests/for_prague");
		assert_eq!(prague.format, "state_test");
		assert_eq!(prague.expected_count, 13_919);
	}

	/// The state root of an empty trie, which a refused transaction leaves behind.
	const EMPTY_STATE_ROOT: &str =
		"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";

	/// A state test whose transaction validation refuses the chain ID that the signed envelope
	/// commits to (1) against the test's chain (2), so an empty state must remain and the
	/// transaction's other fields do not matter.
	fn refused_fixture(state_hash: &str, fixture_hash: &str) -> serde_json::Value {
		serde_json::json!({
			"env": {
				"currentCoinbase": "0x0000000000000000000000000000000000000000",
				"currentGasLimit": "0x10000000",
				"currentNumber": "0x00",
				"currentTimestamp": "0x01",
				"currentRandom": "0x0000000000000000000000000000000000000000000000000000000000000000",
				"currentDifficulty": "0x00",
				"currentBaseFee": "0x07",
				"currentExcessBlobGas": "0x00"
			},
			"pre": {},
			"transaction": {
				"chainId": "0x01",
				"nonce": "0x00",
				"maxPriorityFeePerGas": "0x00",
				"maxFeePerGas": "0x07",
				"gasLimit": ["0x07270e00"],
				"to": "",
				"value": ["0x00"],
				"data": ["0x60006000fd"],
				"accessLists": [[]],
				"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff"
			},
			"post": {
				"Cancun": [{
					"hash": state_hash,
					"logs": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
					"txbytes": "0x02f855018080078407270e0080808560006000fdc080a01fd91d3b5b66a81abd2093093a4ef8b746f86a9a5f8af58ac6d0cc1e6c1ee3c3a03a7d3643cdf5063d3e94894485097f0e0759f8c176eba06ef03f27d87cc02779",
					"indexes": {"data": 0, "gas": 0, "value": 0},
					"expectException": "TransactionException.INVALID_CHAINID|TransactionException.INSUFFICIENT_ACCOUNT_FUNDS"
				}]
			},
			"config": {
				"chainid": "0x02",
				"blobSchedule": {
					"Cancun": {
						"target": "0x03",
						"max": "0x06",
						"baseFeeUpdateFraction": "0x32f0ed"
					}
				}
			},
			"_info": {"hash": fixture_hash}
		})
	}

	/// Writes a two-case fixture tree that the pinned manifest accepts, so that the run itself,
	/// and the exit status that the binary derives from it, are exercised end to end.
	#[test]
	fn exit_codes_follow_the_run_result() {
		let root =
			std::env::temp_dir().join(format!("spectests-exit-codes-{}", std::process::id()));
		let fixtures = root.join("fixtures");
		std::fs::create_dir_all(fixtures.join("state_tests/for_cancun")).unwrap();
		std::fs::create_dir_all(fixtures.join(".meta")).unwrap();
		let manifest = release_manifest().unwrap();
		let index = serde_json::json!({
			"root_hash": manifest.index_root_hash,
			"test_count": 2,
			"test_cases": [
				{
					"id": "pass",
					"fixture_hash": "0x01",
					"fork": "Cancun",
					"format": "state_test",
					"json_path": "state_tests/for_cancun/pass.json"
				},
				{
					"id": "fail",
					"fixture_hash": "0x02",
					"fork": "Cancun",
					"format": "state_test",
					"json_path": "state_tests/for_cancun/fail.json"
				}
			]
		});
		std::fs::write(
			fixtures.join(".meta/index.json"),
			serde_json::to_string(&index).unwrap(),
		)
		.unwrap();
		let pass = serde_json::json!({"pass": refused_fixture(EMPTY_STATE_ROOT, "0x01")});
		std::fs::write(
			fixtures.join("state_tests/for_cancun/pass.json"),
			serde_json::to_string(&pass).unwrap(),
		)
		.unwrap();
		let fail = serde_json::json!({
			"fail": refused_fixture(&format!("0x{:064x}", 1), "0x02")
		});
		std::fs::write(
			fixtures.join("state_tests/for_cancun/fail.json"),
			serde_json::to_string(&fail).unwrap(),
		)
		.unwrap();

		let options = |cases: &[&str]| RunOptions {
			fixtures: fixtures.clone(),
			target: "Cancun".into(),
			cases: cases.iter().map(|case| (*case).to_owned()).collect(),
			jobs: Some(1),
		};

		let passed = run(&options(&["pass"]));
		assert_eq!(exit_code(&passed), 0);
		assert_eq!(passed.unwrap().failed, 0);

		let failed = run(&options(&["fail"]));
		assert_eq!(exit_code(&failed), 1);
		assert_eq!(failed.unwrap().failed, 1);

		let missing = run(&options(&["absent"]));
		assert_eq!(exit_code(&missing), 2);
		assert!(matches!(missing, Err(RunError::MissingCases(_))));

		std::fs::remove_dir_all(&root).ok();
	}

	#[test]
	fn fixture_hashes_allow_omitted_leading_zeroes() {
		assert!(equal_hex_integer("0x03e17c", "0x3e17c"));
		assert!(!equal_hex_integer("0x03e17c", "0x4e17c"));
	}
}

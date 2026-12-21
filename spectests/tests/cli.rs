//! Runs the binary against a small fixture tree and checks the exit status that it reports.

use std::{
	fs,
	path::{Path, PathBuf},
	process::Command,
};

use spectests::schema::ReleaseManifest;

/// The state root of an empty trie and the logs hash of no logs, which a refused transaction
/// leaves behind.
const EMPTY_STATE_ROOT: &str = "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";
const EMPTY_LOGS_HASH: &str = "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347";

/// A Cancun state test whose signed envelope commits to chain 1 while the test's chain is 2,
/// so the transaction is refused and an empty state remains.
fn fixture(expect_exception: Option<&str>, hash: &str) -> serde_json::Value {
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
				"hash": EMPTY_STATE_ROOT,
				"logs": EMPTY_LOGS_HASH,
				"txbytes": "0x02f855018080078407270e0080808560006000fdc080a01fd91d3b5b66a81abd2093093a4ef8b746f86a9a5f8af58ac6d0cc1e6c1ee3c3a03a7d3643cdf5063d3e94894485097f0e0759f8c176eba06ef03f27d87cc02779",
				"indexes": {"data": 0, "gas": 0, "value": 0},
				"expectException": expect_exception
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
		"_info": {"hash": hash}
	})
}

/// Writes a fixture tree that the runner accepts: the pinned index root, one case that is
/// refused with the expected exception, and one that is refused without one.
fn tree() -> PathBuf {
	let manifest: ReleaseManifest =
		serde_json::from_str(include_str!("../fixtures-release.json")).expect("release manifest");
	let root = std::env::temp_dir().join(format!("spectests-cli-{}", std::process::id()));
	let fixtures = root.join("fixtures");
	fs::create_dir_all(fixtures.join(".meta")).expect("fixture metadata");
	fs::create_dir_all(fixtures.join("state_tests/for_cancun")).expect("fixture directory");
	let index = serde_json::json!({
		"root_hash": manifest.index_root_hash,
		"test_count": 2,
		"test_cases": [
			{
				"id": "fail",
				"fixture_hash": "0x02",
				"fork": "Cancun",
				"format": "state_test",
				"json_path": "state_tests/for_cancun/fail.json"
			},
			{
				"id": "pass",
				"fixture_hash": "0x01",
				"fork": "Cancun",
				"format": "state_test",
				"json_path": "state_tests/for_cancun/pass.json"
			}
		]
	});
	fs::write(fixtures.join(".meta/index.json"), index.to_string()).expect("fixture index");
	let pass = serde_json::json!({
		"pass": fixture(Some("TransactionException.INVALID_CHAINID"), "0x01")
	});
	fs::write(
		fixtures.join("state_tests/for_cancun/pass.json"),
		pass.to_string(),
	)
	.expect("passing case");
	let fail = serde_json::json!({"fail": fixture(None, "0x02")});
	fs::write(
		fixtures.join("state_tests/for_cancun/fail.json"),
		fail.to_string(),
	)
	.expect("failing case");
	root
}

fn known_failures(root: &Path, name: &str, ids: &[&str]) -> PathBuf {
	let path = root.join(name);
	let text = ids
		.iter()
		.map(|id| format!("{id} EIP-7702\n"))
		.collect::<String>();
	fs::write(&path, text).expect("known-failure file");
	path
}

/// Runs the binary and returns its exit status and standard error.
fn run(args: &[&str]) -> (i32, String) {
	let output = Command::new(env!("CARGO_BIN_EXE_spectests"))
		.args(args)
		.output()
		.expect("run the binary");
	(
		output.status.code().expect("exit status"),
		String::from_utf8_lossy(&output.stderr).into_owned(),
	)
}

#[test]
fn the_binary_reports_the_run_outcome_in_its_exit_status() {
	let root = tree();
	let fixtures = root.join("fixtures");
	let fixtures = fixtures.to_str().expect("fixture path");
	let failing = known_failures(&root, "fail.txt", &["fail"]);
	let failing = failing.to_str().expect("known-failure path");
	let passing = known_failures(&root, "pass.txt", &["pass"]);
	let passing = passing.to_str().expect("known-failure path");
	let absent = root.join("absent.txt");
	let absent = absent.to_str().expect("absent path");

	// A run of part of the target whose selected case fails as the file says.
	let (code, error) = run(&[
		"--fixtures",
		fixtures,
		"--target",
		"Cancun",
		"--case",
		"fail",
		"--known-failures",
		failing,
	]);
	assert_eq!(code, 0, "an exact match: {error}");

	// A listed case that passes.
	let (code, error) = run(&[
		"--fixtures",
		fixtures,
		"--target",
		"Cancun",
		"--case",
		"pass",
		"--known-failures",
		passing,
	]);
	assert_eq!(code, 1, "a listed case that passes: {error}");

	// A failure that the file does not list.
	let (code, error) = run(&[
		"--fixtures",
		fixtures,
		"--target",
		"Cancun",
		"--case",
		"fail",
		"--known-failures",
		passing,
	]);
	assert_eq!(code, 1, "an unlisted failure: {error}");

	// A known-failure file that cannot be read.
	let (code, error) = run(&[
		"--fixtures",
		fixtures,
		"--target",
		"Cancun",
		"--case",
		"fail",
		"--known-failures",
		absent,
	]);
	assert_eq!(code, 2, "an unreadable file: {error}");

	// The complete target, whose case count is not the pinned release's.
	let (code, error) = run(&[
		"--fixtures",
		fixtures,
		"--target",
		"Cancun",
		"--known-failures",
		failing,
	]);
	assert_eq!(code, 2, "a fixture error: {error}");

	fs::remove_dir_all(&root).ok();
}

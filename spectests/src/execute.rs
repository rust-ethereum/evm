use std::collections::BTreeMap;

use evm::{
	backend::{InMemoryAccount, InMemoryBackend, InMemoryEnvironment, OverlayedBackend},
	standard::{Config, TransactArgs},
	uint::{H256, U256},
};
use sha3::{Digest, Keccak256};

use crate::{
	hash::{logs_hash, state_root},
	schema::{HexParseError, PostState, StateFixture},
	transaction::{
		NormalizeError, NormalizedTransaction, Rules, blob_base_fee, check_authority_signers,
		validate,
	},
};

/// A fixture target: the fork whose rules the run applies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
	/// Cancun, which the runner checks with no exceptions.
	Cancun,
	/// Prague, which the runner checks with the known-failure file until the EIPs that it
	/// lacks are implemented.
	Prague,
}

impl Target {
	pub fn from_name(name: &str) -> Option<Self> {
		match name {
			"Cancun" => Some(Self::Cancun),
			"Prague" => Some(Self::Prague),
			_ => None,
		}
	}

	fn config(self) -> Config {
		match self {
			Self::Cancun => Config::cancun(),
			Self::Prague => Config::prague(),
		}
	}
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionFailure {
	pub detail: String,
}

impl ExecutionFailure {
	fn new(detail: impl Into<String>) -> Self {
		Self {
			detail: detail.into(),
		}
	}
}

pub fn execute_case(fixture: &StateFixture, fork: &str) -> Result<(), ExecutionFailure> {
	let Some(target) = Target::from_name(fork) else {
		return Err(ExecutionFailure::new(format!(
			"unsupported target fork {fork:?}"
		)));
	};
	let posts = fixture
		.post
		.get(fork)
		.ok_or_else(|| ExecutionFailure::new(format!("fixture has no {fork} post state")))?;
	if posts.len() != 1 {
		return Err(ExecutionFailure::new(format!(
			"expected exactly one {fork} post state, found {}",
			posts.len()
		)));
	}
	execute_post(fixture, &posts[0], fork, target)
}

fn execute_post(
	fixture: &StateFixture,
	post: &PostState,
	fork: &str,
	target: Target,
) -> Result<(), ExecutionFailure> {
	let chain_id = fixture.config.chainid.u256().map_err(parse_failure)?;
	let schedule = fixture.config.blob_schedule.get(fork).ok_or_else(|| {
		ExecutionFailure::new(format!("fixture config has no {fork} blob schedule"))
	})?;
	let rules = Rules {
		prague: target == Target::Prague,
		max_blobs: schedule.max.u256().map_err(parse_failure)?,
	};
	let blob_base_fee = blob_base_fee(
		fixture
			.env
			.current_excess_blob_gas
			.u256()
			.map_err(parse_failure)?,
		schedule
			.base_fee_update_fraction
			.u256()
			.map_err(parse_failure)?,
	)
	.ok_or_else(|| ExecutionFailure::new("blob base-fee calculation overflowed"))?;
	let mut backend = build_backend(fixture, chain_id, blob_base_fee)?;
	let raw = post.txbytes.bytes().map_err(parse_failure)?;
	let transaction = NormalizedTransaction::from_fixture(&fixture.transaction, post.indexes, raw)
		.map_err(normalize_failure)?;
	check_authority_signers(&transaction).map_err(ExecutionFailure::new)?;
	let validation = validate(transaction, &backend, chain_id, blob_base_fee, rules);

	if let Some(expected) = &post.expect_exception {
		return match validation {
			Err(actual)
				if expected_errors(expected).any(|value| value == actual.fixture_name()) =>
			{
				compare_commitment(&backend, &[], post)
			}
			Err(actual) => Err(ExecutionFailure::new(format!(
				"transaction rejected as {actual}, expected one of {expected}"
			))),
			Ok(_) => Err(ExecutionFailure::new(format!(
				"transaction was accepted, expected rejection {expected}"
			))),
		};
	}

	let validated = validation.map_err(|actual| {
		ExecutionFailure::new(format!("transaction unexpectedly rejected as {actual}"))
	})?;
	if !validated.blob_gas_fee.is_zero() {
		let account = backend.state.entry(validated.sender).or_default();
		account.balance = account
			.balance
			.checked_sub(validated.blob_gas_fee)
			.ok_or_else(|| {
				ExecutionFailure::new("validated sender cannot pay the actual blob base fee")
			})?;
	}

	let config = target.config();
	let args = TransactArgs {
		call_create: validated.transaction.call_create(),
		caller: validated.sender,
		value: validated.transaction.value,
		gas_limit: validated.transaction.gas_limit,
		gas_price: validated.transaction.gas_price,
		access_list: validated.transaction.access_list,
		config: &config,
	};
	let mut overlay = OverlayedBackend::new(&backend, &config.runtime);
	// A REVERT or execution exception is a valid transaction. Its outer nonce and fee effects are
	// represented in the overlay and are checked through the resulting commitments.
	let _execution_result = evm_mainnet::transact(args, &mut overlay);
	let (_, changeset) = overlay.deconstruct();
	let logs = changeset.logs.clone();
	backend.apply_overlayed(&changeset);
	compare_commitment(&backend, &logs, post)
}

fn build_backend(
	fixture: &StateFixture,
	chain_id: U256,
	blob_base_fee: U256,
) -> Result<InMemoryBackend, ExecutionFailure> {
	let block_number = fixture.env.current_number.u256().map_err(parse_failure)?;
	let block_hashes = if block_number.is_zero() {
		BTreeMap::new()
	} else {
		let previous = block_number - U256::from(1u64);
		BTreeMap::from([(
			previous,
			H256::from_slice(&Keccak256::digest(previous.to_string().as_bytes())),
		)])
	};
	let state = fixture
		.pre
		.iter()
		.map(|(address, account)| {
			let address = crate::schema::HexValue(address.clone())
				.h160()
				.map_err(parse_failure)?;
			let storage = account
				.storage
				.iter()
				.map(|(key, value)| {
					Ok((
						crate::schema::HexValue(key.clone())
							.h256()
							.map_err(parse_failure)?,
						value.h256().map_err(parse_failure)?,
					))
				})
				.collect::<Result<BTreeMap<_, _>, ExecutionFailure>>()?;
			Ok((
				address,
				InMemoryAccount {
					balance: account.balance.u256().map_err(parse_failure)?,
					code: account.code.bytes().map_err(parse_failure)?,
					nonce: account.nonce.u256().map_err(parse_failure)?,
					storage: storage
						.into_iter()
						.filter(|(_, value)| *value != H256::zero())
						.collect(),
					transient_storage: BTreeMap::new(),
				},
			))
		})
		.collect::<Result<BTreeMap<_, _>, ExecutionFailure>>()?;
	let blob_versioned_hashes = fixture
		.transaction
		.blob_versioned_hashes
		.as_deref()
		.unwrap_or_default()
		.iter()
		.map(|value| value.h256().map_err(parse_failure))
		.collect::<Result<Vec<_>, _>>()?;

	Ok(InMemoryBackend {
		environment: InMemoryEnvironment {
			// The state-test convention supplies the immediately preceding hash as
			// keccak256(decimal_block_number), even though modern JSON omits `previousHash`.
			block_hashes,
			block_number,
			block_coinbase: fixture.env.current_coinbase.h160().map_err(parse_failure)?,
			block_timestamp: fixture
				.env
				.current_timestamp
				.u256()
				.map_err(parse_failure)?,
			block_difficulty: fixture
				.env
				.current_difficulty
				.u256()
				.map_err(parse_failure)?,
			block_randomness: Some(fixture.env.current_random.h256().map_err(parse_failure)?),
			block_gas_limit: fixture
				.env
				.current_gas_limit
				.u256()
				.map_err(parse_failure)?,
			block_base_fee_per_gas: fixture.env.current_base_fee.u256().map_err(parse_failure)?,
			blob_base_fee_per_gas: blob_base_fee,
			blob_versioned_hashes,
			chain_id,
		},
		state,
	})
}

fn compare_commitment(
	backend: &InMemoryBackend,
	logs: &[evm::interpreter::runtime::Log],
	post: &PostState,
) -> Result<(), ExecutionFailure> {
	let expected_state = post.hash.h256().map_err(parse_failure)?;
	let expected_logs = post.logs.h256().map_err(parse_failure)?;
	let actual_state = state_root(backend);
	let actual_logs = logs_hash(logs);
	if actual_state != expected_state || actual_logs != expected_logs {
		return Err(ExecutionFailure::new(format!(
			"commitment mismatch: state actual=0x{} expected=0x{}; logs actual=0x{} expected=0x{}",
			hex::encode(actual_state.as_bytes()),
			hex::encode(expected_state.as_bytes()),
			hex::encode(actual_logs.as_bytes()),
			hex::encode(expected_logs.as_bytes()),
		)));
	}
	Ok(())
}

fn expected_errors(value: &str) -> impl Iterator<Item = &str> {
	value.split('|')
}

fn parse_failure(error: HexParseError) -> ExecutionFailure {
	ExecutionFailure::new(error.to_string())
}

fn normalize_failure(error: NormalizeError) -> ExecutionFailure {
	ExecutionFailure::new(error.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::transaction::ValidationError;

	/// The state root of an empty trie and the logs hash of no logs, which a refused
	/// transaction leaves behind.
	const EMPTY_STATE_ROOT: &str =
		"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";
	const EMPTY_LOGS_HASH: &str =
		"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347";

	/// A legacy creation for chain 1 with a gas limit of `0xd6d8`, signed by the account
	/// `0x962aea7d0a0e077e3075514cae986ba883e67d22`.
	const LEGACY_CREATION: &str = "0xf84b800a82d6d880808025a00e5df6a2238bf51d460cae66dc3de6e6c53c783d7630072063d6466120645f21a044b5f803754187a8dd57024b52604e0e4a8eacc83c919018a48efaeb06f40371";

	/// A Cancun fixture with no pre-state and only the given sender, block gas limit, envelope
	/// and expected exception; a refusal must leave the empty state behind. The fixture's chain
	/// and the transaction's are both 1.
	fn fixture(
		block_gas_limit: &str,
		sender: &str,
		txbytes: &str,
		expect: Option<&str>,
	) -> StateFixture {
		fixture_with("0x01", "0x01", block_gas_limit, sender, txbytes, expect)
	}

	/// The same fixture, with the chain ID that the transaction's JSON states and the chain ID
	/// that the test runs on as separate values.
	fn fixture_with(
		transaction_chain_id: &str,
		chain_id: &str,
		block_gas_limit: &str,
		sender: &str,
		txbytes: &str,
		expect: Option<&str>,
	) -> StateFixture {
		serde_json::from_value(serde_json::json!({
			"env": {
				"currentCoinbase": "0x0000000000000000000000000000000000000000",
				"currentGasLimit": block_gas_limit,
				"currentNumber": "0x00",
				"currentTimestamp": "0x01",
				"currentRandom": "0x0000000000000000000000000000000000000000000000000000000000000000",
				"currentDifficulty": "0x00",
				"currentBaseFee": "0x07",
				"currentExcessBlobGas": "0x00"
			},
			"pre": {},
			"transaction": {
				"chainId": transaction_chain_id,
				"nonce": "0x00",
				"gasPrice": "0x0a",
				"gasLimit": ["0xd6d8"],
				"to": "",
				"value": ["0x00"],
				"data": ["0x"],
				"sender": sender
			},
			"post": {
				"Cancun": [{
					"hash": EMPTY_STATE_ROOT,
					"logs": EMPTY_LOGS_HASH,
					"txbytes": txbytes,
					"indexes": {"data": 0, "gas": 0, "value": 0},
					"expectException": expect
				}]
			},
			"config": {
				"chainid": chain_id,
				"blobSchedule": {
					"Cancun": {
						"target": "0x03",
						"max": "0x06",
						"baseFeeUpdateFraction": "0x32f0ed"
					}
				}
			},
			"_info": {"hash": "0x01"}
		}))
		.expect("state fixture")
	}

	#[test]
	fn a_cancun_run_refuses_a_type_4_transaction() {
		let fixture = fixture(
			"0x10000000",
			"0x962aea7d0a0e077e3075514cae986ba883e67d22",
			"0x04c0",
			None,
		);
		let failure = execute_case(&fixture, "Cancun").expect_err("a refused type");
		assert!(
			failure.detail.contains("TYPE_4_TX_NOT_SUPPORTED"),
			"{}",
			failure.detail
		);
	}

	/// A legacy creation for chain 2 with `r = 0`, so that only the chain ID can be judged.
	fn chain_two_legacy_envelope() -> String {
		use rlp::RlpStream;
		let mut stream = RlpStream::new_list(9);
		stream.append_empty_data();
		stream.append(&(&[0x0au8][..]));
		stream.append(&(&[0xd6u8, 0xd8][..]));
		stream.append_empty_data();
		stream.append_empty_data();
		stream.append_empty_data();
		stream.append(&(&[39u8][..]));
		stream.append_empty_data();
		stream.append(&(&[1u8][..]));
		format!("0x{}", hex::encode(stream.out()))
	}

	#[test]
	fn a_malformed_envelope_is_rejected_before_the_gas_checks() {
		let truncated = &LEGACY_CREATION[..LEGACY_CREATION.len() - 2];
		let fixture = fixture(
			"0x1000",
			"0x962aea7d0a0e077e3075514cae986ba883e67d22",
			truncated,
			Some("TransactionException.INVALID_SIGNATURE_VRS"),
		);
		execute_case(&fixture, "Cancun").expect("the structural rejection to be reported");
	}

	#[test]
	fn a_wrong_legacy_chain_id_is_reported_before_the_signature() {
		let envelope = chain_two_legacy_envelope();
		let fixture = fixture_with(
			"0x02",
			"0x01",
			"0x10000000",
			"0x962aea7d0a0e077e3075514cae986ba883e67d22",
			&envelope,
			Some("TransactionException.INVALID_CHAINID"),
		);
		execute_case(&fixture, "Cancun").expect("the wrong chain ID to be reported");
	}

	#[test]
	fn the_block_gas_check_precedes_the_signature() {
		// The envelope is signed for chain 1 by another account, so the signature cannot
		// recover the stated sender; a block gas limit below the transaction's reports the
		// block's gas first, as EELS's check_transaction does.
		let wrong_sender = "0x0000000000000000000000000000000000000001";
		let blocked = fixture(
			"0x1000",
			wrong_sender,
			LEGACY_CREATION,
			Some("TransactionException.GAS_ALLOWANCE_EXCEEDED"),
		);
		execute_case(&blocked, "Cancun").expect("the block gas limit to be reported");
		let signed = fixture(
			"0x10000000",
			wrong_sender,
			LEGACY_CREATION,
			Some("TransactionException.INVALID_SIGNATURE_VRS"),
		);
		execute_case(&signed, "Cancun").expect("the signature to be reported");
	}

	#[test]
	fn alternatives_are_independent_expected_errors() {
		let values = expected_errors(
			"TransactionException.INSUFFICIENT_ACCOUNT_FUNDS|TransactionException.INTRINSIC_GAS_TOO_LOW",
		)
		.collect::<Vec<_>>();
		assert_eq!(values.len(), 2);
		assert_eq!(
			values[1],
			ValidationError::IntrinsicGasTooLow.fixture_name()
		);
	}
}

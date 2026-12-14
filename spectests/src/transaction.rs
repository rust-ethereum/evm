use std::fmt;

use evm::{
	backend::InMemoryBackend,
	standard::{TransactArgsCallCreate, TransactGasPrice},
	uint::{H160, H256, U256},
};

use crate::{
	decode::decode,
	schema::{AccessListItem, AuthorizationItem, FixtureTransaction, HexParseError, PostIndexes},
};

pub const GAS_PER_BLOB: u64 = 1 << 17;
const MAX_INITCODE_SIZE: usize = 0xc000;
const MAX_ACCOUNT_NONCE: u64 = u64::MAX;

/// The gas that an EIP-7702 authorization tuple adds to a transaction, valid or not.
const AUTHORIZATION_GAS: u64 = 25_000;

/// The first three bytes of an EIP-7702 delegation designation.
const DESIGNATOR_PREFIX: [u8; 3] = [0xef, 0x01, 0x00];

/// The length of a delegation designation: the prefix and an address.
const DESIGNATOR_LENGTH: usize = 23;

/// The transaction rules of a fixture target.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
	/// Whether the target is Prague. Prague adds EIP-7623's calldata floor, EIP-7702's type 4
	/// with its sender rule, and the blob count of the fixture's schedule.
	pub prague: bool,
	/// The largest number of blobs that the target's block schedule allows.
	pub max_blobs: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionType {
	Legacy,
	AccessList,
	FeeMarket,
	Blob,
	SetCode,
}

/// An EIP-7702 authorization tuple, in the terms that the fixture states it.
#[derive(Clone, Copy, Debug)]
pub struct Authorization {
	pub chain_id: U256,
	pub address: H160,
	pub nonce: U256,
	pub y_parity: U256,
	pub r: U256,
	pub s: U256,
	/// The authority that the signature recovers to, when the fixture states it.
	pub signer: Option<H160>,
}

impl Authorization {
	fn from_fixture(item: &AuthorizationItem) -> Result<Self, NormalizeError> {
		Ok(Self {
			chain_id: item.chain_id.u256()?,
			address: item.address.h160()?,
			nonce: item.nonce.u256()?,
			y_parity: item
				.parity()
				.ok_or(NormalizeError::Missing("authorizationList.parity"))?
				.u256()?,
			r: item.r.u256()?,
			s: item.s.u256()?,
			signer: item.signer.as_ref().map(|value| value.h160()).transpose()?,
		})
	}
}

#[derive(Clone, Debug)]
pub struct NormalizedTransaction {
	pub transaction_type: TransactionType,
	pub chain_id: Option<U256>,
	pub nonce: U256,
	pub gas_limit: U256,
	pub gas_price: TransactGasPrice,
	pub maximum_gas_price: U256,
	pub action: Option<H160>,
	pub value: U256,
	pub input: Vec<u8>,
	pub access_list: Vec<(H160, Vec<H256>)>,
	pub max_fee_per_blob_gas: Option<U256>,
	pub blob_versioned_hashes: Vec<H256>,
	pub authorizations: Vec<Authorization>,
	pub expected_sender: H160,
	pub raw: Vec<u8>,
}

impl NormalizedTransaction {
	pub fn from_fixture(
		transaction: &FixtureTransaction,
		indexes: PostIndexes,
		raw: Vec<u8>,
	) -> Result<Self, NormalizeError> {
		let transaction_type = match raw.first().copied() {
			Some(0x01) => TransactionType::AccessList,
			Some(0x02) => TransactionType::FeeMarket,
			Some(0x03) => TransactionType::Blob,
			Some(0x04) => TransactionType::SetCode,
			Some(value) if value >= 0xc0 => TransactionType::Legacy,
			Some(value) => return Err(NormalizeError::UnsupportedType(value)),
			None => return Err(NormalizeError::EmptyEnvelope),
		};
		let data = transaction
			.data
			.get(indexes.data)
			.ok_or(NormalizeError::Index("data", indexes.data))?
			.bytes()?;
		let gas_limit = transaction
			.gas_limit
			.get(indexes.gas)
			.ok_or(NormalizeError::Index("gas", indexes.gas))?
			.u256()?;
		let value = transaction
			.value
			.get(indexes.value)
			.ok_or(NormalizeError::Index("value", indexes.value))?
			.u256()?;
		let access_list = transaction
			.access_lists
			.as_ref()
			.and_then(|lists| lists.get(indexes.data))
			.map(|items| normalize_access_list(items))
			.transpose()?
			.unwrap_or_default();
		let authorizations = transaction
			.authorization_list
			.as_deref()
			.unwrap_or_default()
			.iter()
			.map(Authorization::from_fixture)
			.collect::<Result<Vec<_>, _>>()?;
		let (gas_price, maximum_gas_price) = match transaction.gas_price.as_ref() {
			Some(price) => {
				let price = price.u256()?;
				(TransactGasPrice::Legacy(price), price)
			}
			None => {
				let priority = transaction
					.max_priority_fee_per_gas
					.as_ref()
					.ok_or(NormalizeError::Missing("maxPriorityFeePerGas"))?
					.u256()?;
				let maximum = transaction
					.max_fee_per_gas
					.as_ref()
					.ok_or(NormalizeError::Missing("maxFeePerGas"))?
					.u256()?;
				(
					TransactGasPrice::FeeMarket {
						max_priority: priority,
						max: maximum,
					},
					maximum,
				)
			}
		};
		let action = if transaction.to.is_empty() {
			None
		} else {
			Some(crate::schema::HexValue(transaction.to.clone()).h160()?)
		};
		let blob_versioned_hashes = transaction
			.blob_versioned_hashes
			.as_deref()
			.unwrap_or_default()
			.iter()
			.map(|value| value.h256())
			.collect::<Result<Vec<_>, _>>()?;

		Ok(Self {
			transaction_type,
			chain_id: transaction
				.chain_id
				.as_ref()
				.map(|value| value.u256())
				.transpose()?,
			nonce: transaction.nonce.u256()?,
			gas_limit,
			gas_price,
			maximum_gas_price,
			action,
			value,
			input: data,
			access_list,
			max_fee_per_blob_gas: transaction
				.max_fee_per_blob_gas
				.as_ref()
				.map(|value| value.u256())
				.transpose()?,
			blob_versioned_hashes,
			authorizations,
			expected_sender: transaction.sender.h160()?,
			raw,
		})
	}

	pub fn call_create(&self) -> TransactArgsCallCreate {
		match self.action {
			Some(address) => TransactArgsCallCreate::Call {
				address,
				data: self.input.clone(),
			},
			None => TransactArgsCallCreate::Create {
				salt: None,
				init_code: self.input.clone(),
			},
		}
	}

	pub fn is_blob(&self) -> bool {
		self.transaction_type == TransactionType::Blob
	}

	pub fn is_set_code(&self) -> bool {
		self.transaction_type == TransactionType::SetCode
	}
}

fn normalize_access_list(
	items: &[AccessListItem],
) -> Result<Vec<(H160, Vec<H256>)>, HexParseError> {
	items
		.iter()
		.map(|item| {
			Ok((
				item.address.h160()?,
				item.storage_keys
					.iter()
					.map(|key| key.h256())
					.collect::<Result<Vec<_>, _>>()?,
			))
		})
		.collect()
}

/// Whether `code` is an EIP-7702 delegation designation: `0xef0100` and an address.
pub fn is_designator(code: &[u8]) -> bool {
	code.len() == DESIGNATOR_LENGTH && code[..DESIGNATOR_PREFIX.len()] == DESIGNATOR_PREFIX
}

#[derive(Debug, thiserror::Error)]
pub enum NormalizeError {
	#[error(transparent)]
	Hex(#[from] HexParseError),
	#[error("empty transaction envelope")]
	EmptyEnvelope,
	#[error("unsupported transaction type 0x{0:02x}")]
	UnsupportedType(u8),
	#[error("missing transaction field {0}")]
	Missing(&'static str),
	#[error("transaction {0} index {1} is out of bounds")]
	Index(&'static str, usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationError {
	InvalidSignature,
	InvalidChainId,
	SenderNotEoa,
	NonceIsMax,
	NonceTooLow,
	NonceTooHigh,
	GasAllowanceExceeded,
	IntrinsicGasTooLow,
	IntrinsicGasBelowFloor,
	InitcodeSizeExceeded,
	PriorityGreaterThanMaxFee,
	InsufficientMaxFeePerGas,
	GasPriceProductOverflow,
	InsufficientAccountFunds,
	BlobContractCreation,
	BlobCountExceeded,
	BlobZeroBlobs,
	BlobInvalidVersionedHash,
	InsufficientMaxFeePerBlobGas,
	Type4ContractCreation,
	Type4EmptyAuthorizationList,
	UnsupportedTransactionType,
}

impl ValidationError {
	pub const fn fixture_name(self) -> &'static str {
		match self {
			Self::InvalidSignature => "TransactionException.INVALID_SIGNATURE_VRS",
			Self::InvalidChainId => "TransactionException.INVALID_CHAINID",
			Self::SenderNotEoa => "TransactionException.SENDER_NOT_EOA",
			Self::NonceIsMax => "TransactionException.NONCE_IS_MAX",
			Self::NonceTooLow => "TransactionException.NONCE_MISMATCH_TOO_LOW",
			Self::NonceTooHigh => "TransactionException.NONCE_MISMATCH_TOO_HIGH",
			Self::GasAllowanceExceeded => "TransactionException.GAS_ALLOWANCE_EXCEEDED",
			Self::IntrinsicGasTooLow => "TransactionException.INTRINSIC_GAS_TOO_LOW",
			Self::IntrinsicGasBelowFloor => {
				"TransactionException.INTRINSIC_GAS_BELOW_FLOOR_GAS_COST"
			}
			Self::InitcodeSizeExceeded => "TransactionException.INITCODE_SIZE_EXCEEDED",
			Self::PriorityGreaterThanMaxFee => {
				"TransactionException.PRIORITY_GREATER_THAN_MAX_FEE_PER_GAS"
			}
			Self::InsufficientMaxFeePerGas => "TransactionException.INSUFFICIENT_MAX_FEE_PER_GAS",
			Self::GasPriceProductOverflow => "TransactionException.GASLIMIT_PRICE_PRODUCT_OVERFLOW",
			Self::InsufficientAccountFunds => "TransactionException.INSUFFICIENT_ACCOUNT_FUNDS",
			Self::BlobContractCreation => "TransactionException.TYPE_3_TX_CONTRACT_CREATION",
			Self::BlobCountExceeded => "TransactionException.TYPE_3_TX_BLOB_COUNT_EXCEEDED",
			Self::BlobZeroBlobs => "TransactionException.TYPE_3_TX_ZERO_BLOBS",
			Self::BlobInvalidVersionedHash => {
				"TransactionException.TYPE_3_TX_INVALID_BLOB_VERSIONED_HASH"
			}
			Self::InsufficientMaxFeePerBlobGas => {
				"TransactionException.INSUFFICIENT_MAX_FEE_PER_BLOB_GAS"
			}
			Self::Type4ContractCreation => "TransactionException.TYPE_4_TX_CONTRACT_CREATION",
			Self::Type4EmptyAuthorizationList => {
				"TransactionException.TYPE_4_EMPTY_AUTHORIZATION_LIST"
			}
			// No pinned case carries a type-4 envelope into a Cancun fixture, so this name is
			// the runner's own; EELS's Cancun refuses the type when it decodes it.
			Self::UnsupportedTransactionType => "TransactionException.TYPE_4_TX_NOT_SUPPORTED",
		}
	}
}

impl fmt::Display for ValidationError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.fixture_name())
	}
}

pub struct ValidatedTransaction {
	pub transaction: NormalizedTransaction,
	pub sender: H160,
	pub blob_gas_fee: U256,
}

/// Checks a transaction in the order that EELS's `validate_transaction` and
/// `check_transaction` use for the target's fork: the intrinsic cost first, then the checks on
/// the transaction alone, then those on the block, the envelope and the account.
pub fn validate(
	transaction: NormalizedTransaction,
	backend: &InMemoryBackend,
	chain_id: U256,
	blob_base_fee: U256,
	rules: Rules,
) -> Result<ValidatedTransaction, ValidationError> {
	// EELS decodes the block's transactions first: a malformed envelope is refused before any
	// check of its contents, and Cancun's decoder has no EIP-7702 type.
	if transaction.is_set_code() && !rules.prague {
		return Err(ValidationError::UnsupportedTransactionType);
	}
	let decoded = decode(&transaction.raw).map_err(|_| ValidationError::InvalidSignature)?;
	if !decoded.matches(&transaction) {
		return Err(ValidationError::InvalidSignature);
	}

	// `validate_transaction`: the intrinsic gas and the calldata floor, the init code size,
	// the nonce bound and the priority fee, all before anything needs the block or an account.
	let intrinsic = intrinsic_gas(&transaction).ok_or(ValidationError::IntrinsicGasTooLow)?;
	if transaction.gas_limit < intrinsic {
		return Err(ValidationError::IntrinsicGasTooLow);
	}
	// EIP-7623's floor follows the intrinsic cost, so that a gas limit below both reports the
	// intrinsic one: the fixtures that miss both accept either exception.
	if rules.prague && transaction.gas_limit < floor_gas(&transaction) {
		return Err(ValidationError::IntrinsicGasBelowFloor);
	}
	if transaction.action.is_none() && transaction.input.len() > MAX_INITCODE_SIZE {
		return Err(ValidationError::InitcodeSizeExceeded);
	}
	if transaction.nonce >= U256::from(MAX_ACCOUNT_NONCE) {
		return Err(ValidationError::NonceIsMax);
	}
	if let TransactGasPrice::FeeMarket { max_priority, max } = transaction.gas_price
		&& max_priority > max
	{
		return Err(ValidationError::PriorityGreaterThanMaxFee);
	}

	// `check_transaction`: the block's gas and blob gas, the chain ID that the signed envelope
	// commits to, the signature, and the base fee.
	if transaction.gas_limit > backend.environment.block_gas_limit {
		return Err(ValidationError::GasAllowanceExceeded);
	}
	if transaction.is_blob()
		&& U256::from(transaction.blob_versioned_hashes.len() as u64) > rules.max_blobs
	{
		return Err(ValidationError::BlobCountExceeded);
	}
	// The chain ID is the envelope's, which for a legacy transaction its `v` derives and for a
	// typed one is a field; the fixture's `chainId` is only a cross-check.
	if let Some(envelope_chain_id) = decoded.envelope_chain_id()
		&& envelope_chain_id != chain_id
	{
		return Err(ValidationError::InvalidChainId);
	}
	let sender = decoded
		.recover_sender()
		.ok_or(ValidationError::InvalidSignature)?;
	if sender != transaction.expected_sender {
		return Err(ValidationError::InvalidSignature);
	}
	let account = backend.state.get(&sender).cloned().unwrap_or_default();
	if transaction.maximum_gas_price < backend.environment.block_base_fee_per_gas {
		return Err(ValidationError::InsufficientMaxFeePerGas);
	}

	let mut blob_gas_fee = U256::from(0u64);
	let mut maximum_blob_cost = U256::from(0u64);
	if transaction.is_blob() {
		// Cancun checks that a blob transaction creates no contract before its blob data, and
		// Prague after it; follow the fork.
		if !rules.prague && transaction.action.is_none() {
			return Err(ValidationError::BlobContractCreation);
		}
		if transaction.blob_versioned_hashes.is_empty() {
			return Err(ValidationError::BlobZeroBlobs);
		}
		if transaction
			.blob_versioned_hashes
			.iter()
			.any(|hash| hash.as_bytes()[0] != 0x01)
		{
			return Err(ValidationError::BlobInvalidVersionedHash);
		}
		let max_blob_fee = transaction.max_fee_per_blob_gas.unwrap_or_default();
		if max_blob_fee < blob_base_fee {
			return Err(ValidationError::InsufficientMaxFeePerBlobGas);
		}
		if rules.prague && transaction.action.is_none() {
			return Err(ValidationError::BlobContractCreation);
		}
		let blob_gas = U256::from(GAS_PER_BLOB)
			.checked_mul(U256::from(transaction.blob_versioned_hashes.len()))
			.ok_or(ValidationError::GasPriceProductOverflow)?;
		blob_gas_fee = blob_gas
			.checked_mul(blob_base_fee)
			.ok_or(ValidationError::GasPriceProductOverflow)?;
		maximum_blob_cost = blob_gas
			.checked_mul(max_blob_fee)
			.ok_or(ValidationError::GasPriceProductOverflow)?;
	}
	// EIP-7702's own validity rules follow the blob checks, as EELS's Prague order has them.
	if rules.prague && transaction.is_set_code() {
		if transaction.action.is_none() {
			return Err(ValidationError::Type4ContractCreation);
		}
		if transaction.authorizations.is_empty() {
			return Err(ValidationError::Type4EmptyAuthorizationList);
		}
	}

	if transaction.nonce < account.nonce {
		return Err(ValidationError::NonceTooLow);
	}
	if transaction.nonce > account.nonce {
		return Err(ValidationError::NonceTooHigh);
	}
	let execution_cost = transaction
		.gas_limit
		.checked_mul(transaction.maximum_gas_price)
		.ok_or(ValidationError::GasPriceProductOverflow)?;
	let maximum_cost = execution_cost
		.checked_add(transaction.value)
		.and_then(|cost| cost.checked_add(maximum_blob_cost))
		.ok_or(ValidationError::InsufficientAccountFunds)?;
	if account.balance < maximum_cost {
		return Err(ValidationError::InsufficientAccountFunds);
	}
	// EIP-7702 lets an account that delegates originate a transaction; any other code is still
	// refused.
	if !(account.code.is_empty() || rules.prague && is_designator(&account.code)) {
		return Err(ValidationError::SenderNotEoa);
	}

	Ok(ValidatedTransaction {
		transaction,
		sender,
		blob_gas_fee,
	})
}

/// Checks the authorities that the decoded tuples recover against the fixture's `signer`.
///
/// The fixture states a signer for every tuple whose signature recovers, including a tuple
/// that EELS's rules reject because its `s` is above half the curve order, so only a tuple
/// that recovers under those rules is checked.
pub fn check_authority_signers(transaction: &NormalizedTransaction) -> Result<(), String> {
	let Ok(decoded) = decode(&transaction.raw) else {
		return Ok(());
	};
	if !decoded.matches(transaction) {
		return Ok(());
	}
	for (authorization, expected) in decoded
		.authorizations
		.iter()
		.zip(&transaction.authorizations)
	{
		if let (Some(actual), Some(expected)) = (authorization.recover_authority(), expected.signer)
			&& actual != expected
		{
			return Err(format!(
				"recovered authority 0x{} does not match the fixture signer 0x{}",
				hex::encode(actual.as_bytes()),
				hex::encode(expected.as_bytes()),
			));
		}
	}
	Ok(())
}

fn intrinsic_gas(transaction: &NormalizedTransaction) -> Option<U256> {
	let mut gas = if transaction.action.is_some() {
		21_000u64
	} else {
		53_000u64
	};
	for byte in &transaction.input {
		gas = gas.checked_add(if *byte == 0 { 4 } else { 16 })?;
	}
	for (_, keys) in &transaction.access_list {
		gas = gas.checked_add(2_400)?;
		gas = gas.checked_add(1_900u64.checked_mul(keys.len().try_into().ok()?)?)?;
	}
	if transaction.action.is_none() {
		gas = gas.checked_add(
			2u64.checked_mul(transaction.input.len().div_ceil(32).try_into().ok()?)?,
		)?;
	}
	if transaction.is_set_code() {
		gas = gas.checked_add(
			AUTHORIZATION_GAS.checked_mul(transaction.authorizations.len().try_into().ok()?)?,
		)?;
	}
	Some(U256::from(gas))
}

/// EIP-7623's calldata floor: the base cost and the token cost of the calldata.
fn floor_gas(transaction: &NormalizedTransaction) -> U256 {
	let zero = transaction.input.iter().filter(|byte| **byte == 0).count();
	let non_zero = transaction.input.len() - zero;
	U256::from(21_000u64)
		+ U256::from(10u64) * U256::from(zero as u64)
		+ U256::from(40u64) * U256::from(non_zero as u64)
}

/// EIP-4844 `fake_exponential(1, excess_blob_gas, update_fraction)`.
pub fn blob_base_fee(excess_blob_gas: U256, update_fraction: U256) -> Option<U256> {
	if update_fraction.is_zero() {
		return None;
	}
	let mut output = U256::from(0u64);
	let mut numerator_accumulator = update_fraction;
	let mut i = U256::from(1u64);
	while !numerator_accumulator.is_zero() {
		output = output.checked_add(numerator_accumulator)?;
		numerator_accumulator = numerator_accumulator
			.checked_mul(excess_blob_gas)?
			.checked_div(update_fraction.checked_mul(i)?)?;
		i = i.checked_add(U256::from(1u64))?;
	}
	output.checked_div(update_fraction)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cancun_blob_base_fee_vectors() {
		let fraction = U256::from(3_338_477u64);
		assert_eq!(
			blob_base_fee(U256::from(0u64), fraction),
			Some(U256::from(1u64))
		);
		assert_eq!(
			blob_base_fee(U256::from(2_359_296u64), fraction),
			Some(U256::from(2u64))
		);
	}

	#[test]
	fn exception_names_are_canonical() {
		assert_eq!(
			ValidationError::BlobZeroBlobs.fixture_name(),
			"TransactionException.TYPE_3_TX_ZERO_BLOBS"
		);
		assert_eq!(
			ValidationError::Type4EmptyAuthorizationList.fixture_name(),
			"TransactionException.TYPE_4_EMPTY_AUTHORIZATION_LIST"
		);
		assert_eq!(
			ValidationError::IntrinsicGasBelowFloor.fixture_name(),
			"TransactionException.INTRINSIC_GAS_BELOW_FLOOR_GAS_COST"
		);
	}

	#[test]
	fn designations_are_three_bytes_and_an_address() {
		let mut code = vec![0xef, 0x01, 0x00];
		code.extend_from_slice(&[0x11; 20]);
		assert!(is_designator(&code));
		assert!(!is_designator(&code[..22]));
		code[0] = 0xee;
		assert!(!is_designator(&code));
	}

	#[test]
	fn a_type_4_transaction_pays_for_its_tuples() {
		let transaction = NormalizedTransaction {
			transaction_type: TransactionType::SetCode,
			chain_id: Some(U256::from(1u64)),
			nonce: U256::from(0u64),
			gas_limit: U256::from(21_000u64),
			gas_price: TransactGasPrice::Legacy(U256::from(0u64)),
			maximum_gas_price: U256::from(0u64),
			action: Some(H160::zero()),
			value: U256::from(0u64),
			input: Vec::new(),
			access_list: Vec::new(),
			max_fee_per_blob_gas: None,
			blob_versioned_hashes: Vec::new(),
			authorizations: vec![
				Authorization {
					chain_id: U256::from(0u64),
					address: H160::zero(),
					nonce: U256::from(0u64),
					y_parity: U256::from(0u64),
					r: U256::from(1u64),
					s: U256::from(1u64),
					signer: None,
				};
				2
			],
			expected_sender: H160::zero(),
			raw: Vec::new(),
		};
		assert_eq!(intrinsic_gas(&transaction), Some(U256::from(71_000u64)));
	}
}

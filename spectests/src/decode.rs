//! Structural decoding of the EIP-2718 transaction envelopes that the fixtures carry.
//!
//! The runner decodes the envelopes itself rather than through the `ethereum` crate, so that it
//! needs no release beyond the published 0.18.2, and so that the Prague target can decode
//! EIP-7702 authorization tuples with the EIP's own bounds: the crate's tuple cannot hold a
//! chain ID above 64 bits or a `y` parity above 1. The decoder here reads the RLP shape and the
//! EIP-2718 field layout only; [`DecodedTransaction::recover_sender`] then checks the signature
//! under EIP-2 and EIP-155 and recovers the sender from it.

use evm::{
	standard::TransactGasPrice,
	uint::{H160, H256, U256, U256Ext},
};
use rlp::{DecoderError, RlpStream};
use sha3::{Digest, Keccak256};

use crate::transaction::{NormalizedTransaction, TransactionType};

/// The order of the secp256k1 group.
const CURVE_ORDER: H256 = H256([
	0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
	0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
]);

/// Half of the group order: the largest `s` that EIP-2 accepts.
const CURVE_ORDER_HALF: H256 = H256([
	0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
	0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b, 0x20, 0xa0,
]);

/// An envelope that this target could not decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeError {
	/// The envelope is empty.
	Empty,
	/// The envelope's type byte is not a type that this target decodes.
	UnsupportedType(u8),
	/// The envelope's RLP is malformed.
	Rlp(DecoderError),
}

impl From<DecoderError> for DecodeError {
	fn from(error: DecoderError) -> Self {
		Self::Rlp(error)
	}
}

/// A transaction envelope after structural decoding, before the signature is checked.
#[derive(Clone, Debug)]
pub struct DecodedTransaction {
	/// The EIP-2718 type of the envelope.
	pub transaction_type: TransactionType,
	/// The EIP-1559 style chain ID, which only typed envelopes carry as a field.
	pub chain_id: Option<U256>,
	/// The sender's account nonce.
	pub nonce: U256,
	/// The fee of the transaction.
	pub gas_price: TransactGasPrice,
	/// The highest gas price that the sender commits to pay.
	pub maximum_gas_price: U256,
	/// The transaction's gas limit.
	pub gas_limit: U256,
	/// The call target, or `None` for a creation.
	pub action: Option<H160>,
	/// The value that the transaction transfers.
	pub value: U256,
	/// The call data or init code.
	pub input: Vec<u8>,
	/// The EIP-2930 access list.
	pub access_list: Vec<(H160, Vec<H256>)>,
	/// The EIP-4844 maximum blob gas price.
	pub max_fee_per_blob_gas: Option<U256>,
	/// The EIP-4844 versioned blob hashes.
	pub blob_versioned_hashes: Vec<H256>,
	signature: Signature,
}

/// Decodes one EIP-2718 transaction envelope of types 0 to 3.
///
/// EIP-7702's type 4 is not decoded by this target; the Prague target adds it.
pub fn decode(raw: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let Some((&first, payload)) = raw.split_first() else {
		return Err(DecodeError::Empty);
	};
	if first >= 0xc0 {
		return legacy(raw);
	}
	match first {
		0x01 => access_list(payload),
		0x02 => fee_market(payload),
		0x03 => blob(payload),
		// EIP-7702's type 4 belongs to the Prague target.
		unsupported => Err(DecodeError::UnsupportedType(unsupported)),
	}
}

/// Decodes a legacy transaction, whose whole envelope is one RLP list.
fn legacy(raw: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(raw)?, 9)?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::Legacy,
		// A legacy envelope carries its EIP-155 chain ID in `v`, not as a field.
		chain_id: None,
		nonce: fields[0].uint()?,
		gas_price: TransactGasPrice::Legacy(fields[1].uint()?),
		maximum_gas_price: fields[1].uint()?,
		gas_limit: fields[2].uint()?,
		action: fields[3].action()?,
		value: fields[4].uint()?,
		input: fields[5].data()?.to_vec(),
		access_list: Vec::new(),
		max_fee_per_blob_gas: None,
		blob_versioned_hashes: Vec::new(),
		signature: Signature::legacy(fields[6].uint()?, fields[7].uint()?, fields[8].uint()?),
	})
}

/// Decodes an EIP-2930 access-list transaction.
fn access_list(payload: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(payload)?, 11)?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::AccessList,
		chain_id: Some(fields[0].uint()?),
		nonce: fields[1].uint()?,
		gas_price: TransactGasPrice::Legacy(fields[2].uint()?),
		maximum_gas_price: fields[2].uint()?,
		gas_limit: fields[3].uint()?,
		action: fields[4].action()?,
		value: fields[5].uint()?,
		input: fields[6].data()?.to_vec(),
		access_list: access_list_items(&fields[7])?,
		max_fee_per_blob_gas: None,
		blob_versioned_hashes: Vec::new(),
		signature: Signature::typed(fields[8].uint()?, fields[9].uint()?, fields[10].uint()?),
	})
}

/// Decodes an EIP-1559 fee-market transaction.
fn fee_market(payload: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(payload)?, 12)?;
	let max_priority = fields[2].uint()?;
	let max = fields[3].uint()?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::FeeMarket,
		chain_id: Some(fields[0].uint()?),
		nonce: fields[1].uint()?,
		gas_price: TransactGasPrice::FeeMarket { max_priority, max },
		maximum_gas_price: max,
		gas_limit: fields[4].uint()?,
		action: fields[5].action()?,
		value: fields[6].uint()?,
		input: fields[7].data()?.to_vec(),
		access_list: access_list_items(&fields[8])?,
		max_fee_per_blob_gas: None,
		blob_versioned_hashes: Vec::new(),
		signature: Signature::typed(fields[9].uint()?, fields[10].uint()?, fields[11].uint()?),
	})
}

/// Decodes an EIP-4844 blob transaction.
fn blob(payload: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(payload)?, 14)?;
	let max_priority = fields[2].uint()?;
	let max = fields[3].uint()?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::Blob,
		chain_id: Some(fields[0].uint()?),
		nonce: fields[1].uint()?,
		gas_price: TransactGasPrice::FeeMarket { max_priority, max },
		maximum_gas_price: max,
		gas_limit: fields[4].uint()?,
		action: fields[5].action()?,
		value: fields[6].uint()?,
		input: fields[7].data()?.to_vec(),
		access_list: access_list_items(&fields[8])?,
		max_fee_per_blob_gas: Some(fields[9].uint()?),
		blob_versioned_hashes: fields[10]
			.items()?
			.iter()
			.map(Item::hash)
			.collect::<Result<Vec<_>, _>>()?,
		signature: Signature::typed(fields[11].uint()?, fields[12].uint()?, fields[13].uint()?),
	})
}

impl DecodedTransaction {
	/// Whether the envelope carries the fields that the fixture's JSON states.
	pub fn matches(&self, expected: &NormalizedTransaction) -> bool {
		if self.transaction_type != expected.transaction_type
			|| self.nonce != expected.nonce
			|| self.gas_price != expected.gas_price
			|| self.maximum_gas_price != expected.maximum_gas_price
			|| self.gas_limit != expected.gas_limit
			|| self.action != expected.action
			|| self.value != expected.value
			|| self.input != expected.input
		{
			return false;
		}
		match self.transaction_type {
			// A legacy envelope's chain ID travels in `v`, and the fixture's `chainId` is the
			// one that transaction validation uses; the recovery checks `v`'s chain ID.
			TransactionType::Legacy => true,
			TransactionType::AccessList | TransactionType::FeeMarket => {
				self.chain_id == expected.chain_id && self.access_list == expected.access_list
			}
			TransactionType::Blob => {
				self.chain_id == expected.chain_id
					&& self.access_list == expected.access_list
					&& self.max_fee_per_blob_gas == expected.max_fee_per_blob_gas
					&& self.blob_versioned_hashes == expected.blob_versioned_hashes
			}
		}
	}

	/// Recovers the sender, if the signature is valid under EIP-2 and EIP-155.
	pub fn recover_sender(&self) -> Option<H160> {
		let (chain_id, recovery_id) = self.signature.checked()?;
		let payload = self.signing_payload(chain_id);
		let prehash = Keccak256::digest(&payload);
		let (r, s) = self.signature.components();
		let signature = k256::ecdsa::Signature::from_scalars(r.to_h256().0, s.to_h256().0).ok()?;
		let recovery_id = k256::ecdsa::RecoveryId::from_byte(recovery_id)?;
		let key = k256::ecdsa::VerifyingKey::recover_from_prehash(
			prehash.as_slice(),
			&signature,
			recovery_id,
		)
		.ok()?;
		let point = key.to_encoded_point(false);
		let digest = Keccak256::digest(&point.as_bytes()[1..]);
		Some(H160::from_slice(&digest[12..]))
	}

	/// The payload that the sender signs: the transaction without its signature, with the
	/// EIP-155 chain ID and its two zero elements for a legacy signature.
	fn signing_payload(&self, chain_id: Option<U256>) -> Vec<u8> {
		if self.transaction_type == TransactionType::Legacy {
			let mut stream = RlpStream::new_list(if chain_id.is_some() { 9 } else { 6 });
			append_uint(&mut stream, self.nonce);
			append_uint(&mut stream, self.maximum_gas_price);
			append_uint(&mut stream, self.gas_limit);
			append_action(&mut stream, self.action);
			append_uint(&mut stream, self.value);
			stream.append(&self.input);
			if let Some(chain_id) = chain_id {
				append_uint(&mut stream, chain_id);
				append_uint(&mut stream, U256::ZERO);
				append_uint(&mut stream, U256::ZERO);
			}
			return stream.out().to_vec();
		}
		let mut stream = RlpStream::new_list(match self.transaction_type {
			TransactionType::AccessList => 8,
			TransactionType::FeeMarket => 9,
			_ => 11,
		});
		append_uint(&mut stream, self.chain_id.unwrap_or_default());
		append_uint(&mut stream, self.nonce);
		match self.gas_price {
			TransactGasPrice::Legacy(price) => append_uint(&mut stream, price),
			TransactGasPrice::FeeMarket { max_priority, max } => {
				append_uint(&mut stream, max_priority);
				append_uint(&mut stream, max);
			}
		}
		append_uint(&mut stream, self.gas_limit);
		append_action(&mut stream, self.action);
		append_uint(&mut stream, self.value);
		stream.append(&self.input);
		append_access_list(&mut stream, &self.access_list);
		if self.transaction_type == TransactionType::Blob {
			append_uint(&mut stream, self.max_fee_per_blob_gas.unwrap_or_default());
			stream.begin_list(self.blob_versioned_hashes.len());
			for hash in &self.blob_versioned_hashes {
				stream.append(&hash.as_bytes());
			}
		}
		let mut payload = vec![match self.transaction_type {
			TransactionType::AccessList => 0x01,
			TransactionType::FeeMarket => 0x02,
			TransactionType::Blob => 0x03,
			TransactionType::Legacy => unreachable!("handled above"),
		}];
		payload.extend_from_slice(&stream.out());
		payload
	}
}

fn append_uint(stream: &mut RlpStream, value: U256) {
	let bytes = value.to_h256();
	let bytes = bytes.as_bytes();
	let start = bytes
		.iter()
		.position(|byte| *byte != 0)
		.unwrap_or(bytes.len());
	let encoded: &[u8] = &bytes[start..];
	stream.append(&encoded);
}

fn append_action(stream: &mut RlpStream, action: Option<H160>) {
	match action {
		Some(address) => {
			stream.append(&address.as_bytes());
		}
		None => {
			stream.append_empty_data();
		}
	}
}

fn append_access_list(stream: &mut RlpStream, access_list: &[(H160, Vec<H256>)]) {
	stream.begin_list(access_list.len());
	for (address, keys) in access_list {
		stream.begin_list(2);
		stream.append(&address.as_bytes());
		stream.begin_list(keys.len());
		for key in keys {
			stream.append(&key.as_bytes());
		}
	}
}

/// The signature of an envelope, kept in the envelope's own terms until it is checked.
#[derive(Clone, Copy, Debug)]
enum Signature {
	/// A legacy signature: `v` is 27, 28 or an EIP-155 value of 35 and above.
	Legacy { v: U256, r: U256, s: U256 },
	/// A typed signature: `y_parity` is the recovery ID.
	Typed { y_parity: U256, r: U256, s: U256 },
}

impl Signature {
	fn legacy(v: U256, r: U256, s: U256) -> Self {
		Self::Legacy { v, r, s }
	}

	fn typed(y_parity: U256, r: U256, s: U256) -> Self {
		Self::Typed { y_parity, r, s }
	}

	/// Checks the signature's bounds, returning the EIP-155 chain ID of a legacy signature and
	/// the recovery ID.
	fn checked(&self) -> Option<(Option<U256>, u8)> {
		let (r, s) = self.components();
		let order = U256::from_h256(CURVE_ORDER);
		if r == U256::ZERO || r >= order || s == U256::ZERO || s >= order {
			return None;
		}
		// EIP-2: a transaction signature's `s` is at most half of the group order.
		if s > U256::from_h256(CURVE_ORDER_HALF) {
			return None;
		}
		match self {
			Self::Legacy { v, .. } => {
				if *v > U256::from(u64::MAX) {
					return None;
				}
				match v.low_u64() {
					27 => Some((None, 0)),
					28 => Some((None, 1)),
					v if v >= 35 => {
						let chain_id = (v - 35) / 2;
						Some((Some(U256::from(chain_id)), ((v - 35) % 2) as u8))
					}
					_ => None,
				}
			}
			Self::Typed { y_parity, .. } => {
				if *y_parity == U256::ZERO {
					Some((None, 0))
				} else if *y_parity == U256::ONE {
					Some((None, 1))
				} else {
					None
				}
			}
		}
	}

	fn components(&self) -> (U256, U256) {
		match self {
			Self::Legacy { r, s, .. } | Self::Typed { r, s, .. } => (*r, *s),
		}
	}
}

/// A list's items, checked to be as many as the transaction type requires.
fn fields<'a>(item: Item<'a>, count: usize) -> Result<Vec<Item<'a>>, DecodeError> {
	let items = item.items()?;
	if items.len() != count {
		return Err(DecoderError::RlpIncorrectListLen.into());
	}
	Ok(items)
}

fn access_list_items(item: &Item<'_>) -> Result<Vec<(H160, Vec<H256>)>, DecodeError> {
	item.items()?
		.iter()
		.map(|entry| {
			let entry = fields(*entry, 2)?;
			Ok((
				entry[0].address()?,
				entry[1]
					.items()?
					.iter()
					.map(Item::hash)
					.collect::<Result<Vec<_>, _>>()?,
			))
		})
		.collect()
}

/// The payload of an envelope's typed part, which must be exactly one RLP item.
fn exactly_one(payload: &[u8]) -> Result<Item<'_>, DecodeError> {
	let (item, rest) = Item::parse(payload)?;
	if !rest.is_empty() {
		return Err(DecoderError::RlpIsTooBig.into());
	}
	Ok(item)
}

/// One RLP item, whose payload is known to lie inside the input.
#[derive(Clone, Copy, Debug)]
struct Item<'a> {
	payload: &'a [u8],
	list: bool,
}

impl<'a> Item<'a> {
	/// Parses the first item of `bytes`, returning it with the bytes after it.
	fn parse(bytes: &'a [u8]) -> Result<(Self, &'a [u8]), DecodeError> {
		let first = *bytes.first().ok_or(DecoderError::RlpIsTooShort)?;
		let (header_len, payload_len) = match first {
			0x00..=0x7f => (0, 1),
			0x80..=0xb7 => (1, usize::from(first - 0x80)),
			0xb8..=0xbf => {
				let len_of_len = usize::from(first - 0xb7);
				(1 + len_of_len, length(&bytes[1..], len_of_len)?)
			}
			0xc0..=0xf7 => (1, usize::from(first - 0xc0)),
			_ => {
				let len_of_len = usize::from(first - 0xf7);
				(1 + len_of_len, length(&bytes[1..], len_of_len)?)
			}
		};
		let total = header_len
			.checked_add(payload_len)
			.ok_or(DecoderError::RlpIsTooBig)?;
		if bytes.len() < total {
			return Err(DecoderError::RlpIsTooShort.into());
		}
		Ok((
			Self {
				payload: &bytes[header_len..total],
				list: first >= 0xc0,
			},
			&bytes[total..],
		))
	}

	/// The items of a list.
	fn items(&self) -> Result<Vec<Item<'a>>, DecodeError> {
		if !self.list {
			return Err(DecoderError::RlpExpectedToBeList.into());
		}
		let mut items = Vec::new();
		let mut rest = self.payload;
		while !rest.is_empty() {
			let (item, tail) = Self::parse(rest)?;
			items.push(item);
			rest = tail;
		}
		Ok(items)
	}

	/// The bytes of a data item.
	fn data(&self) -> Result<&'a [u8], DecodeError> {
		if self.list {
			return Err(DecoderError::RlpExpectedToBeData.into());
		}
		Ok(self.payload)
	}

	/// An RLP integer, which is canonical and at most 256 bits wide.
	fn uint(&self) -> Result<U256, DecodeError> {
		let bytes = self.data()?;
		if bytes.len() > 32 {
			return Err(DecoderError::RlpIsTooBig.into());
		}
		if bytes.first() == Some(&0) {
			return Err(DecoderError::RlpInvalidIndirection.into());
		}
		let mut word = [0u8; 32];
		word[32 - bytes.len()..].copy_from_slice(bytes);
		Ok(U256::from_h256(H256::from_slice(&word)))
	}

	/// A 32-byte hash.
	fn hash(&self) -> Result<H256, DecodeError> {
		let bytes = self.data()?;
		if bytes.len() != 32 {
			return Err(DecoderError::RlpInvalidLength.into());
		}
		Ok(H256::from_slice(bytes))
	}

	/// A 20-byte address.
	fn address(&self) -> Result<H160, DecodeError> {
		let bytes = self.data()?;
		if bytes.len() != 20 {
			return Err(DecoderError::RlpInvalidLength.into());
		}
		Ok(H160::from_slice(bytes))
	}

	/// A call target, or `None` for a creation, which RLP encodes as empty data.
	fn action(&self) -> Result<Option<H160>, DecodeError> {
		let bytes = self.data()?;
		match bytes.len() {
			0 => Ok(None),
			20 => Ok(Some(H160::from_slice(bytes))),
			_ => Err(DecoderError::RlpInvalidLength.into()),
		}
	}
}

/// The length of a long-form RLP header, which is canonical and larger than 55.
fn length(bytes: &[u8], len_of_len: usize) -> Result<usize, DecodeError> {
	let raw = bytes.get(..len_of_len).ok_or(DecoderError::RlpIsTooShort)?;
	if raw.first() == Some(&0) {
		return Err(DecoderError::RlpDataLenWithZeroPrefix.into());
	}
	let mut value = 0u64;
	for byte in raw {
		value = (value << 8) | u64::from(*byte);
	}
	let value = usize::try_from(value).map_err(|_| DecoderError::RlpIsTooBig)?;
	if value <= 55 {
		return Err(DecoderError::RlpInvalidIndirection.into());
	}
	Ok(value)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::schema::{FixtureTransaction, PostIndexes};

	fn normalized(transaction: &str, txbytes: &str) -> NormalizedTransaction {
		let transaction: FixtureTransaction =
			serde_json::from_str(transaction).expect("fixture transaction JSON");
		let raw = hex::decode(txbytes.trim_start_matches("0x")).expect("fixture txbytes hex");
		NormalizedTransaction::from_fixture(
			&transaction,
			PostIndexes {
				data: 0,
				gas: 0,
				value: 0,
			},
			raw,
		)
		.expect("normalized fixture transaction")
	}

	fn decodes(transaction: &str, txbytes: &str, transaction_type: TransactionType) {
		let expected = normalized(transaction, txbytes);
		assert_eq!(expected.transaction_type, transaction_type);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert_eq!(decoded.transaction_type, transaction_type);
		assert!(decoded.matches(&expected));
		assert_eq!(decoded.recover_sender(), Some(expected.expected_sender));
	}

	/// `tests/ported_static/stTransactionTest/test_empty_transaction3.py::test_empty_transaction3[fork_Cancun-state_test]`.
	const EIP155_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"gasPrice": "0x0a",
		"gasLimit": ["0xd6d8"],
		"value": ["0x00"],
		"data": ["0x"],
		"sender": "0x962aea7d0a0e077e3075514cae986ba883e67d22",
		"to": ""
	}"#;
	const EIP155_TXBYTES: &str = "0xf84b800a82d6d880808025a00e5df6a2238bf51d460cae66dc3de6e6c53c783d7630072063d6466120645f21a044b5f803754187a8dd57024b52604e0e4a8eacc83c919018a48efaeb06f40371";

	/// `tests/frontier/create/test_create_collision.py::test_create_tx_collision[fork_Cancun-revert-initcode-nonce_0-code-storage-balance_0_2-state_test]`.
	const LEGACY_TRANSACTION: &str = r#"{
		"nonce": "0x00",
		"gasPrice": "0x0a",
		"gasLimit": ["0x07270e00"],
		"value": ["0x00"],
		"data": ["0x60006000fd"],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"to": ""
	}"#;
	const LEGACY_TXBYTES: &str = "0xf852800a8407270e0080808560006000fd1ca04bb5916cd331477848eca9ead6419e8922cfcfde529b76a019329b5e8ee62e51a04a4ba57988220a4612f7b67d050ee6579b20bfb2495e2a68603e48715459ce79";

	/// `tests/frontier/create/test_create_collision.py::test_create_tx_collision[fork_Cancun-revert-initcode-nonce_0-code-storage-balance_0_1-state_test]`.
	const ACCESS_LIST_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"gasPrice": "0x0a",
		"gasLimit": ["0x07270e00"],
		"value": ["0x00"],
		"data": ["0x60006000fd"],
		"accessLists": [[]],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"to": ""
	}"#;
	const ACCESS_LIST_TXBYTES: &str = "0x01f85401800a8407270e0080808560006000fdc080a02128ae1aea669619f3d110af2affa7c9e6d0dc143276ff1d9176e1dbb8a51a25a056aa31d0ec5f7f8fd636dcdfb5abe6f575ff6eeb26c6200a319aab16258f7dac";

	/// `tests/frontier/create/test_create_collision.py::test_create_tx_collision[fork_Cancun-revert-initcode-nonce_0-code-storage-balance_0_0-state_test]`.
	const FEE_MARKET_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"maxPriorityFeePerGas": "0x00",
		"maxFeePerGas": "0x07",
		"gasLimit": ["0x07270e00"],
		"value": ["0x00"],
		"data": ["0x60006000fd"],
		"accessLists": [[]],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"to": ""
	}"#;
	const FEE_MARKET_TXBYTES: &str = "0x02f855018080078407270e0080808560006000fdc080a01fd91d3b5b66a81abd2093093a4ef8b746f86a9a5f8af58ac6d0cc1e6c1ee3c3a03a7d3643cdf5063d3e94894485097f0e0759f8c176eba06ef03f27d87cc02779";

	/// `tests/cancun/eip4844_blobs/test_blob_txs.py::test_sufficient_balance_blob_tx[fork_Cancun-single_blob-state_test-tx_max_fee_per_blob_gas_multiplier_1-no_calldata-tx_value_1-tx_max_priority_fee_per_gas_7-tx_max_fee_per_gas_7-no_access_list]`.
	const BLOB_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"maxPriorityFeePerGas": "0x07",
		"maxFeePerGas": "0x07",
		"gasLimit": ["0x5208"],
		"to": "0xc0f6dc9e5836f54caadbf59cc69346c508e1992b",
		"value": ["0x01"],
		"data": ["0x"],
		"accessLists": [[]],
		"maxFeePerBlobGas": "0x01",
		"blobVersionedHashes": ["0x0100000000000000000000000000000000000000000000000000000000000000"],
		"sender": "0x7463e5d05012f4a5ad39ccfc9d91b8783f99ce0a"
	}"#;
	const BLOB_TXBYTES: &str = "0x03f8840180070782520894c0f6dc9e5836f54caadbf59cc69346c508e1992b0180c001e1a0010000000000000000000000000000000000000000000000000000000000000001a0dacf5913cd9fb449c8eaa70612b796406f37b011fd61221ee7fde36d088666cd9f4eb43b57d0b841724cac32f33d7e6912c3ef7aeac7eb659ee68b47d82dbae2";

	/// `tests/frontier/validation/test_transaction.py::test_bad_v_r_s[fork_Cancun-tx_type_0-state_test-s=SECP256K1N//2+1]`.
	const HIGH_S_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"gasPrice": "0x0a",
		"gasLimit": ["0x07270e00"],
		"to": "0xf89a03b42ea1412874da2cf1ae48956f73d06039",
		"value": ["0x01"],
		"data": ["0x"],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff"
	}"#;
	const HIGH_S_TXBYTES: &str = "0xf841800a8407270e0094f89a03b42ea1412874da2cf1ae48956f73d0603901801b01a07fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a1";

	#[test]
	fn legacy_eip155_transaction_decodes() {
		decodes(EIP155_TRANSACTION, EIP155_TXBYTES, TransactionType::Legacy);
	}

	#[test]
	fn legacy_pre_eip155_transaction_decodes() {
		decodes(LEGACY_TRANSACTION, LEGACY_TXBYTES, TransactionType::Legacy);
	}

	#[test]
	fn access_list_transaction_decodes() {
		decodes(
			ACCESS_LIST_TRANSACTION,
			ACCESS_LIST_TXBYTES,
			TransactionType::AccessList,
		);
	}

	#[test]
	fn fee_market_transaction_decodes() {
		decodes(
			FEE_MARKET_TRANSACTION,
			FEE_MARKET_TXBYTES,
			TransactionType::FeeMarket,
		);
	}

	#[test]
	fn blob_transaction_decodes() {
		decodes(BLOB_TRANSACTION, BLOB_TXBYTES, TransactionType::Blob);
	}

	#[test]
	fn malformed_envelopes_are_refused() {
		for (transaction, txbytes) in [
			(EIP155_TRANSACTION, EIP155_TXBYTES),
			(LEGACY_TRANSACTION, LEGACY_TXBYTES),
			(ACCESS_LIST_TRANSACTION, ACCESS_LIST_TXBYTES),
			(FEE_MARKET_TRANSACTION, FEE_MARKET_TXBYTES),
			(BLOB_TRANSACTION, BLOB_TXBYTES),
		] {
			let raw = normalized(transaction, txbytes).raw;
			assert!(decode(&raw[..raw.len() - 1]).is_err(), "truncated envelope");
			let mut trailing = raw.clone();
			trailing.push(0);
			assert!(decode(&trailing).is_err(), "envelope with trailing bytes");
			let mut wrong_header = raw.clone();
			// A list header that ends before the fields do.
			wrong_header[0] = 0xf7;
			if raw[0] < 0xc0 {
				wrong_header[0] = raw[0];
				wrong_header[1] = 0xf7;
			}
			assert!(
				decode(&wrong_header).is_err(),
				"envelope with a header shorter than its fields"
			);
		}
	}

	#[test]
	fn envelopes_with_the_wrong_field_count_are_refused() {
		let mut eight = RlpStream::new_list(8);
		for _ in 0..8 {
			eight.append_empty_data();
		}
		assert!(matches!(
			decode(&eight.out()),
			Err(DecodeError::Rlp(DecoderError::RlpIncorrectListLen))
		));

		let mut ten = RlpStream::new_list(10);
		for _ in 0..10 {
			ten.append_empty_data();
		}
		let mut typed = vec![0x02];
		typed.extend_from_slice(&ten.out());
		assert!(matches!(
			decode(&typed),
			Err(DecodeError::Rlp(DecoderError::RlpIncorrectListLen))
		));
	}

	#[test]
	fn type_4_envelopes_are_refused_until_the_prague_target() {
		assert!(matches!(
			decode(&[0x04, 0xc0]),
			Err(DecodeError::UnsupportedType(4))
		));
		assert!(matches!(decode(&[]), Err(DecodeError::Empty)));
	}

	#[test]
	fn high_s_signatures_decode_but_do_not_recover() {
		let expected = normalized(HIGH_S_TRANSACTION, HIGH_S_TXBYTES);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert!(decoded.matches(&expected));
		assert_eq!(decoded.recover_sender(), None);
	}
}

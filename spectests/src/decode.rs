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
	/// The EIP-7702 authorization tuples.
	pub authorizations: Vec<DecodedAuthorization>,
	signature: Signature,
}

/// A decoded EIP-7702 authorization tuple, with the EIP's bounds applied.
#[derive(Clone, Copy, Debug)]
pub struct DecodedAuthorization {
	/// The chain ID that the tuple is valid for, or zero for any chain.
	pub chain_id: U256,
	/// The address whose code the tuple sets.
	pub address: H160,
	/// The authority's nonce, which must be below 2^64.
	pub nonce: u64,
	/// The tuple's y parity, which must fit one byte.
	pub y_parity: u8,
	/// The signature's r value.
	pub r: U256,
	/// The signature's s value.
	pub s: U256,
}

impl DecodedAuthorization {
	/// Recovers the authority under EIP-7702 and the rules of EELS's `recover_authority`:
	/// a y parity of 0 or 1, `0 < r < n`, `0 < s <= n/2` and a recoverable public key.
	pub fn recover_authority(&self) -> Option<H160> {
		let order = U256::from_h256(CURVE_ORDER);
		if self.y_parity > 1
			|| self.r == U256::ZERO
			|| self.r >= order
			|| self.s == U256::ZERO
			|| self.s > U256::from_h256(CURVE_ORDER_HALF)
		{
			return None;
		}
		let mut stream = RlpStream::new_list(3);
		append_uint(&mut stream, self.chain_id);
		stream.append(&self.address.as_bytes());
		append_uint(&mut stream, U256::from(self.nonce));
		let mut payload = vec![SET_CODE_TX_MAGIC];
		payload.extend_from_slice(&stream.out());
		let prehash = Keccak256::digest(&payload);
		let signature =
			k256::ecdsa::Signature::from_scalars(self.r.to_h256().0, self.s.to_h256().0).ok()?;
		let recovery_id = k256::ecdsa::RecoveryId::from_byte(self.y_parity)?;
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
}

/// The prefix of an authorization tuple's signing hash: `0x05`, while `0x04` is the type of
/// the transaction envelope that carries the tuple.
const SET_CODE_TX_MAGIC: u8 = 0x05;

/// Decodes one EIP-2718 transaction envelope of types 0 to 4.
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
		0x04 => set_code(payload),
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
		authorizations: Vec::new(),
		signature: Signature::legacy(fields[6].uint()?, fields[7].uint()?, fields[8].uint()?),
	})
}

/// Decodes an EIP-2930 access-list transaction.
fn access_list(payload: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(payload)?, 11)?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::AccessList,
		chain_id: Some(typed_chain_id(&fields[0])?),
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
		authorizations: Vec::new(),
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
		chain_id: Some(typed_chain_id(&fields[0])?),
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
		authorizations: Vec::new(),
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
		chain_id: Some(typed_chain_id(&fields[0])?),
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
		authorizations: Vec::new(),
		signature: Signature::typed(fields[11].uint()?, fields[12].uint()?, fields[13].uint()?),
	})
}

/// A typed envelope's chain ID, which EELS decodes as a 64-bit integer.
fn typed_chain_id(item: &Item<'_>) -> Result<U256, DecodeError> {
	let chain_id = item.uint()?;
	if chain_id > U256::from(u64::MAX) {
		return Err(DecoderError::RlpIsTooBig.into());
	}
	Ok(chain_id)
}

/// An EIP-7702 transaction's nonce, which EELS decodes as a 64-bit integer.
fn typed_nonce(item: &Item<'_>) -> Result<U256, DecodeError> {
	let nonce = item.uint()?;
	if nonce > U256::from(u64::MAX) {
		return Err(DecoderError::RlpIsTooBig.into());
	}
	Ok(nonce)
}

/// Decodes an EIP-7702 set-code transaction.
fn set_code(payload: &[u8]) -> Result<DecodedTransaction, DecodeError> {
	let fields = fields(exactly_one(payload)?, 13)?;
	let max_priority = fields[2].uint()?;
	let max = fields[3].uint()?;
	Ok(DecodedTransaction {
		transaction_type: TransactionType::SetCode,
		chain_id: Some(typed_chain_id(&fields[0])?),
		nonce: typed_nonce(&fields[1])?,
		gas_price: TransactGasPrice::FeeMarket { max_priority, max },
		maximum_gas_price: max,
		gas_limit: fields[4].uint()?,
		action: fields[5].action()?,
		value: fields[6].uint()?,
		input: fields[7].data()?.to_vec(),
		access_list: access_list_items(&fields[8])?,
		max_fee_per_blob_gas: None,
		blob_versioned_hashes: Vec::new(),
		authorizations: authorization_items(&fields[9])?,
		signature: Signature::typed(fields[10].uint()?, fields[11].uint()?, fields[12].uint()?),
	})
}

/// Decodes an authorization list, applying the EIP's field bounds. A chain ID, an `r` or an
/// `s` wider than 32 bytes is already refused by [`Item::uint`]; a nonce of 2^64 or more and
/// a y parity of 2^8 or more are refused here.
fn authorization_items(item: &Item<'_>) -> Result<Vec<DecodedAuthorization>, DecodeError> {
	item.items()?
		.iter()
		.map(|entry| {
			let fields = fields(*entry, 6)?;
			let nonce = fields[2].uint()?;
			if nonce > U256::from(u64::MAX) {
				return Err(DecoderError::RlpIsTooBig.into());
			}
			let y_parity = fields[3].uint()?;
			if y_parity > U256::from(u8::MAX) {
				return Err(DecoderError::RlpIsTooBig.into());
			}
			Ok(DecodedAuthorization {
				chain_id: fields[0].uint()?,
				address: fields[1].address()?,
				nonce: nonce.low_u64(),
				y_parity: y_parity.low_u32() as u8,
				r: fields[4].uint()?,
				s: fields[5].uint()?,
			})
		})
		.collect()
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
			// A legacy envelope's chain ID travels in `v`. A protected envelope and a fixture
			// that states one must agree; a pre-EIP-155 envelope commits to none, so the
			// fixture's `chainId` says nothing about it.
			TransactionType::Legacy => match (self.envelope_chain_id(), expected.chain_id) {
				(Some(envelope), Some(stated)) => envelope == stated,
				_ => true,
			},
			TransactionType::AccessList | TransactionType::FeeMarket => {
				self.states_chain_id(expected) && self.access_list == expected.access_list
			}
			TransactionType::Blob => {
				self.states_chain_id(expected)
					&& self.access_list == expected.access_list
					&& self.max_fee_per_blob_gas == expected.max_fee_per_blob_gas
					&& self.blob_versioned_hashes == expected.blob_versioned_hashes
			}
			TransactionType::SetCode => {
				self.states_chain_id(expected)
					&& self.access_list == expected.access_list
					&& self.authorizations.len() == expected.authorizations.len()
					&& self
						.authorizations
						.iter()
						.zip(&expected.authorizations)
						.all(|(decoded, stated)| {
							decoded.chain_id == stated.chain_id
								&& decoded.address == stated.address
								&& U256::from(decoded.nonce) == stated.nonce
								&& U256::from(decoded.y_parity) == stated.y_parity
								&& decoded.r == stated.r && decoded.s == stated.s
						})
			}
		}
	}

	/// The EIP-155 chain ID that the envelope commits to: a typed envelope's own field, or the
	/// value that a legacy `v` derives. The legacy value comes from `v` alone, so that a wrong
	/// chain is reported before the signature's scalars are checked; `None` when the envelope
	/// carries none, and for a `v` that derives no 64-bit chain ID, which the signature check
	/// refuses.
	pub fn envelope_chain_id(&self) -> Option<U256> {
		match self.transaction_type {
			TransactionType::Legacy => match self.signature {
				Signature::Legacy { v, .. } => Signature::legacy_chain_id(v),
				Signature::Typed { .. } => None,
			},
			_ => self.chain_id,
		}
	}

	/// Whether the envelope agrees with the chain ID that the fixture states, where it states
	/// one; a fixture that omits it leaves the envelope's own chain ID to validation.
	fn states_chain_id(&self, expected: &NormalizedTransaction) -> bool {
		match expected.chain_id {
			Some(chain_id) => self.chain_id == Some(chain_id),
			None => true,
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
			TransactionType::SetCode => 10,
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
		if self.transaction_type == TransactionType::SetCode {
			stream.begin_list(self.authorizations.len());
			for authorization in &self.authorizations {
				stream.begin_list(6);
				append_uint(&mut stream, authorization.chain_id);
				stream.append(&authorization.address.as_bytes());
				append_uint(&mut stream, U256::from(authorization.nonce));
				append_uint(&mut stream, U256::from(authorization.y_parity));
				append_uint(&mut stream, authorization.r);
				append_uint(&mut stream, authorization.s);
			}
		}
		let mut payload = vec![match self.transaction_type {
			TransactionType::AccessList => 0x01,
			TransactionType::FeeMarket => 0x02,
			TransactionType::Blob => 0x03,
			TransactionType::SetCode => 0x04,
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
				if *v == U256::from(27u64) {
					Some((None, 0))
				} else if *v == U256::from(28u64) {
					Some((None, 1))
				} else {
					let chain_id = Self::legacy_chain_id(*v)?;
					let recovery_id = ((*v - U256::from(35u64)) % U256::from(2u64)).low_u32() as u8;
					Some((Some(chain_id), recovery_id))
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

	/// The EIP-155 chain ID that a legacy `v` derives from `v` alone. `None` for the pre-EIP-155
	/// `v` of 27 or 28, for a `v` below 35, and for one whose chain ID does not fit 64 bits: a
	/// signature check refuses the latter two, as EELS's `chain_id` does.
	fn legacy_chain_id(v: U256) -> Option<U256> {
		if v < U256::from(35u64) {
			return None;
		}
		let chain_id = (v - U256::from(35u64)) / U256::from(2u64);
		if chain_id > U256::from(u64::MAX) {
			return None;
		}
		Some(chain_id)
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

	/// `tests/prague/eip7702_set_code_tx/test_set_code_txs.py::test_valid_tx_invalid_chain_id[fork_Prague-state_test-auth_chain_id=2**256-1]`.
	const SET_CODE_TRANSACTION: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"maxPriorityFeePerGas": "0x00",
		"maxFeePerGas": "0x07",
		"gasLimit": ["0x07270e00"],
		"to": "0xff48a0de56309c2af5b6b566e2a8698f8d59727f",
		"value": ["0x00"],
		"data": ["0x"],
		"accessLists": [[]],
		"authorizationList": [{
			"chainId": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
			"address": "0x953754cafd08e1d4f269b294f5b843ed18e487e5",
			"nonce": "0x00",
			"v": "0x01",
			"r": "0xb752894f456958ccdff011e15dd948fb18faa74afa5c418ca739fd3785c4c30e",
			"s": "0x6d2f18596ccf3fdcaf5e13abd5c2f9e156254290507c340a9df29a4e635cab42",
			"signer": "0xc0f6dc9e5836f54caadbf59cc69346c508e1992b",
			"yParity": "0x01"
		}],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"secretKey": "0x1ad604b3d94e06ec50b27732ec677f3d857c4d588f082f0016317697dd3a2d92"
	}"#;
	const SET_CODE_TXBYTES: &str = "0x04f8e2018080078407270e0094ff48a0de56309c2af5b6b566e2a8698f8d59727f8080c0f87cf87aa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff94953754cafd08e1d4f269b294f5b843ed18e487e58001a0b752894f456958ccdff011e15dd948fb18faa74afa5c418ca739fd3785c4c30ea06d2f18596ccf3fdcaf5e13abd5c2f9e156254290507c340a9df29a4e635cab4201a09ac4a702cd2545b5e3a2adf5e9d185123f0f98537a8f99a38c083aeaa883af60a0341b51c54a9dddfef4e20a19b34a3a6811d995c92aa3e0f5c4b85ae82dba5f5a";

	/// `tests/prague/eip7702_set_code_tx/test_set_code_txs.py::test_valid_tx_invalid_auth_signature[fork_Prague-state_test-v=2**8-1,r=s=2**256-1]`.
	const VALID_TX_INVALID_AUTH_SIGNATURE_FF: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"maxPriorityFeePerGas": "0x00",
		"maxFeePerGas": "0x07",
		"gasLimit": ["0x07270e00"],
		"to": "0x6280aceac5db12798d67870e2447ac01ab4e316a",
		"value": ["0x00"],
		"data": ["0x"],
		"accessLists": [[]],
		"authorizationList": [{
			"chainId": "0x01",
			"address": "0x0000000000000000000000000000000000000000",
			"nonce": "0x00",
			"v": "0xff",
			"r": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
			"s": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
			"yParity": "0xff"
		}],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"secretKey": "0x1ad604b3d94e06ec50b27732ec677f3d857c4d588f082f0016317697dd3a2d92"
	}"#;
	const VALID_TX_INVALID_AUTH_SIGNATURE_FF_TXBYTES: &str = "0x04f8c3018080078407270e00946280aceac5db12798d67870e2447ac01ab4e316a8080c0f85df85b019400000000000000000000000000000000000000008081ffa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff80a0a47a644bdb2a12055f9d3632b4166a3f97164d6cb960dbd512523fe0d84569e1a04207ac7046843dffbc931de7b42379c5dd5e33102d3c5908d31f122e106864eb";

	/// `tests/prague/eip7702_set_code_tx/test_set_code_txs.py::test_valid_tx_invalid_auth_signature[fork_Prague-state_test-s=SECP256K1N_OVER_2+1]`.
	const VALID_TX_INVALID_AUTH_SIGNATURE_HIGH_S: &str = r#"{
		"chainId": "0x01",
		"nonce": "0x00",
		"maxPriorityFeePerGas": "0x00",
		"maxFeePerGas": "0x07",
		"gasLimit": ["0x07270e00"],
		"to": "0x6280aceac5db12798d67870e2447ac01ab4e316a",
		"value": ["0x00"],
		"data": ["0x"],
		"accessLists": [[]],
		"authorizationList": [{
			"chainId": "0x01",
			"address": "0x0000000000000000000000000000000000000000",
			"nonce": "0x00",
			"v": "0x00",
			"r": "0x01",
			"s": "0x7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a1",
			"signer": "0x3241f66f8d1f7fbd7f1b369671b54732ffa8f35d",
			"yParity": "0x00"
		}],
		"sender": "0xf6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff",
		"secretKey": "0x1ad604b3d94e06ec50b27732ec677f3d857c4d588f082f0016317697dd3a2d92"
	}"#;
	const VALID_TX_INVALID_AUTH_SIGNATURE_HIGH_S_TXBYTES: &str = "0x04f8a2018080078407270e00946280aceac5db12798d67870e2447ac01ab4e316a8080c0f83cf83a01940000000000000000000000000000000000000000808001a07fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a180a01395a53d5e43ab23664d4d281b58257c6d6071a4b4da7dde9b71e88da699d528a058902b38f6cb1ed4d53dd74c3c38afada5f9d73014aab732ecbb4d7e4850ba04";

	/// Decodes a fixture's envelope and returns its only authorization tuple.
	fn authorization(transaction: &str, txbytes: &str) -> DecodedAuthorization {
		let expected = normalized(transaction, txbytes);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert!(decoded.matches(&expected));
		assert_eq!(decoded.authorizations.len(), 1);
		decoded.authorizations[0]
	}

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
	fn set_code_transaction_decodes() {
		decodes(
			SET_CODE_TRANSACTION,
			SET_CODE_TXBYTES,
			TransactionType::SetCode,
		);
	}

	#[test]
	fn malformed_envelopes_are_refused() {
		for (transaction, txbytes) in [
			(EIP155_TRANSACTION, EIP155_TXBYTES),
			(LEGACY_TRANSACTION, LEGACY_TXBYTES),
			(ACCESS_LIST_TRANSACTION, ACCESS_LIST_TXBYTES),
			(FEE_MARKET_TRANSACTION, FEE_MARKET_TXBYTES),
			(BLOB_TRANSACTION, BLOB_TXBYTES),
			(SET_CODE_TRANSACTION, SET_CODE_TXBYTES),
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
	fn unknown_transaction_types_are_refused() {
		assert!(matches!(
			decode(&[0x05, 0xc0]),
			Err(DecodeError::UnsupportedType(5))
		));
		assert!(matches!(decode(&[]), Err(DecodeError::Empty)));
	}

	/// An EIP-7702 envelope with one tuple whose nonce is `nonce`, so that the tuple's nonce
	/// bound can be checked on its own: every other field is valid.
	fn set_code_envelope(nonce: U256) -> Vec<u8> {
		set_code_envelope_fields(U256::from(1u64), U256::from(0u64), nonce)
	}

	/// An EIP-7702 envelope with the given outer chain ID and nonce, and one tuple whose nonce
	/// is `tuple_nonce`.
	fn set_code_envelope_fields(chain_id: U256, outer_nonce: U256, tuple_nonce: U256) -> Vec<u8> {
		let mut payload = RlpStream::new_list(13);
		append_uint(&mut payload, chain_id);
		append_uint(&mut payload, outer_nonce);
		append_uint(&mut payload, U256::ZERO);
		append_uint(&mut payload, U256::from(7u64));
		append_uint(&mut payload, U256::from(100_000u64));
		payload.append(&H160::from([0x11; 20]).as_bytes());
		append_uint(&mut payload, U256::ZERO);
		payload.append_empty_data();
		payload.begin_list(0);
		payload.begin_list(1);
		payload.begin_list(6);
		append_uint(&mut payload, U256::from(1u64));
		payload.append(&H160::from([0x22; 20]).as_bytes());
		append_uint(&mut payload, tuple_nonce);
		append_uint(&mut payload, U256::ONE);
		append_uint(&mut payload, U256::ONE);
		append_uint(&mut payload, U256::ONE);
		append_uint(&mut payload, U256::ONE);
		append_uint(&mut payload, U256::ONE);
		append_uint(&mut payload, U256::ONE);
		let mut raw = vec![0x04];
		raw.extend_from_slice(&payload.out());
		raw
	}

	#[test]
	fn authorization_fields_are_bounded() {
		// U64::MAX is the largest nonce that a tuple can carry.
		assert!(decode(&set_code_envelope(U256::from(u64::MAX))).is_ok());
		assert!(matches!(
			decode(&set_code_envelope(U256::from(u64::MAX) + U256::ONE)),
			Err(DecodeError::Rlp(DecoderError::RlpIsTooBig))
		));

		// The wide chain ID and the full-range parity both fit their fields.
		let wide = authorization(SET_CODE_TRANSACTION, SET_CODE_TXBYTES);
		assert_eq!(wide.chain_id, U256::from_h256(H256::repeat_byte(0xff)));
		assert_eq!(wide.y_parity, 1);

		let parity = authorization(
			VALID_TX_INVALID_AUTH_SIGNATURE_FF,
			VALID_TX_INVALID_AUTH_SIGNATURE_FF_TXBYTES,
		);
		assert_eq!(parity.y_parity, 0xff);
	}

	#[test]
	fn typed_envelopes_bound_their_chain_id_and_the_set_code_nonce() {
		let one = U256::from(1u64);
		let zero = U256::from(0u64);
		let two_to_64 = U256::from(u64::MAX) + one;
		// The outer nonce of a type-4 transaction is a 64-bit integer in EELS.
		assert!(decode(&set_code_envelope_fields(one, two_to_64 - one, zero)).is_ok());
		assert!(matches!(
			decode(&set_code_envelope_fields(one, two_to_64, zero)),
			Err(DecodeError::Rlp(DecoderError::RlpIsTooBig))
		));
		// So is every typed envelope's outer chain ID.
		assert!(decode(&set_code_envelope_fields(two_to_64 - one, zero, zero)).is_ok());
		assert!(matches!(
			decode(&set_code_envelope_fields(two_to_64, zero, zero)),
			Err(DecodeError::Rlp(DecoderError::RlpIsTooBig))
		));
	}

	#[test]
	fn authorities_follow_the_recovery_rules() {
		let wide = authorization(SET_CODE_TRANSACTION, SET_CODE_TXBYTES);
		assert_eq!(
			wide.recover_authority(),
			Some(H160::from_slice(
				&hex::decode("c0f6dc9e5836f54caadbf59cc69346c508e1992b").unwrap()
			))
		);

		let mut parity = wide;
		parity.y_parity = 2;
		assert_eq!(parity.recover_authority(), None);

		let mut zero_r = wide;
		zero_r.r = U256::ZERO;
		assert_eq!(zero_r.recover_authority(), None);

		// The fixture states a signer for this tuple, whose `s` is one above half the curve
		// order, but EELS's rules reject it, so the signer is not the rule.
		let high_s = authorization(
			VALID_TX_INVALID_AUTH_SIGNATURE_HIGH_S,
			VALID_TX_INVALID_AUTH_SIGNATURE_HIGH_S_TXBYTES,
		);
		assert_eq!(high_s.s, U256::from_h256(CURVE_ORDER_HALF) + U256::ONE);
		assert_eq!(high_s.recover_authority(), None);
	}

	#[test]
	fn legacy_signatures_bound_the_chain_id_that_v_derives() {
		let one = U256::from(1u64);
		let checked = |v: U256| Signature::legacy(v, one, one).checked();
		assert_eq!(checked(U256::from(27u64)), Some((None, 0)));
		assert_eq!(checked(U256::from(28u64)), Some((None, 1)));
		assert_eq!(checked(U256::from(34u64)), None);
		assert_eq!(
			checked(U256::from(35u64)),
			Some((Some(U256::from(0u64)), 0))
		);
		assert_eq!(
			checked(U256::from(36u64)),
			Some((Some(U256::from(0u64)), 1))
		);
		assert_eq!(
			checked(U256::from(37u64)),
			Some((Some(U256::from(1u64)), 0))
		);
		// A `v` above 2^64 is valid while the chain ID that it derives fits 64 bits, and
		// invalid when it does not.
		let two_to_64 = U256::from(u64::MAX) + one;
		let two_to_63 = two_to_64 / U256::from(2u64);
		assert_eq!(
			checked(two_to_64 + U256::from(35u64)),
			Some((Some(two_to_63), 0))
		);
		assert_eq!(
			checked(two_to_64 * U256::from(2u64) + U256::from(35u64)),
			None
		);
	}

	#[test]
	fn a_legacy_envelope_with_a_wide_v_recovers_its_sender() {
		let key = k256::ecdsa::SigningKey::from_bytes(&[7u8; 32].into()).expect("signing key");
		let chain_id = (U256::from(u64::MAX) + U256::from(1u64)) / U256::from(2u64);
		let to = H160::from([0x11; 20]);
		let unsigned = || {
			let mut stream = RlpStream::new_list(9);
			append_uint(&mut stream, U256::from(0u64));
			append_uint(&mut stream, U256::from(10u64));
			append_uint(&mut stream, U256::from(21_000u64));
			stream.append(&to.as_bytes());
			append_uint(&mut stream, U256::from(0u64));
			stream.append_empty_data();
			append_uint(&mut stream, chain_id);
			append_uint(&mut stream, U256::from(0u64));
			append_uint(&mut stream, U256::from(0u64));
			stream
		};
		let prehash = Keccak256::digest(unsigned().out());
		let (signature, recovery_id) = key
			.sign_prehash_recoverable(prehash.as_slice())
			.expect("signature");
		let bytes = signature.to_bytes();
		let r = U256::from_h256(H256::from_slice(&bytes[..32]));
		let s = U256::from_h256(H256::from_slice(&bytes[32..]));
		let v = chain_id * U256::from(2u64) + U256::from(35u64) + U256::from(recovery_id.to_byte());

		let mut envelope = RlpStream::new_list(9);
		append_uint(&mut envelope, U256::from(0u64));
		append_uint(&mut envelope, U256::from(10u64));
		append_uint(&mut envelope, U256::from(21_000u64));
		envelope.append(&to.as_bytes());
		append_uint(&mut envelope, U256::from(0u64));
		envelope.append_empty_data();
		append_uint(&mut envelope, v);
		append_uint(&mut envelope, r);
		append_uint(&mut envelope, s);
		let decoded = decode(&envelope.out()).expect("decodable envelope");
		assert_eq!(decoded.transaction_type, TransactionType::Legacy);
		assert_eq!(decoded.envelope_chain_id(), Some(chain_id));
		let point = key.verifying_key().to_encoded_point(false);
		let digest = Keccak256::digest(&point.as_bytes()[1..]);
		assert_eq!(
			decoded.recover_sender(),
			Some(H160::from_slice(&digest[12..]))
		);
	}

	#[test]
	fn a_protected_legacy_chain_id_must_agree_with_the_fixture() {
		// The envelope is signed for chain 1; the fixture may cross-check that, and a
		// disagreement is an inconsistent fixture like any other field's.
		let mut expected = normalized(EIP155_TRANSACTION, EIP155_TXBYTES);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert_eq!(decoded.envelope_chain_id(), Some(U256::from(1u64)));
		assert!(decoded.matches(&expected));
		expected.chain_id = Some(U256::from(2u64));
		assert!(!decoded.matches(&expected));
	}

	#[test]
	fn a_pre_eip155_envelope_commits_to_no_chain_id() {
		let mut expected = normalized(LEGACY_TRANSACTION, LEGACY_TXBYTES);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert_eq!(decoded.envelope_chain_id(), None);
		// A fixture may still state the chain that it runs on; the envelope says nothing
		// about it.
		expected.chain_id = Some(U256::from(2u64));
		assert!(decoded.matches(&expected));
	}

	#[test]
	fn a_protected_chain_id_comes_from_v_alone() {
		// `v = 39` derives chain 2 even though `r = 0` leaves no signature to recover.
		let mut stream = RlpStream::new_list(9);
		append_uint(&mut stream, U256::from(0u64));
		append_uint(&mut stream, U256::from(10u64));
		append_uint(&mut stream, U256::from(21_000u64));
		stream.append_empty_data();
		append_uint(&mut stream, U256::from(0u64));
		stream.append_empty_data();
		append_uint(&mut stream, U256::from(39u64));
		append_uint(&mut stream, U256::from(0u64));
		append_uint(&mut stream, U256::from(1u64));
		let decoded = decode(&stream.out()).expect("decodable envelope");
		assert_eq!(decoded.envelope_chain_id(), Some(U256::from(2u64)));
		assert_eq!(decoded.recover_sender(), None);
	}

	#[test]
	fn high_s_signatures_decode_but_do_not_recover() {
		let expected = normalized(HIGH_S_TRANSACTION, HIGH_S_TXBYTES);
		let decoded = decode(&expected.raw).expect("decodable envelope");
		assert!(decoded.matches(&expected));
		assert_eq!(decoded.recover_sender(), None);
	}
}

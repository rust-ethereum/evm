//! Support for the EIP-2537 entry point tests.
//!
//! A test binary that uses this module declares `mod support;`. The module
//! builds a small in-memory backend that holds one contract, assembles the
//! contracts that the tests run, and runs one call transaction through the
//! entry point that a test names.

#![allow(dead_code)]

use std::collections::BTreeMap;

use evm::{
	HeapTransact,
	backend::{
		InMemoryAccount, InMemoryBackend, InMemoryEnvironment, OverlayedBackend, RuntimeBackend,
		RuntimeBaseBackend,
	},
	interpreter::{Capture, ExitError},
	standard::{
		Config, TransactArgs, TransactArgsCallCreate, TransactValue, TransactValueCallCreate,
	},
	uint::{H160, H256, U256, U256Ext},
};
use evm_mainnet::MAINNET_INVOKER;

/// Address of the transaction caller, which holds a large balance.
pub const CALLER: u64 = 0x01;
/// Address of the test contract.
pub const CONTRACT: u64 = 0x0a00;
/// Gas limit of the test transactions, enough for every test here.
pub const GAS_LIMIT: u64 = 1_000_000;

/// The Prague configuration, with the EIP-2537 precompiles on.
pub static PRAGUE: Config = Config::prague();
/// The Cancun configuration, without them.
pub static CANCUN: Config = Config::cancun();

/// Opcode `STOP`.
pub const STOP: u8 = 0x00;
/// Opcode `POP`.
pub const POP: u8 = 0x50;
/// Opcode `MLOAD`.
pub const MLOAD: u8 = 0x51;
/// Opcode `SSTORE`.
pub const SSTORE: u8 = 0x55;
/// Opcode `RETURN`.
pub const RETURN: u8 = 0xf3;
/// Opcode `CODECOPY`.
const CODECOPY: u8 = 0x39;
/// Opcode `EXTCODESIZE`.
const EXTCODESIZE: u8 = 0x3b;
/// Opcode `RETURNDATASIZE`.
const RETURNDATASIZE: u8 = 0x3d;
/// Opcode `CALL`.
const CALL: u8 = 0xf1;

/// The address whose low 64 bits are `value`.
///
/// `H160::from_low_u64_be` needs `primitive-types`' `std` feature, which a test
/// build without default features does not enable, so build the address
/// through `U256` instead.
pub fn address_of(value: u64) -> H160 {
	U256::from_u64(value).to_h160()
}

/// The word whose low 64 bits are `value`, built like [`address_of`].
pub fn word_of(value: u64) -> H256 {
	U256::from_u64(value).to_h256()
}

/// Decode hex, ignoring whitespace.
pub fn hex(text: &str) -> Vec<u8> {
	let digits: Vec<u8> = text
		.bytes()
		.filter(|byte| !byte.is_ascii_whitespace())
		.collect();
	assert!(digits.len().is_multiple_of(2), "the hex has whole bytes");

	digits
		.chunks(2)
		.map(|pair| (nibble(pair[0]) << 4) | nibble(pair[1]))
		.collect()
}

/// The value of one hex digit.
fn nibble(byte: u8) -> u8 {
	match byte {
		b'0'..=b'9' => byte - b'0',
		b'a'..=b'f' => byte - b'a' + 10,
		b'A'..=b'F' => byte - b'A' + 10,
		_ => panic!("{byte:#04x} is not a hex digit"),
	}
}

/// The environment that the tests run in: zeroes, as on a fresh chain.
fn environment() -> InMemoryEnvironment {
	InMemoryEnvironment {
		block_hashes: BTreeMap::new(),
		block_number: U256::ZERO,
		block_coinbase: H160::default(),
		block_timestamp: U256::ZERO,
		block_difficulty: U256::ZERO,
		block_randomness: None,
		block_gas_limit: U256::ZERO,
		block_base_fee_per_gas: U256::ZERO,
		blob_base_fee_per_gas: U256::ZERO,
		blob_versioned_hashes: Vec::new(),
		chain_id: U256::ZERO,
	}
}

/// A backend that holds the caller and one contract, and nothing else.
fn backend(code: Vec<u8>) -> InMemoryBackend {
	let mut backend = InMemoryBackend {
		environment: environment(),
		state: BTreeMap::new(),
	};

	backend.state.insert(
		address_of(CALLER),
		InMemoryAccount {
			balance: U256::from_u64(1_000_000_000_000_000_000),
			code: Vec::new(),
			nonce: U256::ONE,
			storage: BTreeMap::new(),
			transient_storage: BTreeMap::new(),
		},
	);
	backend.state.insert(
		address_of(CONTRACT),
		InMemoryAccount {
			balance: U256::ZERO,
			code,
			nonce: U256::ZERO,
			storage: BTreeMap::new(),
			transient_storage: BTreeMap::new(),
		},
	);

	backend
}

/// An entry point that a transaction runs through.
#[derive(Clone, Copy, Debug)]
pub enum Route {
	/// `evm::transact` with no heap depth, so every call recurses.
	Recursive,
	/// `evm::transact` with a heap depth of 1, so the callees of the
	/// transaction run on the heap call stack.
	Hybrid,
	/// [`HeapTransact`] from the top.
	Heap,
	/// `evm_mainnet::transact`.
	Mainnet,
	/// `evm_mainnet::transact_static`.
	MainnetStatic,
	/// A direct `with_mainnet_invoker!` invocation.
	Invoker,
}

impl Route {
	/// Name of the entry point, for assertion messages.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Recursive => "evm::transact with no heap depth",
			Self::Hybrid => "evm::transact with heap depth 1",
			Self::Heap => "HeapTransact",
			Self::Mainnet => "evm_mainnet::transact",
			Self::MainnetStatic => "evm_mainnet::transact_static",
			Self::Invoker => "with_mainnet_invoker!",
		}
	}
}

/// The result of a transaction, with the backend that it ran against.
pub struct Run {
	/// The transaction's result.
	pub result: Result<TransactValue, ExitError>,
	/// The backend after the transaction.
	pub backend: OverlayedBackend<'static, InMemoryBackend>,
}

impl Run {
	/// The transaction's value, which panics if the transaction failed.
	pub fn value(&self) -> &TransactValue {
		self.result.as_ref().expect("the transaction succeeds")
	}

	/// The gas that the transaction used.
	pub fn used_gas(&self) -> u64 {
		self.value().used_gas.to_u64()
	}

	/// The return data of the call transaction.
	pub fn retval(&self) -> &[u8] {
		match &self.value().call_create {
			TransactValueCallCreate::Call { retval, .. } => retval,
			TransactValueCallCreate::Create { .. } => panic!("the transaction is a call"),
		}
	}

	/// The contract's storage at `slot`.
	pub fn storage(&self, slot: u64) -> H256 {
		self.backend.storage(address_of(CONTRACT), word_of(slot))
	}

	/// Whether `address` is cold in the backend after the transaction.
	pub fn is_cold(&self, address: u64) -> bool {
		self.backend.is_cold(address_of(address), None)
	}
}

/// Run a call transaction to [`CONTRACT`] through the given entry point.
pub fn run(route: Route, config: &'static Config, code: Vec<u8>) -> Run {
	let mut backend = OverlayedBackend::new(backend(code), &config.runtime);
	let args = TransactArgs {
		call_create: TransactArgsCallCreate::Call {
			address: address_of(CONTRACT),
			data: Vec::new(),
		},
		caller: address_of(CALLER),
		value: U256::ZERO,
		gas_limit: U256::from_u64(GAS_LIMIT),
		gas_price: U256::ONE.into(),
		access_list: Vec::new(),
		config,
	};

	let result = match route {
		Route::Recursive => evm::transact(args, None, &mut backend, &MAINNET_INVOKER),
		Route::Hybrid => evm::transact(args, Some(1), &mut backend, &MAINNET_INVOKER),
		Route::Heap => heap_transact(args, &mut backend),
		Route::Mainnet => evm_mainnet::transact(args, &mut backend),
		Route::MainnetStatic => evm_mainnet::transact_static(args, &mut backend),
		Route::Invoker => {
			evm_mainnet::with_mainnet_invoker!(|invoker| evm::transact(
				args,
				None,
				&mut backend,
				&invoker
			))
		}
	};

	Run { result, backend }
}

/// Run a transaction on the heap call stack.
fn heap_transact(
	args: TransactArgs<'static>,
	backend: &mut OverlayedBackend<'static, InMemoryBackend>,
) -> Result<TransactValue, ExitError> {
	match HeapTransact::new(args, &MAINNET_INVOKER, backend) {
		Ok(mut transact) => match transact.run() {
			Capture::Exit(result) => result,
			Capture::Trap(infallible) => match *infallible {},
		},
		Err(err) => Err(err),
	}
}

/// A bytecode builder for the test contracts.
///
/// The code comes first and the data after it. [`Self::push_data`] leaves a
/// `PUSH2` of the data's code offset in the code, which [`Self::data`] fills
/// once the code's length is known.
#[derive(Default)]
pub struct Contract {
	code: Vec<u8>,
	patches: Vec<usize>,
}

impl Contract {
	/// A contract with no code.
	pub fn new() -> Self {
		Self::default()
	}

	/// Append an opcode.
	pub fn op(&mut self, opcode: u8) -> &mut Self {
		self.code.push(opcode);
		self
	}

	/// Append the shortest `PUSH` of the given value; zero takes a `PUSH1`.
	pub fn push(&mut self, value: u64) -> &mut Self {
		let bytes = value.to_be_bytes();
		let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(7);
		let bytes = &bytes[start..];

		self.code.push(0x5f + bytes.len() as u8);
		self.code.extend_from_slice(bytes);

		self
	}

	/// Append a `PUSH2` of the data section's code offset, which [`Self::data`]
	/// fills.
	pub fn push_data(&mut self) -> &mut Self {
		self.code.push(0x61);
		self.patches.push(self.code.len());
		self.code.extend_from_slice(&[0, 0]);
		self
	}

	/// Append the data section, and return the whole code.
	pub fn data(mut self, data: &[u8]) -> Vec<u8> {
		let offset = self.code.len() as u16;
		for patch in self.patches {
			self.code[patch..patch + 2].copy_from_slice(&offset.to_be_bytes());
		}
		self.code.extend_from_slice(data);
		self.code
	}
}

/// The price of the scenario's G1MSM: two pairs with the EIP's discount,
/// `2 * 12,000 * 949 / 1,000`.
pub const SCENARIO_G1_MSM_GAS: u64 = 22_776;
/// The price of the scenario's pairing: one pair and the base,
/// `32,600 + 37,700`.
pub const SCENARIO_PAIRING_GAS: u64 = 70_300;
/// The price of `MAP_FP_TO_G1`.
pub const MAP_FP_TO_G1_GAS: u64 = 5_500;

/// The scenario contract.
///
/// It copies a 320-byte G1MSM input from its code, calls G1MSM with it, stores
/// the four words of the result, calls the pairing with the result as its G1
/// point and the identity as its G2 point, stores the pairing's word, and
/// returns that word.
pub fn scenario_contract(input: &[u8]) -> Vec<u8> {
	const MSM_RET: u64 = 0x140;
	const PAIRING_RET: u64 = 0x2c0;

	assert_eq!(input.len(), 320, "the MSM input has two pairs");

	let mut code = Contract::new();
	// memory[0..320) = the MSM input
	code.push(320).push_data().push(0).op(CODECOPY);
	// CALL 0x0c with memory[0..320), to memory[0x140..0x1c0)
	code.push(128)
		.push(MSM_RET)
		.push(320)
		.push(0)
		.push(0)
		.push(0x0c)
		.push(SCENARIO_G1_MSM_GAS)
		.op(CALL)
		.op(POP);
	// storage[0..4) = the MSM result, memory[0x140..0x1c0)
	for index in 0..4 {
		code.push(MSM_RET + 32 * index)
			.op(MLOAD)
			.push(index)
			.op(SSTORE);
	}
	// CALL 0x0f with memory[0x140..0x2c0), the MSM result and the zeroed
	// identity G2 point, to memory[0x2c0..0x2e0)
	code.push(32)
		.push(PAIRING_RET)
		.push(384)
		.push(MSM_RET)
		.push(0)
		.push(0x0f)
		.push(SCENARIO_PAIRING_GAS)
		.op(CALL)
		.op(POP);
	// storage[4] = the pairing result, memory[0x2c0..0x2e0)
	code.push(PAIRING_RET).op(MLOAD).push(4).op(SSTORE);
	// return the pairing result
	code.push(32).push(PAIRING_RET).op(RETURN);

	code.data(input)
}

/// The boundary contract.
///
/// It copies a precompile input from its code, calls the precompile at
/// `address` with `gas`, stores the call's result at slot 0 and the size of
/// the return data at slot 1, and stops. It goes on whatever the call does.
pub fn boundary_contract(input: &[u8], address: u64, gas: u64) -> Vec<u8> {
	const RET_OFFSET: u64 = 0x200;

	let mut code = Contract::new();
	code.push(input.len() as u64)
		.push_data()
		.push(0)
		.op(CODECOPY);
	code.push(32)
		.push(RET_OFFSET)
		.push(input.len() as u64)
		.push(0)
		.push(0)
		.push(address)
		.push(gas)
		.op(CALL);
	// storage[0] = the call's result
	code.push(0).op(SSTORE);
	// storage[1] = the size of the return data
	code.op(RETURNDATASIZE).push(1).op(SSTORE);
	code.op(STOP);

	code.data(input)
}

/// The map contract.
///
/// It copies a 64-byte element from its code, calls `MAP_FP_TO_G1` with it to
/// memory[0x80..0x100), and returns the call's return data.
pub fn map_contract(input: &[u8]) -> Vec<u8> {
	assert_eq!(input.len(), 64, "the map input is one Fp element");

	let mut code = Contract::new();
	code.push(64).push_data().push(0).op(CODECOPY);
	code.push(128)
		.push(0x80)
		.push(64)
		.push(0)
		.push(0)
		.push(0x10)
		.push(MAP_FP_TO_G1_GAS)
		.op(CALL);
	code.op(RETURNDATASIZE).push(0x80).op(RETURN);

	code.data(input)
}

/// The warmth contract: it reads the code size of `address` and stops.
pub fn warmth_contract(address: u64) -> Vec<u8> {
	let mut code = Contract::new();
	code.push(address).op(EXTCODESIZE).op(STOP);
	code.data(&[])
}

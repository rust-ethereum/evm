//! The EIP-2537 precompiles through every entry point of the library.
//!
//! One scenario runs a contract that calls G1MSM with two pairs and then the
//! pairing, through `evm::transact` with no heap depth and with heap depth 1,
//! through [`evm::HeapTransact`], through `evm_mainnet::transact` and
//! `evm_mainnet::transact_static`, and through a direct `with_mainnet_invoker!`
//! invocation. Every entry point must give the same success, storage, output
//! and gas.
//!
//! Three more tests put a failing call at the EVM boundary: a malformed input,
//! a point outside its subgroup, and one gas too few. Each call fails, returns
//! no data and burns exactly the gas that the caller forwarded, and the caller
//! goes on.

mod support;

use evm::uint::H256;
use support::Route;

/// The input of the EIP's `bls_g1msm_(2g1+inf)` vector: the G1 generator with
/// scalar 2, and the identity with scalar 2.
const MSM_INPUT: &str = "\
	0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac58\
	6c55e83ff97a1aeffb3af00adb22c6bb0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4\
	fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e100000000000000000000000000000000\
	000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000\
	000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
	000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
	0000000000000000000000000000000000000000000000000000000000000002";

/// The vector's expected result: 2 * G1 in 128 bytes.
const MSM_OUTPUT: &str = "\
	000000000000000000000000000000000572cbea904d67468808c8eb50a9450c9721db309128012543902d0ac358a62a\
	e28f75bb8f1c7c42c39a8c5529bf0f4e00000000000000000000000000000000166a9d8cabc673a322fda673779d8e38\
	22ba3ecb8670e461f73bb9021d5fd76a4c56d9d4cd16bd1bba86881979749d28";

/// The pairing's expected output: one, since its product of pairings is one.
/// The EIP's `bls_pairing_e(G1,0)` vector answers the same for a pair that
/// holds the identity.
const PAIRING_OUTPUT: &str = "\
	0000000000000000000000000000000000000000000000000000000000000001";

/// The input of the EIP's `bls_g1add_short_input` failure vector: 255 bytes,
/// one short of the two G1 points that G1ADD takes.
const MALFORMED_G1_ADD_INPUT: &str = "\
	00000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c\
	55e83ff97a1aeffb3af00adb22c6bb0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fc\
	f5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e10000000000000000000000000000000011\
	2b98340eee2777cc3c14163dea3ec97977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca942600\
	000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185ca\
	7b8f4ef7088f813270ac3d48868a21";

/// The input of the EIP's `bls_g1msm_g1_not_in_correct_subgroup` failure
/// vector: two pairs, one of whose points is on the curve but outside the G1
/// subgroup that G1MSM checks.
const SUBGROUP_G1_MSM_INPUT: &str = "\
	000000000000000000000000000000000123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\
	0123456789abcdef0123456789abcdef00000000000000000000000000000000193fb7cedb32b2c3adc06ec11a96bc0d\
	661869316f5e4a577a9f7c179593987beb4fb2ee424dbb2f5dd891e228b46c4a00000000000000000000000000000000\
	0000000000000000000000000000000200000000000000000000000000000000112b98340eee2777cc3c14163dea3ec9\
	7977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca942600000000000000000000000000000000\
	186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185ca7b8f4ef7088f813270ac3d48868a21\
	0000000000000000000000000000000000000000000000000000000000000002";

/// The input of the EIP's `bls_g1add_g1+p1` vector: two G1 points, for the
/// call that forwards one gas less than the price.
const G1_ADD_INPUT: &str = "\
	0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac58\
	6c55e83ff97a1aeffb3af00adb22c6bb0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4\
	fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e100000000000000000000000000000000\
	112b98340eee2777cc3c14163dea3ec97977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca9426\
	00000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185\
	ca7b8f4ef7088f813270ac3d48868a21";

/// The gas that the scenario transaction uses.
///
/// The intrinsic cost of a call transaction with no calldata is 21,000. The
/// contract pays 42 for three pushes and the 320-byte `CODECOPY`
/// (3 + 3 * 10), and 30 for the first ten memory words (3 * 10 + 100 / 512).
/// Each `CALL` pays seven 3-gas pushes and 100 for EIP-2929's warm account
/// access, and its memory growth: 12 for the first call (14 words, 42, less
/// the 30 already paid) and 28 for the second (23 words, 69 + 529 / 512, less
/// 42). The two `POP`s cost 2 each. The five `SSTORE`s write a cold slot from
/// zero, 20,000 + 2,100 each, with 9 gas of pushes and `MLOAD`s each, so
/// 22,109 each. The final two pushes and `RETURN` cost 6. The precompiles
/// themselves charge the EIP's prices: 2 * 12,000 * 949 / 1,000 = 22,776 for
/// G1MSM, and 32,600 + 37,700 = 70,300 for the pairing.
///
/// 21,000 + 42 + 30 + 121 + 12 + 2 + 88,436 + 121 + 28 + 2 + 22,109 + 6
/// + 22,776 + 70,300 = 224,985
const SCENARIO_GAS: u64 = 224_985;

/// G1ADD's price in the EIP's gas schedule.
const G1_ADD_GAS: u64 = 375;

/// The gas that a boundary transaction with an eight-word input uses: 21,000
/// intrinsic, 36 for the pushes and the `CODECOPY` (3 + 3 * 8), 24 for the
/// first eight memory words, 121 for the `CALL`'s seven pushes and warm
/// access, 27 for memory to the 17 words of the return buffer (51 + 289 / 512,
/// less 24), 2,203 for the first store (one push and the 2,200 of a cold
/// `SSTORE` from zero to zero), 2,205 for the second, and the 100,000 that the
/// failed call burns.
///
/// 21,000 + 36 + 24 + 121 + 27 + 2,203 + 2,205 + 100,000 = 125,616
const BOUNDARY_GAS_EIGHT_WORDS: u64 = 125_616;

/// The same for the ten-word input: 42 for the `CODECOPY` (3 + 3 * 10), 30 for
/// the ten memory words, and 21 for the memory growth from 30 to 51.
///
/// 21,000 + 42 + 30 + 121 + 21 + 2,203 + 2,205 + 100,000 = 125,622
const BOUNDARY_GAS_TEN_WORDS: u64 = 125_622;

/// The same for the call that forwards one gas less than the price: the call
/// burns the 374 that it was forwarded, not the 100,000 of the tests above.
///
/// 21,000 + 36 + 24 + 121 + 27 + 2,203 + 2,205 + 374 = 25,990
const BOUNDARY_GAS_ONE_TOO_FEW: u64 = 25_990;

/// Run the scenario through one entry point, and check its success, storage,
/// output and gas.
fn scenario(route: Route) {
	let input = support::hex(MSM_INPUT);
	let output = support::hex(MSM_OUTPUT);
	let pairing = support::hex(PAIRING_OUTPUT);
	let run = support::run(route, &support::PRAGUE, support::scenario_contract(&input));
	let name = route.name();

	if let Err(err) = &run.result {
		panic!("{name}: the transaction fails with {err:?}");
	}
	assert_eq!(run.used_gas(), SCENARIO_GAS, "{name}: the gas used");
	assert_eq!(run.retval(), &pairing[..], "{name}: the output");
	for (index, word) in output.chunks(32).enumerate() {
		assert_eq!(
			run.storage(index as u64),
			H256::from_slice(word),
			"{name}: storage slot {index}"
		);
	}
	assert_eq!(
		run.storage(4),
		H256::from_slice(&pairing),
		"{name}: storage slot 4"
	);
}

#[test]
fn the_scenario_runs_through_evm_transact_with_no_heap_depth() {
	scenario(Route::Recursive);
}

#[test]
fn the_scenario_runs_through_evm_transact_with_a_heap_depth() {
	scenario(Route::Hybrid);
}

#[test]
fn the_scenario_runs_through_heap_transact() {
	scenario(Route::Heap);
}

#[test]
fn the_scenario_runs_through_mainnet_transact() {
	scenario(Route::Mainnet);
}

#[test]
fn the_scenario_runs_through_mainnet_transact_static() {
	scenario(Route::MainnetStatic);
}

#[test]
fn the_scenario_runs_through_a_direct_invoker() {
	scenario(Route::Invoker);
}

/// Run a boundary transaction, and check that the call failed without return
/// data, burned exactly the gas that the caller forwarded, and left the caller
/// going on.
fn boundary(input: &str, address: u64, gas: u64, used_gas: u64) {
	let input = support::hex(input);
	let run = support::run(
		Route::Mainnet,
		&support::PRAGUE,
		support::boundary_contract(&input, address, gas),
	);

	if let Err(err) = &run.result {
		panic!("the transaction fails with {err:?}");
	}
	assert_eq!(run.used_gas(), used_gas, "the gas used");
	assert_eq!(run.storage(0), support::word_of(0), "the call failed");
	assert_eq!(
		run.storage(1),
		support::word_of(0),
		"the call returned no data"
	);
}

#[test]
fn a_malformed_input_fails_the_call() {
	boundary(
		MALFORMED_G1_ADD_INPUT,
		0x0b,
		100_000,
		BOUNDARY_GAS_EIGHT_WORDS,
	);
}

#[test]
fn a_subgroup_failure_fails_the_call() {
	boundary(SUBGROUP_G1_MSM_INPUT, 0x0c, 100_000, BOUNDARY_GAS_TEN_WORDS);
}

#[test]
fn one_gas_too_few_fails_the_call() {
	boundary(G1_ADD_INPUT, 0x0b, G1_ADD_GAS - 1, BOUNDARY_GAS_ONE_TOO_FEW);
}

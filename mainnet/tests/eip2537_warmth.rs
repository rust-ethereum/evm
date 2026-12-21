//! The warmth of the EIP-2537 precompiles, and the calls that run none.
//!
//! Under Prague's configuration the seven addresses are warm from the start of
//! each transaction, so the first access to each costs EIP-2929's warm price.
//! Under Cancun's configuration they are cold, and a call to one of them runs
//! no precompile: the account has no code, so the call succeeds with no return
//! data.

mod support;

use support::Route;

/// The input of the EIP's `bls_g1map_` vector: one Fp element.
const MAP_INPUT: &str = "\
	00000000000000000000000000000000156c8a6a2c184569d69a76be144b5cdc5141d2d2ca4fe341f011e25e3969c55a\
	d9e9b9ce2eb833c81a908e5fa4ac5f03";

/// The vector's expected result: a G1 point in 128 bytes.
const MAP_OUTPUT: &str = "\
	00000000000000000000000000000000184bb665c37ff561a89ec2122dd343f20e0f4cbcaec84e3c3052ea81d1834e19\
	2c426074b02ed3dca4e7676ce4ce48ba0000000000000000000000000000000004407b8d35af4dacc809927071fc0405\
	218f1401a6d15af775810e4e460064bcc9468beeba82fdc751be70476c888bf3";

/// The gas that a transaction to the warmth contract uses under Prague: the
/// 21,000 intrinsic cost, the 3-gas `PUSH` of the address, and EIP-2929's
/// `WARM_STORAGE_READ_COST` of 100 for the code size.
///
/// 21,000 + 3 + 100 = 21,103
const WARM_GAS: u64 = 21_103;

/// The gas under Cancun: the same, with `COLD_ACCOUNT_ACCESS_COST` of 2,600
/// instead of 100.
///
/// 21,000 + 3 + 2,600 = 23,603
const COLD_GAS: u64 = 23_603;

/// The gas that the map transaction uses under Cancun, where the call runs no
/// precompile: 21,000 intrinsic, 18 for the pushes and the 64-byte `CODECOPY`
/// (3 + 3 * 2), 6 for the first two memory words, 2,621 for the `CALL`'s seven
/// pushes and its cold account access of 2,600, 18 for memory to the eight
/// words of the return buffer (24 less 6), 2 for `RETURNDATASIZE` and 3 for
/// the `PUSH` of the `RETURN`'s offset.
///
/// 21,000 + 18 + 6 + 2,621 + 18 + 2 + 3 = 23,668
const MAP_GAS_CANCUN: u64 = 23_668;

/// The gas under Prague, where the address is warm and `MAP_FP_TO_G1` runs:
/// the same, with EIP-2929's warm price of 100 for the call instead of 2,600,
/// and the precompile's 5,500.
///
/// 23,668 - 2,500 + 5,500 = 26,668
const MAP_GAS_PRAGUE: u64 = 26_668;

#[test]
fn the_first_access_to_each_bls_precompile_is_warm() {
	for last in 0x0b..=0x11 {
		let run = support::run(
			Route::Mainnet,
			&support::PRAGUE,
			support::warmth_contract(last),
		);

		assert_eq!(run.used_gas(), WARM_GAS, "the first access to {last:#04x}");
	}
}

#[test]
fn the_first_access_to_each_bls_precompile_is_cold_under_cancun() {
	for last in 0x0b..=0x11 {
		let run = support::run(
			Route::Mainnet,
			&support::CANCUN,
			support::warmth_contract(last),
		);

		assert_eq!(run.used_gas(), COLD_GAS, "the first access to {last:#04x}");
	}
}

#[test]
fn the_bls_precompiles_are_warm_from_the_start_of_a_prague_transaction() {
	let run = support::run(Route::Mainnet, &support::PRAGUE, vec![support::STOP]);

	assert_eq!(run.used_gas(), 21_000, "the transaction alone");
	for last in 0x0b..=0x11 {
		assert!(!run.is_cold(last), "{last:#04x} is warm");
	}
}

#[test]
fn the_bls_precompiles_are_cold_under_cancun() {
	let run = support::run(Route::Mainnet, &support::CANCUN, vec![support::STOP]);

	assert_eq!(run.used_gas(), 21_000, "the transaction alone");
	for last in 0x0b..=0x11 {
		assert!(run.is_cold(last), "{last:#04x} is cold");
	}
}

#[test]
fn a_cancun_call_to_the_map_runs_no_precompile() {
	let input = support::hex(MAP_INPUT);
	let run = support::run(
		Route::Mainnet,
		&support::CANCUN,
		support::map_contract(&input),
	);

	if let Err(err) = &run.result {
		panic!("the transaction fails with {err:?}");
	}
	assert!(run.retval().is_empty(), "the call returns no data");
	assert_eq!(run.used_gas(), MAP_GAS_CANCUN, "the gas used");
}

#[test]
fn a_prague_call_to_the_map_runs_the_precompile() {
	let input = support::hex(MAP_INPUT);
	let run = support::run(
		Route::Mainnet,
		&support::PRAGUE,
		support::map_contract(&input),
	);

	if let Err(err) = &run.result {
		panic!("the transaction fails with {err:?}");
	}
	assert_eq!(run.retval(), &support::hex(MAP_OUTPUT)[..], "the output");
	assert_eq!(run.used_gas(), MAP_GAS_PRAGUE, "the gas used");
}

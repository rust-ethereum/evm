//! EIP-2537: the BLS12-381 precompiles at `0x0b` to `0x11`.
//!
//! The encoding is the EIP's:
//!
//! - An Fp element is 64 bytes, big-endian, whose top 16 bytes are zero.
//! - An Fp2 element is `c0 || c1`, two Fp elements.
//! - A G1 point is `x || y` in 128 bytes, and a G2 point is `x || y` in 256 bytes.
//! - All zeros is the identity, on input and on output.
//! - A scalar is a 32-byte big-endian unsigned value: every value is accepted, and one at or
//!   above the group order is reduced modulo it.

use alloc::vec::Vec;

use ark_bls12_381::{Bls12_381, Fq, Fq2, Fr, G1Affine, G1Projective, G2Affine, G2Projective};
use ark_ec::{
	AffineRepr, CurveGroup, VariableBaseMSM,
	hashing::{
		curve_maps::{swu::SWUMap, wb::WBConfig},
		map_to_curve_hasher::MapToCurve,
	},
	pairing::Pairing,
	short_weierstrass::Affine,
};
use ark_ff::{BigInt, Field, One, PrimeField, Zero};
use evm::{
	GasMutState,
	interpreter::{ExitError, ExitException, ExitResult, ExitSucceed},
	uint::{H160, U256},
};

use crate::PurePrecompile;

/// The length of an Fp element.
const FP_LENGTH: usize = 64;
/// The length of an Fp2 element.
const FP2_LENGTH: usize = 2 * FP_LENGTH;
/// The length of a G1 point.
const G1_LENGTH: usize = 2 * FP_LENGTH;
/// The length of a G2 point.
const G2_LENGTH: usize = 2 * FP2_LENGTH;
/// The length of a scalar.
const SCALAR_LENGTH: usize = 32;

/// The gas price of the G1 addition.
const G1_ADD_GAS: u64 = 375;
/// The gas price of one G1 MSM pair before its discount.
const G1_MSM_GAS: u64 = 12_000;
/// The gas price of the G2 addition.
const G2_ADD_GAS: u64 = 600;
/// The gas price of one G2 MSM pair before its discount.
const G2_MSM_GAS: u64 = 22_500;
/// The gas price of one pairing pair.
const PAIRING_GAS: u64 = 32_600;
/// The gas price of the pairing itself, before its pairs.
const PAIRING_BASE_GAS: u64 = 37_700;
/// The gas price of the Fp to G1 map.
const MAP_FP_GAS: u64 = 5_500;
/// The gas price of the Fp2 to G2 map.
const MAP_FP2_GAS: u64 = 23_800;
/// The divisor of a discounted MSM price.
const DISCOUNT_DIVISOR: u64 = 1_000;

/// The EIP's discount for a G1 MSM of `k` points, for `k` from 1 to 128. Above 128 the last
/// entry, 519, stays.
const G1_MSM_DISCOUNTS: [u16; 128] = [
	1000, 949, 848, 797, 764, 750, 738, 728, 719, 712, 705, 698, 692, 687, 682, 677, 673, 669, 665,
	661, 658, 654, 651, 648, 645, 642, 640, 637, 635, 632, 630, 627, 625, 623, 621, 619, 617, 615,
	613, 611, 609, 608, 606, 604, 603, 601, 599, 598, 596, 595, 593, 592, 591, 589, 588, 586, 585,
	584, 582, 581, 580, 579, 577, 576, 575, 574, 573, 572, 570, 569, 568, 567, 566, 565, 564, 563,
	562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 551, 550, 549, 548, 547, 547, 546, 545,
	544, 543, 542, 541, 540, 540, 539, 538, 537, 536, 536, 535, 534, 533, 532, 532, 531, 530, 529,
	528, 528, 527, 526, 525, 525, 524, 523, 522, 522, 521, 520, 520, 519,
];

/// The EIP's discount for a G2 MSM of `k` points, for `k` from 1 to 128. Above 128 the last
/// entry, 524, stays.
const G2_MSM_DISCOUNTS: [u16; 128] = [
	1000, 1000, 923, 884, 855, 832, 812, 796, 782, 770, 759, 749, 740, 732, 724, 717, 711, 704,
	699, 693, 688, 683, 679, 674, 670, 666, 663, 659, 655, 652, 649, 646, 643, 640, 637, 634, 632,
	629, 627, 624, 622, 620, 618, 615, 613, 611, 609, 607, 606, 604, 602, 600, 598, 597, 595, 593,
	592, 590, 589, 587, 586, 584, 583, 582, 580, 579, 578, 576, 575, 574, 573, 571, 570, 569, 568,
	567, 566, 565, 563, 562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 552, 551, 550, 549,
	548, 547, 546, 545, 545, 544, 543, 542, 541, 541, 540, 539, 538, 537, 537, 536, 535, 535, 534,
	533, 532, 532, 531, 530, 530, 529, 528, 528, 527, 526, 526, 525, 524, 524,
];

/// Why an input is malformed. Each kind has a message of its own, as `kzg.rs` does.
#[derive(Debug)]
enum InputError {
	/// The length is not the one that the precompile takes.
	Length,
	/// A field element is not canonical: its top 16 bytes are not zero, or it is not below
	/// the modulus.
	FieldElement,
	/// A point is not on its curve.
	Point,
	/// A point is on its curve but not in the subgroup.
	Subgroup,
}

impl From<InputError> for ExitError {
	fn from(error: InputError) -> Self {
		ExitException::Other(
			match error {
				InputError::Length => "Bls12381InvalidInputLength",
				InputError::FieldElement => "Bls12381InvalidFieldElement",
				InputError::Point => "Bls12381InvalidPoint",
				InputError::Subgroup => "Bls12381SubgroupCheckFailed",
			}
			.into(),
		)
		.into()
	}
}

/// Return the result of an operation, with no output if it failed.
fn finish(result: Result<Vec<u8>, ExitError>) -> (ExitResult, Vec<u8>) {
	match result {
		Ok(output) => (ExitSucceed::Returned.into(), output),
		Err(error) => (error.into(), Vec::new()),
	}
}

fn charge<G: GasMutState>(gasometer: &mut G, gas: u64) -> Result<(), ExitError> {
	gasometer.record_gas(U256::from(gas))
}

/// The price of a G1 or G2 MSM of `k` points, with the EIP's discount and integer division.
fn msm_gas(k: usize, multiplier: u64, discounts: &[u16; 128]) -> Result<u64, ExitError> {
	let discount = u64::from(discounts[(k - 1).min(discounts.len() - 1)]);
	(k as u64)
		.checked_mul(multiplier)
		.and_then(|gas| gas.checked_mul(discount))
		.map(|gas| gas / DISCOUNT_DIVISOR)
		.ok_or_else(|| ExitException::OutOfGas.into())
}

/// The price of a pairing check of `k` pairs.
fn pairing_gas(k: usize) -> Result<u64, ExitError> {
	(k as u64)
		.checked_mul(PAIRING_GAS)
		.and_then(|gas| gas.checked_add(PAIRING_BASE_GAS))
		.ok_or_else(|| ExitException::OutOfGas.into())
}

/// Decode a 64-byte Fp element.
fn read_fp(bytes: &[u8]) -> Result<Fq, InputError> {
	// The top 16 bytes are checked before the rest is decoded, since every value that they
	// make is at or above the modulus.
	if bytes[..16].iter().any(|byte| *byte != 0) {
		return Err(InputError::FieldElement);
	}
	let mut limbs = [0u64; 6];
	for (index, limb) in limbs.iter_mut().enumerate() {
		let end = FP_LENGTH - 8 * index;
		*limb = u64::from_be_bytes(bytes[end - 8..end].try_into().unwrap());
	}
	Fq::from_bigint(BigInt::new(limbs)).ok_or(InputError::FieldElement)
}

/// Decode a 128-byte Fp2 element, `c0 || c1`.
fn read_fp2(bytes: &[u8]) -> Result<Fq2, InputError> {
	Ok(Fq2::new(
		read_fp(&bytes[..FP_LENGTH])?,
		read_fp(&bytes[FP_LENGTH..FP2_LENGTH])?,
	))
}

/// Encode an Fp element into 64 bytes.
fn write_fp(value: &Fq, output: &mut Vec<u8>) {
	output.extend_from_slice(&[0u8; 16]);
	for limb in value.into_bigint().0.iter().rev() {
		output.extend_from_slice(&limb.to_be_bytes());
	}
}

/// Decode a 128-byte G1 point, with the subgroup check if it is asked for.
fn read_g1(bytes: &[u8], subgroup: bool) -> Result<G1Affine, InputError> {
	let x = read_fp(&bytes[..FP_LENGTH])?;
	let y = read_fp(&bytes[FP_LENGTH..G1_LENGTH])?;
	if x.is_zero() && y.is_zero() {
		return Ok(G1Affine::identity());
	}
	let point = G1Affine::new_unchecked(x, y);
	if !point.is_on_curve() {
		return Err(InputError::Point);
	}
	if subgroup && !point.is_in_correct_subgroup_assuming_on_curve() {
		return Err(InputError::Subgroup);
	}
	Ok(point)
}

/// Decode a 256-byte G2 point, with the subgroup check if it is asked for.
fn read_g2(bytes: &[u8], subgroup: bool) -> Result<G2Affine, InputError> {
	let x = read_fp2(&bytes[..FP2_LENGTH])?;
	let y = read_fp2(&bytes[FP2_LENGTH..G2_LENGTH])?;
	if x.is_zero() && y.is_zero() {
		return Ok(G2Affine::identity());
	}
	let point = G2Affine::new_unchecked(x, y);
	if !point.is_on_curve() {
		return Err(InputError::Point);
	}
	if subgroup && !point.is_in_correct_subgroup_assuming_on_curve() {
		return Err(InputError::Subgroup);
	}
	Ok(point)
}

/// Encode a G1 point into 128 bytes; the identity is all zeros.
fn write_g1(point: &G1Affine) -> Vec<u8> {
	let mut output = Vec::with_capacity(G1_LENGTH);
	match point.xy() {
		Some((x, y)) => {
			write_fp(&x, &mut output);
			write_fp(&y, &mut output);
		}
		None => output.resize(G1_LENGTH, 0),
	}
	output
}

/// Encode a G2 point into 256 bytes; the identity is all zeros.
fn write_g2(point: &G2Affine) -> Vec<u8> {
	let mut output = Vec::with_capacity(G2_LENGTH);
	match point.xy() {
		Some((x, y)) => {
			write_fp(&x.c0, &mut output);
			write_fp(&x.c1, &mut output);
			write_fp(&y.c0, &mut output);
			write_fp(&y.c1, &mut output);
		}
		None => output.resize(G2_LENGTH, 0),
	}
	output
}

/// Evaluate a polynomial whose coefficients are in ascending order.
fn evaluate<F: Field>(coefficients: &[F], x: &F) -> F {
	coefficients
		.iter()
		.rev()
		.fold(F::zero(), |sum, coefficient| sum * *x + *coefficient)
}

/// The EIP's map to the curve: RFC 9380's simplified SWU on the isogenous curve, then the
/// isogeny, then the cofactor clearing.
///
/// The field-to-curve document makes an input whose isogeny denominator is zero the identity,
/// and `ark-ec`'s `WBMap` does not: its `IsogenyMap::apply` leaves the denominator uninverted
/// and returns the non-point (0, 0) marked as a point. So the isogeny is evaluated here from
/// the coefficients that `WBConfig::ISOGENY_MAP` exposes.
fn map_to_curve<P: WBConfig>(element: P::BaseField) -> Result<Affine<P>, ExitError> {
	let mapped = SWUMap::<P::IsogenousCurve>::map_to_curve(element)
		.map_err(|_| ExitError::from(InputError::Point))?;
	let Some((x, y)) = mapped.xy() else {
		return Ok(Affine::<P>::identity());
	};
	let map = P::ISOGENY_MAP;
	let (Some(x_denominator), Some(y_denominator)) = (
		evaluate(map.x_map_denominator, &x).inverse(),
		evaluate(map.y_map_denominator, &x).inverse(),
	) else {
		return Ok(Affine::<P>::identity());
	};
	let point = Affine::<P>::new_unchecked(
		evaluate(map.x_map_numerator, &x) * x_denominator,
		y * evaluate(map.y_map_numerator, &x) * y_denominator,
	);
	debug_assert!(
		point.is_on_curve(),
		"the isogeny mapped to a point off the curve"
	);
	Ok(point)
}

pub struct Bls12G1Add;

impl<G: GasMutState> PurePrecompile<G> for Bls12G1Add {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			if input.len() != 2 * G1_LENGTH {
				return Err(InputError::Length.into());
			}
			charge(gasometer, G1_ADD_GAS)?;
			let left = read_g1(&input[..G1_LENGTH], false)?;
			let right = read_g1(&input[G1_LENGTH..], false)?;
			Ok(write_g1(&(left + right).into_affine()))
		})())
	}
}

pub struct Bls12G1Msm;

impl<G: GasMutState> PurePrecompile<G> for Bls12G1Msm {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			const PAIR_LENGTH: usize = G1_LENGTH + SCALAR_LENGTH;
			if input.is_empty() || !input.len().is_multiple_of(PAIR_LENGTH) {
				return Err(InputError::Length.into());
			}
			let k = input.len() / PAIR_LENGTH;
			charge(gasometer, msm_gas(k, G1_MSM_GAS, &G1_MSM_DISCOUNTS)?)?;
			let mut points = Vec::with_capacity(k);
			let mut scalars = Vec::with_capacity(k);
			for pair in input.chunks_exact(PAIR_LENGTH) {
				points.push(read_g1(&pair[..G1_LENGTH], true)?);
				scalars.push(Fr::from_be_bytes_mod_order(&pair[G1_LENGTH..]));
			}
			let result: G1Projective = if k == 1 {
				points[0].mul_bigint(scalars[0].into_bigint())
			} else {
				G1Projective::msm(&points, &scalars).map_err(|_| InputError::Length)?
			};
			Ok(write_g1(&result.into_affine()))
		})())
	}
}

pub struct Bls12G2Add;

impl<G: GasMutState> PurePrecompile<G> for Bls12G2Add {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			if input.len() != 2 * G2_LENGTH {
				return Err(InputError::Length.into());
			}
			charge(gasometer, G2_ADD_GAS)?;
			let left = read_g2(&input[..G2_LENGTH], false)?;
			let right = read_g2(&input[G2_LENGTH..], false)?;
			Ok(write_g2(&(left + right).into_affine()))
		})())
	}
}

pub struct Bls12G2Msm;

impl<G: GasMutState> PurePrecompile<G> for Bls12G2Msm {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			const PAIR_LENGTH: usize = G2_LENGTH + SCALAR_LENGTH;
			if input.is_empty() || !input.len().is_multiple_of(PAIR_LENGTH) {
				return Err(InputError::Length.into());
			}
			let k = input.len() / PAIR_LENGTH;
			charge(gasometer, msm_gas(k, G2_MSM_GAS, &G2_MSM_DISCOUNTS)?)?;
			let mut points = Vec::with_capacity(k);
			let mut scalars = Vec::with_capacity(k);
			for pair in input.chunks_exact(PAIR_LENGTH) {
				points.push(read_g2(&pair[..G2_LENGTH], true)?);
				scalars.push(Fr::from_be_bytes_mod_order(&pair[G2_LENGTH..]));
			}
			let result: G2Projective = if k == 1 {
				points[0].mul_bigint(scalars[0].into_bigint())
			} else {
				G2Projective::msm(&points, &scalars).map_err(|_| InputError::Length)?
			};
			Ok(write_g2(&result.into_affine()))
		})())
	}
}

pub struct Bls12PairingCheck;

impl<G: GasMutState> PurePrecompile<G> for Bls12PairingCheck {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			const PAIR_LENGTH: usize = G1_LENGTH + G2_LENGTH;
			if input.is_empty() || !input.len().is_multiple_of(PAIR_LENGTH) {
				return Err(InputError::Length.into());
			}
			let k = input.len() / PAIR_LENGTH;
			charge(gasometer, pairing_gas(k)?)?;
			let mut g1 = Vec::with_capacity(k);
			let mut g2 = Vec::with_capacity(k);
			for pair in input.chunks_exact(PAIR_LENGTH) {
				g1.push(read_g1(&pair[..G1_LENGTH], true)?);
				g2.push(read_g2(&pair[G1_LENGTH..], true)?);
			}
			let mut output = alloc::vec![0u8; 32];
			if Bls12_381::multi_pairing(g1, g2).0.is_one() {
				output[31] = 1;
			}
			Ok(output)
		})())
	}
}

pub struct Bls12MapFpToG1;

impl<G: GasMutState> PurePrecompile<G> for Bls12MapFpToG1 {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			if input.len() != FP_LENGTH {
				return Err(InputError::Length.into());
			}
			charge(gasometer, MAP_FP_GAS)?;
			let element = read_fp(input)?;
			let point = map_to_curve::<ark_bls12_381::g1::Config>(element)?;
			Ok(write_g1(&point.clear_cofactor()))
		})())
	}
}

pub struct Bls12MapFp2ToG2;

impl<G: GasMutState> PurePrecompile<G> for Bls12MapFp2ToG2 {
	fn execute(&self, input: &[u8], gasometer: &mut G) -> (ExitResult, Vec<u8>) {
		finish((|| {
			if input.len() != FP2_LENGTH {
				return Err(InputError::Length.into());
			}
			charge(gasometer, MAP_FP2_GAS)?;
			let element = read_fp2(input)?;
			let point = map_to_curve::<ark_bls12_381::g2::Config>(element)?;
			Ok(write_g2(&point.clear_cofactor()))
		})())
	}
}

/// Run the EIP-2537 precompile at `address`, if the address is one of them.
pub(crate) fn dispatch<G: GasMutState>(
	address: H160,
	input: &[u8],
	gasometer: &mut G,
) -> Option<(ExitResult, Vec<u8>)> {
	if address[..19] != [0u8; 19] {
		return None;
	}
	Some(match address[19] {
		0x0b => Bls12G1Add.execute(input, gasometer),
		0x0c => Bls12G1Msm.execute(input, gasometer),
		0x0d => Bls12G2Add.execute(input, gasometer),
		0x0e => Bls12G2Msm.execute(input, gasometer),
		0x0f => Bls12PairingCheck.execute(input, gasometer),
		0x10 => Bls12MapFpToG1.execute(input, gasometer),
		0x11 => Bls12MapFp2ToG2.execute(input, gasometer),
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	use evm::interpreter::runtime::GasState;
	use evm::interpreter::uint::U256Ext;

	/// The first of the EIP's eight isogeny kernel values for `MAP_FP_TO_G1`: its isogeny
	/// denominator is zero.
	const G1_KERNEL_VALUE: [u8; FP_LENGTH] = hex_literal::hex!(
		"00000000000000000000000000000000"
		"0b3f3f9519ff3ab349e4ffc214f99998a697b02358fcfe44830e29129f58d6f9154a23fd14dfa660a75d4aaec9b607c3"
	);

	#[test]
	fn the_map_returns_the_identity_for_an_isogeny_kernel_value() {
		let element = read_fp(&G1_KERNEL_VALUE).unwrap();
		let point = map_to_curve::<ark_bls12_381::g1::Config>(element).unwrap();
		// The identity as a point, not the non-point (0, 0) whose encoding is also all zeros.
		assert!(point.is_zero());
		assert_eq!(write_g1(&point.clear_cofactor()), [0u8; G1_LENGTH]);
	}

	#[test]
	fn the_fp_decoder_refuses_a_nonzero_top_byte_and_the_modulus() {
		let mut top_byte = [0u8; FP_LENGTH];
		top_byte[15] = 1;
		assert!(matches!(read_fp(&top_byte), Err(InputError::FieldElement)));
		let modulus = hex_literal::hex!(
			"00000000000000000000000000000000"
			"1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f624"
			"1eabfffeb153ffffb9feffffffffaaab"
		);
		assert!(matches!(read_fp(&modulus), Err(InputError::FieldElement)));
		let mut below_modulus = modulus;
		below_modulus[FP_LENGTH - 1] = 0xaa;
		assert!(read_fp(&below_modulus).is_ok());
	}

	// ---- The EIP's known answers, embedded from its vectors (EIPs commit
	// `1dd2558f`, assets commit `faaa35ff`). ----

	/// `g1 + 0 = g1`: the input.
	const G1_ADD_G1_PLUS_IDENTITY_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `g1 + 0 = g1`: the expected output.
	const G1_ADD_G1_PLUS_IDENTITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
	);

	/// `p1 + 0 = p1`: the input.
	const G1_ADD_P1_PLUS_IDENTITY_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000112b98340eee2777cc3c14163dea3ec97977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca9426"
		"00000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185ca7b8f4ef7088f813270ac3d48868a21"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `p1 + 0 = p1`: the expected output.
	const G1_ADD_P1_PLUS_IDENTITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000112b98340eee2777cc3c14163dea3ec97977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca9426"
		"00000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185ca7b8f4ef7088f813270ac3d48868a21"
	);

	/// `g1 - g1 = 0`: the input.
	const G1_ADD_G1_MINUS_G1_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"00000000000000000000000000000000114d1d6855d545a8aa7d76c8cf2e21f267816aef1db507c96655b9d5caac42364e6f38ba0ecb751bad54dcd6b939c2ca"
	);

	/// `g1 - g1 = 0`: the expected output.
	const G1_ADD_G1_MINUS_G1_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `g1 + g1 = 2 * g1`: the input.
	const G1_ADD_G1_PLUS_G1_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
	);

	/// `g1 + g1 = 2 * g1`: the expected output.
	const G1_ADD_G1_PLUS_G1_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000572cbea904d67468808c8eb50a9450c9721db309128012543902d0ac358a62ae28f75bb8f1c7c42c39a8c5529bf0f4e"
		"00000000000000000000000000000000166a9d8cabc673a322fda673779d8e3822ba3ecb8670e461f73bb9021d5fd76a4c56d9d4cd16bd1bba86881979749d28"
	);

	/// `g1_not_in_correct_subgroup + g1`, which the addition accepts: the input.
	const G1_ADD_NON_SUBGROUP_PLUS_G1_INPUT: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
		"00000000000000000000000000000000193fb7cedb32b2c3adc06ec11a96bc0d661869316f5e4a577a9f7c179593987beb4fb2ee424dbb2f5dd891e228b46c4a"
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
	);

	/// `g1_not_in_correct_subgroup + g1`, which the addition accepts: the expected output.
	const G1_ADD_NON_SUBGROUP_PLUS_G1_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000abe7ae4ae2b092a5cc1779b1f5605d904fa6ec59b0f084907d1f5e4d2663e117a3810e027210a72186159a21271df3e"
		"0000000000000000000000000000000001e1669f00e10205f2e2f1195d65c21022f6a9a6de21f329756309815281a4434b2864d34ebcbc1d7e7cfaaee3feeea2"
	);

	/// `g2 + 0 = g2`: the input.
	const G2_ADD_G2_PLUS_IDENTITY_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `g2 + 0 = g2`: the expected output.
	const G2_ADD_G2_PLUS_IDENTITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `p2 + 0 = p2`: the input.
	const G2_ADD_P2_PLUS_IDENTITY_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000103121a2ceaae586d240843a398967325f8eb5a93e8fea99b62b9f88d8556c80dd726a4b30e84a36eeabaf3592937f27"
		"00000000000000000000000000000000086b990f3da2aeac0a36143b7d7c824428215140db1bb859338764cb58458f081d92664f9053b50b3fbd2e4723121b68"
		"000000000000000000000000000000000f9e7ba9a86a8f7624aa2b42dcc8772e1af4ae115685e60abc2c9b90242167acef3d0be4050bf935eed7c3b6fc7ba77e"
		"000000000000000000000000000000000d22c3652d0dc6f0fc9316e14268477c2049ef772e852108d269d9c38dba1d4802e8dae479818184c08f9a569d878451"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `p2 + 0 = p2`: the expected output.
	const G2_ADD_P2_PLUS_IDENTITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000103121a2ceaae586d240843a398967325f8eb5a93e8fea99b62b9f88d8556c80dd726a4b30e84a36eeabaf3592937f27"
		"00000000000000000000000000000000086b990f3da2aeac0a36143b7d7c824428215140db1bb859338764cb58458f081d92664f9053b50b3fbd2e4723121b68"
		"000000000000000000000000000000000f9e7ba9a86a8f7624aa2b42dcc8772e1af4ae115685e60abc2c9b90242167acef3d0be4050bf935eed7c3b6fc7ba77e"
		"000000000000000000000000000000000d22c3652d0dc6f0fc9316e14268477c2049ef772e852108d269d9c38dba1d4802e8dae479818184c08f9a569d878451"
	);

	/// `g2 - g2 = 0`: the input.
	const G2_ADD_G2_MINUS_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000d1b3cc2c7027888be51d9ef691d77bcb679afda66c73f17f9ee3837a55024f78c71363275a75d75d86bab79f74782aa"
		"0000000000000000000000000000000013fa4d4a0ad8b1ce186ed5061789213d993923066dddaf1040bc3ff59f825c78df74f2d75467e25e0f55f8a00fa030ed"
	);

	/// `g2 - g2 = 0`: the expected output.
	const G2_ADD_G2_MINUS_G2_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `g2 + g2 = 2 * g2`: the input.
	const G2_ADD_G2_PLUS_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `g2 + g2 = 2 * g2`: the expected output.
	const G2_ADD_G2_PLUS_G2_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000001638533957d540a9d2370f17cc7ed5863bc0b995b8825e0ee1ea1e1e4d00dbae81f14b0bf3611b78c952aacab827a053"
		"000000000000000000000000000000000a4edef9c1ed7f729f520e47730a124fd70662a904ba1074728114d1031e1572c6c886f6b57ec72a6178288c47c33577"
		"000000000000000000000000000000000468fb440d82b0630aeb8dca2b5256789a66da69bf91009cbfe6bd221e47aa8ae88dece9764bf3bd999d95d71e4c9899"
		"000000000000000000000000000000000f6d4552fa65dd2638b361543f887136a43253d9c66c411697003f7a13c308f5422e1aa0a59c8967acdefd8b6e36ccf3"
	);

	/// `g2_not_in_correct_subgroup + g2`, which the addition accepts: the input.
	const G2_ADD_NON_SUBGROUP_PLUS_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000197bfd0342bbc8bee2beced2f173e1a87be576379b343e93232d6cef98d84b1d696e5612ff283ce2cfdccb2cfb65fa0c"
		"00000000000000000000000000000000184e811f55e6f9d84d77d2f79102fd7ea7422f4759df5bf7f6331d550245e3f1bcf6a30e3b29110d85e0ca16f9f6ae7a"
		"000000000000000000000000000000000f10e1eb3c1e53d2ad9cf2d398b2dc22c5842fab0a74b174f691a7e914975da3564d835cd7d2982815b8ac57f507348f"
		"000000000000000000000000000000000767d1c453890f1b9110fda82f5815c27281aba3f026ee868e4176a0654feea41a96575e0c4d58a14dbfbcc05b5010b1"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `g2_not_in_correct_subgroup + g2`, which the addition accepts: the expected output.
	const G2_ADD_NON_SUBGROUP_PLUS_G2_EXPECTED: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000011f00077935238fc57086414804303b20fab5880bc29f35ebda22c13dd44e586c8a889fe2ba799082c8458d861ac10cf"
		"0000000000000000000000000000000007318be09b19be000fe5df77f6e664a8286887ad8373005d7f7a203fcc458c28004042780146d3e43fa542d921c69512"
		"000000000000000000000000000000001287eab085d6f8a29f1f1aedb5ad9e8546963f0b11865e05454d86b9720c281db567682a233631f63a2794432a5596ae"
		"0000000000000000000000000000000012ec87cea1bacb75aa97728bcd64b27c7a42dd2319a2e17fe3837a05f85d089c5ebbfb73c1d08b7007e2b59ec9c8e065"
	);

	/// `1 * g1 = g1`: the input.
	const G1_MSM_ONE_TIMES_G1_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"0000000000000000000000000000000000000000000000000000000000000001"
	);

	/// `1 * g1 = g1`: the expected output.
	const G1_MSM_ONE_TIMES_G1_EXPECTED: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
	);

	/// `0 * g1 = 0`: the input.
	const G1_MSM_ZERO_TIMES_G1_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"0000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `0 * g1 = 0`: the expected output.
	const G1_MSM_ZERO_TIMES_G1_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `2 * g1 + 0` of two pairs: the input.
	const G1_MSM_TWO_G1_PLUS_INFINITY_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002"
	);

	/// `2 * g1 + 0` of two pairs: the expected output.
	const G1_MSM_TWO_G1_PLUS_INFINITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000572cbea904d67468808c8eb50a9450c9721db309128012543902d0ac358a62ae28f75bb8f1c7c42c39a8c5529bf0f4e"
		"00000000000000000000000000000000166a9d8cabc673a322fda673779d8e3822ba3ecb8670e461f73bb9021d5fd76a4c56d9d4cd16bd1bba86881979749d28"
	);

	/// `2 * g1 + 2 * p1` of two pairs: the input.
	const G1_MSM_TWO_G1_PLUS_TWO_P1_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000112b98340eee2777cc3c14163dea3ec9"
		"7977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca942600000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbd"
		"ede3781f8998ddf929b4cd7756192185ca7b8f4ef7088f813270ac3d48868a210000000000000000000000000000000000000000000000000000000000000002"
	);

	/// `2 * g1 + 2 * p1` of two pairs: the expected output.
	const G1_MSM_TWO_G1_PLUS_TWO_P1_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000148f92dced907361b4782ab542a75281d4b6f71f65c8abf94a5a9082388c64662d30fd6a01ced724feef3e284752038c"
		"0000000000000000000000000000000015c3634c3b67bc18e19150e12bfd8a1769306ed010f59be645a0823acb5b38f39e8e0d86e59b6353fdafc59ca971b769"
	);

	/// `1 * g2 = g2`: the input.
	const G2_MSM_ONE_TIMES_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"0000000000000000000000000000000000000000000000000000000000000001"
	);

	/// `1 * g2 = g2`: the expected output.
	const G2_MSM_ONE_TIMES_G2_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `0 * g2 = 0`: the input.
	const G2_MSM_ZERO_TIMES_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"0000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `0 * g2 = 0`: the expected output.
	const G2_MSM_ZERO_TIMES_G2_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// The EIP's `bls_g2msm_(2p2+inf)` vector: the input.
	const G2_MSM_TWO_P2_PLUS_INFINITY_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000103121a2ceaae586d240843a398967325f8eb5a93e8fea99b62b9f88d8556c80dd726a4b30e84a36eeabaf3592937f27"
		"00000000000000000000000000000000086b990f3da2aeac0a36143b7d7c824428215140db1bb859338764cb58458f081d92664f9053b50b3fbd2e4723121b68"
		"000000000000000000000000000000000f9e7ba9a86a8f7624aa2b42dcc8772e1af4ae115685e60abc2c9b90242167acef3d0be4050bf935eed7c3b6fc7ba77e"
		"000000000000000000000000000000000d22c3652d0dc6f0fc9316e14268477c2049ef772e852108d269d9c38dba1d4802e8dae479818184c08f9a569d878451"
		"00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002"
	);

	/// The EIP's `bls_g2msm_(2p2+inf)` vector: the expected output.
	const G2_MSM_TWO_P2_PLUS_INFINITY_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000b76fcbb604082a4f2d19858a7befd6053fa181c5119a612dfec83832537f644e02454f2b70d40985ebb08042d1620d4"
		"0000000000000000000000000000000019a4a02c0ae51365d964c73be7babb719db1c69e0ddbf9a8a335b5bed3b0a4b070d2d5df01d2da4a3f1e56aae2ec106d"
		"000000000000000000000000000000000d18322f821ac72d3ca92f92b000483cf5b7d9e5d06873a44071c4e7e81efd904f210208fe0b9b4824f01c65bc7e6208"
		"0000000000000000000000000000000004e563d53609a2d1e216aaaee5fbc14ef460160db8d1fdc5e1bd4e8b54cd2f39abf6f925969fa405efb9e700b01c7085"
	);

	/// `e(0, 0) = 1`: the input.
	const PAIRING_IDENTITY_IDENTITY_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
	);

	/// `e(0, 0) = 1`: the expected output.
	const PAIRING_IDENTITY_IDENTITY_EXPECTED: &[u8] =
		&hex_literal::hex!("0000000000000000000000000000000000000000000000000000000000000001");

	/// `e(0, g2) = 1`: the input.
	const PAIRING_IDENTITY_G2_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `e(0, g2) = 1`: the expected output.
	const PAIRING_IDENTITY_G2_EXPECTED: &[u8] =
		&hex_literal::hex!("0000000000000000000000000000000000000000000000000000000000000001");

	/// `e(p1, p2) != 1`: the input.
	const PAIRING_NON_DEGENERATE_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
	);

	/// `e(p1, p2) != 1`: the expected output.
	const PAIRING_NON_DEGENERATE_EXPECTED: &[u8] =
		&hex_literal::hex!("0000000000000000000000000000000000000000000000000000000000000000");

	/// `e(g1, g2) * e(g1, -g2) = 1`: the input.
	const PAIRING_G1_G2_TIMES_G1_MINUS_G2_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
		"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
		"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
		"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
		"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
		"000000000000000000000000000000000d1b3cc2c7027888be51d9ef691d77bcb679afda66c73f17f9ee3837a55024f78c71363275a75d75d86bab79f74782aa"
		"0000000000000000000000000000000013fa4d4a0ad8b1ce186ed5061789213d993923066dddaf1040bc3ff59f825c78df74f2d75467e25e0f55f8a00fa030ed"
	);

	/// `e(g1, g2) * e(g1, -g2) = 1`: the expected output.
	const PAIRING_G1_G2_TIMES_G1_MINUS_G2_EXPECTED: &[u8] =
		&hex_literal::hex!("0000000000000000000000000000000000000000000000000000000000000001");

	/// the EIP's map vector `bls_g1map_`: the input.
	const MAP_FP_TO_G1_0_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000156c8a6a2c184569d69a76be144b5cdc5141d2d2ca4fe341f011e25e3969c55ad9e9b9ce2eb833c81a908e5fa4ac5f03"
	);

	/// the EIP's map vector `bls_g1map_`: the expected output.
	const MAP_FP_TO_G1_0_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000184bb665c37ff561a89ec2122dd343f20e0f4cbcaec84e3c3052ea81d1834e192c426074b02ed3dca4e7676ce4ce48ba"
		"0000000000000000000000000000000004407b8d35af4dacc809927071fc0405218f1401a6d15af775810e4e460064bcc9468beeba82fdc751be70476c888bf3"
	);

	/// the EIP's map vector `bls_g1map_616263`: the input.
	const MAP_FP_TO_G1_1_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000147e1ed29f06e4c5079b9d14fc89d2820d32419b990c1c7bb7dbea2a36a045124b31ffbde7c99329c05c559af1c6cc82"
	);

	/// the EIP's map vector `bls_g1map_616263`: the expected output.
	const MAP_FP_TO_G1_1_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000009769f3ab59bfd551d53a5f846b9984c59b97d6842b20a2c565baa167945e3d026a3755b6345df8ec7e6acb6868ae6d"
		"000000000000000000000000000000001532c00cf61aa3d0ce3e5aa20c3b531a2abd2c770a790a2613818303c6b830ffc0ecf6c357af3317b9575c567f11cd2c"
	);

	/// the EIP's map vector `bls_g1map_6162636465663031`: the input.
	const MAP_FP_TO_G1_2_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000004090815ad598a06897dd89bcda860f25837d54e897298ce31e6947378134d3761dc59a572154963e8c954919ecfa82d"
	);

	/// the EIP's map vector `bls_g1map_6162636465663031`: the expected output.
	const MAP_FP_TO_G1_2_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000001974dbb8e6b5d20b84df7e625e2fbfecb2cdb5f77d5eae5fb2955e5ce7313cae8364bc2fff520a6c25619739c6bdcb6a"
		"0000000000000000000000000000000015f9897e11c6441eaa676de141c8d83c37aab8667173cbe1dfd6de74d11861b961dccebcd9d289ac633455dfcc7013a3"
	);

	/// the EIP's map vector `bls_g1map_713132385f717171`: the input.
	const MAP_FP_TO_G1_3_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000008dccd088ca55b8bfbc96fb50bb25c592faa867a8bb78d4e94a8cc2c92306190244532e91feba2b7fed977e3c3bb5a1f"
	);

	/// the EIP's map vector `bls_g1map_713132385f717171`: the expected output.
	const MAP_FP_TO_G1_3_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000a7a047c4a8397b3446450642c2ac64d7239b61872c9ae7a59707a8f4f950f101e766afe58223b3bff3a19a7f754027c"
		"000000000000000000000000000000001383aebba1e4327ccff7cf9912bda0dbc77de048b71ef8c8a81111d71dc33c5e3aa6edee9cf6f5fe525d50cc50b77cc9"
	);

	/// the EIP's map vector `bls_g1map_613531325f616161`: the input.
	const MAP_FP_TO_G1_4_INPUT: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000dd824886d2123a96447f6c56e3a3fa992fbfefdba17b6673f9f630ff19e4d326529db37e1c1be43f905bf9202e0278d"
	);

	/// the EIP's map vector `bls_g1map_613531325f616161`: the expected output.
	const MAP_FP_TO_G1_4_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000e7a16a975904f131682edbb03d9560d3e48214c9986bd50417a77108d13dc957500edf96462a3d01e62dc6cd468ef11"
		"000000000000000000000000000000000ae89e677711d05c30a48d6d75e76ca9fb70fe06c6dd6ff988683d89ccde29ac7d46c53bb97a59b1901abf1db66052db"
	);

	/// the EIP's map vector `bls_g2map_`: the input.
	const MAP_FP2_TO_G2_0_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000007355d25caf6e7f2f0cb2812ca0e513bd026ed09dda65b177500fa31714e09ea0ded3a078b526bed3307f804d4b93b04"
		"0000000000000000000000000000000002829ce3c021339ccb5caf3e187f6370e1e2a311dec9b75363117063ab2015603ff52c3d3b98f19c2f65575e99e8b78c"
	);

	/// the EIP's map vector `bls_g2map_`: the expected output.
	const MAP_FP2_TO_G2_0_EXPECTED: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000000e7f4568a82b4b7dc1f14c6aaa055edf51502319c723c4dc2688c7fe5944c213f510328082396515734b6612c4e7bb7"
		"00000000000000000000000000000000126b855e9e69b1f691f816e48ac6977664d24d99f8724868a184186469ddfd4617367e94527d4b74fc86413483afb35b"
		"000000000000000000000000000000000caead0fd7b6176c01436833c79d305c78be307da5f6af6c133c47311def6ff1e0babf57a0fb5539fce7ee12407b0a42"
		"000000000000000000000000000000001498aadcf7ae2b345243e281ae076df6de84455d766ab6fcdaad71fab60abb2e8b980a440043cd305db09d283c895e3d"
	);

	/// the EIP's map vector `bls_g2map_616263`: the input.
	const MAP_FP2_TO_G2_1_INPUT: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000138879a9559e24cecee8697b8b4ad32cced053138ab913b99872772dc753a2967ed50aabc907937aefb2439ba06cc50c"
		"000000000000000000000000000000000a1ae7999ea9bab1dcc9ef8887a6cb6e8f1e22566015428d220b7eec90ffa70ad1f624018a9ad11e78d588bd3617f9f2"
	);

	/// the EIP's map vector `bls_g2map_616263`: the expected output.
	const MAP_FP2_TO_G2_1_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000108ed59fd9fae381abfd1d6bce2fd2fa220990f0f837fa30e0f27914ed6e1454db0d1ee957b219f61da6ff8be0d6441f"
		"000000000000000000000000000000000296238ea82c6d4adb3c838ee3cb2346049c90b96d602d7bb1b469b905c9228be25c627bffee872def773d5b2a2eb57d"
		"00000000000000000000000000000000033f90f6057aadacae7963b0a0b379dd46750c1c94a6357c99b65f63b79e321ff50fe3053330911c56b6ceea08fee656"
		"00000000000000000000000000000000153606c417e59fb331b7ae6bce4fbf7c5190c33ce9402b5ebe2b70e44fca614f3f1382a3625ed5493843d0b0a652fc3f"
	);

	/// the EIP's map vector `bls_g2map_6162636465663031`: the input.
	const MAP_FP2_TO_G2_2_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000018c16fe362b7dbdfa102e42bdfd3e2f4e6191d479437a59db4eb716986bf08ee1f42634db66bde97d6c16bbfd342b3b8"
		"000000000000000000000000000000000e37812ce1b146d998d5f92bdd5ada2a31bfd63dfe18311aa91637b5f279dd045763166aa1615e46a50d8d8f475f184e"
	);

	/// the EIP's map vector `bls_g2map_6162636465663031`: the expected output.
	const MAP_FP2_TO_G2_2_EXPECTED: &[u8] = &hex_literal::hex!(
		"00000000000000000000000000000000038af300ef34c7759a6caaa4e69363cafeed218a1f207e93b2c70d91a1263d375d6730bd6b6509dcac3ba5b567e85bf3"
		"000000000000000000000000000000000da75be60fb6aa0e9e3143e40c42796edf15685cafe0279afd2a67c3dff1c82341f17effd402e4f1af240ea90f4b659b"
		"0000000000000000000000000000000019b148cbdf163cf0894f29660d2e7bfb2b68e37d54cc83fd4e6e62c020eaa48709302ef8e746736c0e19342cc1ce3df4"
		"000000000000000000000000000000000492f4fed741b073e5a82580f7c663f9b79e036b70ab3e51162359cec4e77c78086fe879b65ca7a47d34374c8315ac5e"
	);

	/// the EIP's map vector `bls_g2map_713132385f717171`: the input.
	const MAP_FP2_TO_G2_3_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000008d4a0997b9d52fecf99427abb721f0fa779479963315fe21c6445250de7183e3f63bfdf86570da8929489e421d4ee95"
		"0000000000000000000000000000000016cb4ccad91ec95aab070f22043916cd6a59c4ca94097f7f510043d48515526dc8eaaea27e586f09151ae613688d5a89"
	);

	/// the EIP's map vector `bls_g2map_713132385f717171`: the expected output.
	const MAP_FP2_TO_G2_3_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000c5ae723be00e6c3f0efe184fdc0702b64588fe77dda152ab13099a3bacd3876767fa7bbad6d6fd90b3642e902b208f9"
		"0000000000000000000000000000000012c8c05c1d5fc7bfa847f4d7d81e294e66b9a78bc9953990c358945e1f042eedafce608b67fdd3ab0cb2e6e263b9b1ad"
		"0000000000000000000000000000000004e77ddb3ede41b5ec4396b7421dd916efc68a358a0d7425bddd253547f2fb4830522358491827265dfc5bcc1928a569"
		"0000000000000000000000000000000011c624c56dbe154d759d021eec60fab3d8b852395a89de497e48504366feedd4662d023af447d66926a28076813dd646"
	);

	/// the EIP's map vector `bls_g2map_613531325f616161`: the input.
	const MAP_FP2_TO_G2_4_INPUT: &[u8] = &hex_literal::hex!(
		"0000000000000000000000000000000003f80ce4ff0ca2f576d797a3660e3f65b274285c054feccc3215c879e2c0589d376e83ede13f93c32f05da0f68fd6a10"
		"00000000000000000000000000000000006488a837c5413746d868d1efb7232724da10eca410b07d8b505b9363bdccf0a1fc0029bad07d65b15ccfe6dd25e20d"
	);

	/// the EIP's map vector `bls_g2map_613531325f616161`: the expected output.
	const MAP_FP2_TO_G2_4_EXPECTED: &[u8] = &hex_literal::hex!(
		"000000000000000000000000000000000ea4e7c33d43e17cc516a72f76437c4bf81d8f4eac69ac355d3bf9b71b8138d55dc10fd458be115afa798b55dac34be1"
		"000000000000000000000000000000001565c2f625032d232f13121d3cfb476f45275c303a037faa255f9da62000c2c864ea881e2bcddd111edc4a3c0da3e88d"
		"00000000000000000000000000000000043b6f5fe4e52c839148dc66f2b3751e69a0f6ebb3d056d6465d50d4108543ecd956e10fa1640dfd9bc0030cc2558d28"
		"000000000000000000000000000000000f8991d2a1ad662e7b6f58ab787947f1fa607fce12dde171bc17903b012091b657e15333e11701edcf5b63ba2a561247"
	);

	// ---- The eight isogeny kernel values of `MAP_FP_TO_G1`, from the Prague
	// fixtures `bls12_map_fp_to_g1/isogeny_kernel_values.json` at `tests@v21.0.3`.
	// Each has a zero isogeny denominator, and the map returns the identity.

	const ISOGENY_KERNEL_VALUES: [[u8; FP_LENGTH]; 8] = [
		hex_literal::hex!(
			"000000000000000000000000000000000b3f3f9519ff3ab349e4ffc214f99998a697b02358fcfe44830e29129f58d6f9154a23fd14dfa660a75d4aaec9b607c3"
		),
		hex_literal::hex!(
			"000000000000000000000000000000000598c1367bbd9d3b73dfefb263a117bcdbcb4c7a282897d4a20589ad2ea80da73b23a465e2c291e7ef0fde593438f513"
		),
		hex_literal::hex!(
			"00000000000000000000000000000000068951d10be6961019aa800a51cf48b707fc9e40700510406be9242d0c8dd866afdec0d66f9dc2cf1dc944702ec161bb"
		),
		hex_literal::hex!(
			"000000000000000000000000000000000a2605e5991fcf3e63728a7a1468d79bacaa5f23f3816aadcd38efdd330c6d4f5bbf450f92156e0e23e16e3252bcd042"
		),
		hex_literal::hex!(
			"000000000000000000000000000000000ec1d2551f80abe70136a7f42e52133ebddf9b619a88147ae422a98e57581f2b0961dc019c74599f12a1b5513649a2e8"
		),
		hex_literal::hex!(
			"00000000000000000000000000000000146850b3bdc2495ed73bb803dfaa951a88abff0acb5c7aeac52b48f3c808e87ce3885b98ce916e17caef21a6cbc6b598"
		),
		hex_literal::hex!(
			"000000000000000000000000000000001377c0192d99508a317127abf17c64205c7aad448380027efb47ae73ea231dbd6ecd3f2841b63d309c35bb8fd13e48f0"
		),
		hex_literal::hex!(
			"000000000000000000000000000000000fdb0c04a060175be7a91d3c2ee2d53bb7ccec610003a81199f7e2c3c3a488d4c2ecbaef1f3e91f1961d91cdad42da69"
		),
	];

	// ---- The EIP's discount tables, whole, as its "Gas schedule" section lists
	// them. The second column of each pair is the discount for that `k`. ----

	const EIP_G1_MSM_DISCOUNTS: [u16; 128] = [
		1000, 949, 848, 797, 764, 750, 738, 728, 719, 712, 705, 698, 692, 687, 682, 677, 673, 669,
		665, 661, 658, 654, 651, 648, 645, 642, 640, 637, 635, 632, 630, 627, 625, 623, 621, 619,
		617, 615, 613, 611, 609, 608, 606, 604, 603, 601, 599, 598, 596, 595, 593, 592, 591, 589,
		588, 586, 585, 584, 582, 581, 580, 579, 577, 576, 575, 574, 573, 572, 570, 569, 568, 567,
		566, 565, 564, 563, 562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552, 551, 550, 549,
		548, 547, 547, 546, 545, 544, 543, 542, 541, 540, 540, 539, 538, 537, 536, 536, 535, 534,
		533, 532, 532, 531, 530, 529, 528, 528, 527, 526, 525, 525, 524, 523, 522, 522, 521, 520,
		520, 519,
	];

	const EIP_G2_MSM_DISCOUNTS: [u16; 128] = [
		1000, 1000, 923, 884, 855, 832, 812, 796, 782, 770, 759, 749, 740, 732, 724, 717, 711, 704,
		699, 693, 688, 683, 679, 674, 670, 666, 663, 659, 655, 652, 649, 646, 643, 640, 637, 634,
		632, 629, 627, 624, 622, 620, 618, 615, 613, 611, 609, 607, 606, 604, 602, 600, 598, 597,
		595, 593, 592, 590, 589, 587, 586, 584, 583, 582, 580, 579, 578, 576, 575, 574, 573, 571,
		570, 569, 568, 567, 566, 565, 563, 562, 561, 560, 559, 558, 557, 556, 555, 554, 553, 552,
		552, 551, 550, 549, 548, 547, 546, 545, 545, 544, 543, 542, 541, 541, 540, 539, 538, 537,
		537, 536, 535, 535, 534, 533, 532, 532, 531, 530, 530, 529, 528, 528, 527, 526, 526, 525,
		524, 524,
	];

	/// A gasometer that holds a fixed budget and refuses what it cannot pay.
	struct TestGas {
		gas: U256,
	}

	impl GasState for TestGas {
		fn gas(&self) -> U256 {
			self.gas
		}
	}

	impl GasMutState for TestGas {
		fn record_gas(&mut self, gas: U256) -> Result<(), ExitError> {
			if self.gas < gas {
				return Err(ExitException::OutOfGas.into());
			}
			self.gas -= gas;
			Ok(())
		}
	}

	/// Run a precompile with `gas` and report its result, its output and what is left.
	fn run<P: PurePrecompile<TestGas>>(
		precompile: &P,
		input: &[u8],
		gas: u64,
	) -> (ExitResult, Vec<u8>, u64) {
		let mut gasometer = TestGas {
			gas: U256::from(gas),
		};
		let (result, output) = precompile.execute(input, &mut gasometer);
		(result, output, gasometer.gas.to_u64())
	}

	/// Run a precompile that must succeed and charge exactly `gas`.
	fn ok<P: PurePrecompile<TestGas>>(precompile: &P, input: &[u8], gas: u64) -> Vec<u8> {
		let (result, output, left) = run(precompile, input, gas);
		assert_eq!(result, Ok(ExitSucceed::Returned));
		assert_eq!(left, 0, "the precompile must charge its exact price");
		output
	}

	/// Run a precompile that must fail with `message`, and return no output.
	fn fails<P: PurePrecompile<TestGas>>(precompile: &P, input: &[u8], message: &'static str) {
		let (result, output, _) = run(precompile, input, 100_000_000);
		assert_eq!(
			result,
			Err(ExitError::Exception(ExitException::Other(message.into())))
		);
		assert!(output.is_empty(), "a failed call returns no output");
	}

	/// Run a precompile whose price `gas` is one too little, and require `OutOfGas`.
	fn out_of_gas<P: PurePrecompile<TestGas>>(precompile: &P, input: &[u8], gas: u64) {
		let (result, output, left) = run(precompile, input, gas);
		assert_eq!(result, Err(ExitError::Exception(ExitException::OutOfGas)));
		assert!(output.is_empty(), "a failed call returns no output");
		assert_eq!(left, gas, "an out-of-gas charge must take nothing");
	}

	/// Return `input` repeated `k` times.
	fn repeat(input: &[u8], k: usize) -> Vec<u8> {
		let mut output = Vec::with_capacity(input.len() * k);
		for _ in 0..k {
			output.extend_from_slice(input);
		}
		output
	}

	/// Return an input of `k` G1 MSM pairs of `point` and `scalar`.
	fn g1_msm_input(point: &[u8], scalar: &[u8], k: usize) -> Vec<u8> {
		let mut pair = point.to_vec();
		pair.extend_from_slice(scalar);
		repeat(&pair, k)
	}

	/// Return an input of `k` G2 MSM pairs of `point` and `scalar`.
	fn g2_msm_input(point: &[u8], scalar: &[u8], k: usize) -> Vec<u8> {
		let mut pair = point.to_vec();
		pair.extend_from_slice(scalar);
		repeat(&pair, k)
	}

	/// Return an input of `k` pairing pairs of `g1` and `g2`.
	fn pairing_input(g1: &[u8], g2: &[u8], k: usize) -> Vec<u8> {
		let mut pair = g1.to_vec();
		pair.extend_from_slice(g2);
		repeat(&pair, k)
	}

	/// Return `bytes` at length `length`, truncating it or padding it with zeros.
	fn at_length(bytes: &[u8], length: usize) -> Vec<u8> {
		let mut output = bytes.to_vec();
		output.resize(length, 0);
		output
	}

	/// Return `bytes` with the byte at `index` changed by one, which takes the point there off
	/// its curve.
	fn off_curve(bytes: &[u8], index: usize) -> Vec<u8> {
		let mut output = bytes.to_vec();
		output[index] ^= 1;
		output
	}

	/// The EIP's price for a G1 MSM of `k` points.
	fn g1_price(k: u64) -> u64 {
		k * 12_000 * u64::from(EIP_G1_MSM_DISCOUNTS[(k as usize - 1).min(127)]) / 1_000
	}

	/// The EIP's price for a G2 MSM of `k` points.
	fn g2_price(k: u64) -> u64 {
		k * 22_500 * u64::from(EIP_G2_MSM_DISCOUNTS[(k as usize - 1).min(127)]) / 1_000
	}

	/// The EIP's price for a pairing check of `k` pairs.
	fn pairing_price(k: u64) -> u64 {
		32_600 * k + 37_700
	}

	/// The base field modulus `p`.
	const MODULUS: [u8; FP_LENGTH] = hex_literal::hex!(
		"000000000000000000000000000000001a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab"
	);

	/// The main subgroup order `q`.
	const GROUP_ORDER: [u8; SCALAR_LENGTH] =
		hex_literal::hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");

	/// The scalar one, big-endian.
	const SCALAR_ONE: [u8; SCALAR_LENGTH] =
		hex_literal::hex!("0000000000000000000000000000000000000000000000000000000000000001");

	/// The messages of the four kinds of malformed input.
	const LENGTH: &str = "Bls12381InvalidInputLength";
	const FIELD: &str = "Bls12381InvalidFieldElement";
	const POINT: &str = "Bls12381InvalidPoint";
	const SUBGROUP: &str = "Bls12381SubgroupCheckFailed";

	#[test]
	fn the_g1_addition_matches_the_eips_vectors() {
		for (input, expected) in [
			(
				G1_ADD_G1_PLUS_IDENTITY_INPUT,
				G1_ADD_G1_PLUS_IDENTITY_EXPECTED,
			),
			(
				G1_ADD_P1_PLUS_IDENTITY_INPUT,
				G1_ADD_P1_PLUS_IDENTITY_EXPECTED,
			),
			(G1_ADD_G1_MINUS_G1_INPUT, G1_ADD_G1_MINUS_G1_EXPECTED),
			(G1_ADD_G1_PLUS_G1_INPUT, G1_ADD_G1_PLUS_G1_EXPECTED),
		] {
			assert_eq!(ok(&Bls12G1Add, input, 375), expected);
		}
	}

	#[test]
	fn the_g2_addition_matches_the_eips_vectors() {
		for (input, expected) in [
			(
				G2_ADD_G2_PLUS_IDENTITY_INPUT,
				G2_ADD_G2_PLUS_IDENTITY_EXPECTED,
			),
			(
				G2_ADD_P2_PLUS_IDENTITY_INPUT,
				G2_ADD_P2_PLUS_IDENTITY_EXPECTED,
			),
			(G2_ADD_G2_MINUS_G2_INPUT, G2_ADD_G2_MINUS_G2_EXPECTED),
			(G2_ADD_G2_PLUS_G2_INPUT, G2_ADD_G2_PLUS_G2_EXPECTED),
		] {
			assert_eq!(ok(&Bls12G2Add, input, 600), expected);
		}
	}

	#[test]
	fn the_g1_msm_matches_the_eips_vectors() {
		for (input, expected) in [
			(G1_MSM_ONE_TIMES_G1_INPUT, G1_MSM_ONE_TIMES_G1_EXPECTED),
			(G1_MSM_ZERO_TIMES_G1_INPUT, G1_MSM_ZERO_TIMES_G1_EXPECTED),
			(
				G1_MSM_TWO_G1_PLUS_INFINITY_INPUT,
				G1_MSM_TWO_G1_PLUS_INFINITY_EXPECTED,
			),
			(
				G1_MSM_TWO_G1_PLUS_TWO_P1_INPUT,
				G1_MSM_TWO_G1_PLUS_TWO_P1_EXPECTED,
			),
		] {
			let k = (input.len() / (G1_LENGTH + SCALAR_LENGTH)) as u64;
			assert_eq!(ok(&Bls12G1Msm, input, g1_price(k)), expected);
		}
	}

	#[test]
	fn the_g2_msm_matches_the_eips_vectors() {
		for (input, expected) in [
			(G2_MSM_ONE_TIMES_G2_INPUT, G2_MSM_ONE_TIMES_G2_EXPECTED),
			(G2_MSM_ZERO_TIMES_G2_INPUT, G2_MSM_ZERO_TIMES_G2_EXPECTED),
			(
				G2_MSM_TWO_P2_PLUS_INFINITY_INPUT,
				G2_MSM_TWO_P2_PLUS_INFINITY_EXPECTED,
			),
		] {
			let k = (input.len() / (G2_LENGTH + SCALAR_LENGTH)) as u64;
			assert_eq!(ok(&Bls12G2Msm, input, g2_price(k)), expected);
		}
	}

	#[test]
	fn the_pairing_check_matches_the_eips_vectors() {
		for (input, expected) in [
			(
				PAIRING_IDENTITY_IDENTITY_INPUT,
				PAIRING_IDENTITY_IDENTITY_EXPECTED,
			),
			(PAIRING_IDENTITY_G2_INPUT, PAIRING_IDENTITY_G2_EXPECTED),
			(
				PAIRING_NON_DEGENERATE_INPUT,
				PAIRING_NON_DEGENERATE_EXPECTED,
			),
			(
				PAIRING_G1_G2_TIMES_G1_MINUS_G2_INPUT,
				PAIRING_G1_G2_TIMES_G1_MINUS_G2_EXPECTED,
			),
		] {
			let k = (input.len() / (G1_LENGTH + G2_LENGTH)) as u64;
			assert_eq!(ok(&Bls12PairingCheck, input, pairing_price(k)), expected);
		}
	}

	#[test]
	fn the_fp_to_g1_map_matches_the_eips_vectors() {
		for (input, expected) in [
			(MAP_FP_TO_G1_0_INPUT, MAP_FP_TO_G1_0_EXPECTED),
			(MAP_FP_TO_G1_1_INPUT, MAP_FP_TO_G1_1_EXPECTED),
			(MAP_FP_TO_G1_2_INPUT, MAP_FP_TO_G1_2_EXPECTED),
			(MAP_FP_TO_G1_3_INPUT, MAP_FP_TO_G1_3_EXPECTED),
			(MAP_FP_TO_G1_4_INPUT, MAP_FP_TO_G1_4_EXPECTED),
		] {
			assert_eq!(ok(&Bls12MapFpToG1, input, 5_500), expected);
		}
	}

	#[test]
	fn the_fp2_to_g2_map_matches_the_eips_vectors() {
		for (input, expected) in [
			(MAP_FP2_TO_G2_0_INPUT, MAP_FP2_TO_G2_0_EXPECTED),
			(MAP_FP2_TO_G2_1_INPUT, MAP_FP2_TO_G2_1_EXPECTED),
			(MAP_FP2_TO_G2_2_INPUT, MAP_FP2_TO_G2_2_EXPECTED),
			(MAP_FP2_TO_G2_3_INPUT, MAP_FP2_TO_G2_3_EXPECTED),
			(MAP_FP2_TO_G2_4_INPUT, MAP_FP2_TO_G2_4_EXPECTED),
		] {
			assert_eq!(ok(&Bls12MapFp2ToG2, input, 23_800), expected);
		}
	}

	/// The address of the precompile at `last`, the low byte of the seven.
	fn address(last: u8) -> H160 {
		let mut bytes = [0u8; 20];
		bytes[19] = last;
		H160::from(bytes)
	}

	/// Run the precompile that `dispatch` finds at `last`, with exactly `gas`.
	fn dispatches(last: u8, input: &[u8], gas: u64) -> Vec<u8> {
		let mut gasometer = TestGas {
			gas: U256::from(gas),
		};
		let (result, output) = dispatch(address(last), input, &mut gasometer)
			.expect("each of the seven addresses is a precompile");
		assert_eq!(result, Ok(ExitSucceed::Returned));
		assert_eq!(
			gasometer.gas.to_u64(),
			0,
			"the precompile must charge its exact price"
		);
		output
	}

	#[test]
	fn every_precompile_dispatches_from_its_address() {
		assert_eq!(
			dispatches(0x0b, G1_ADD_G1_PLUS_G1_INPUT, 375),
			G1_ADD_G1_PLUS_G1_EXPECTED
		);
		assert_eq!(
			dispatches(0x0c, G1_MSM_TWO_G1_PLUS_INFINITY_INPUT, g1_price(2)),
			G1_MSM_TWO_G1_PLUS_INFINITY_EXPECTED
		);
		assert_eq!(
			dispatches(0x0d, G2_ADD_G2_PLUS_G2_INPUT, 600),
			G2_ADD_G2_PLUS_G2_EXPECTED
		);
		assert_eq!(
			dispatches(0x0e, G2_MSM_TWO_P2_PLUS_INFINITY_INPUT, g2_price(2)),
			G2_MSM_TWO_P2_PLUS_INFINITY_EXPECTED
		);
		assert_eq!(
			dispatches(
				0x0f,
				PAIRING_G1_G2_TIMES_G1_MINUS_G2_INPUT,
				pairing_price(2)
			),
			PAIRING_G1_G2_TIMES_G1_MINUS_G2_EXPECTED
		);
		assert_eq!(
			dispatches(0x10, MAP_FP_TO_G1_2_INPUT, 5_500),
			MAP_FP_TO_G1_2_EXPECTED
		);
		assert_eq!(
			dispatches(0x11, MAP_FP2_TO_G2_2_INPUT, 23_800),
			MAP_FP2_TO_G2_2_EXPECTED
		);
		let mut gasometer = TestGas {
			gas: U256::from(u64::MAX),
		};
		assert!(dispatch(address(0x12), &[], &mut gasometer).is_none());
	}

	#[test]
	fn the_fp2_decoder_checks_both_coefficients() {
		let mut modulus_c0 = [0u8; FP2_LENGTH];
		modulus_c0[..FP_LENGTH].copy_from_slice(&MODULUS);
		assert!(matches!(
			read_fp2(&modulus_c0),
			Err(InputError::FieldElement)
		));
		let mut modulus_c1 = [0u8; FP2_LENGTH];
		modulus_c1[FP_LENGTH..].copy_from_slice(&MODULUS);
		assert!(matches!(
			read_fp2(&modulus_c1),
			Err(InputError::FieldElement)
		));
		let mut top_c0 = [0u8; FP2_LENGTH];
		top_c0[0] = 1;
		assert!(matches!(read_fp2(&top_c0), Err(InputError::FieldElement)));
		let mut top_c1 = [0u8; FP2_LENGTH];
		top_c1[FP_LENGTH] = 1;
		assert!(matches!(read_fp2(&top_c1), Err(InputError::FieldElement)));
		fails(&Bls12MapFp2ToG2, &modulus_c1, FIELD);
		fails(&Bls12MapFp2ToG2, &top_c1, FIELD);
		let mut below_modulus = MODULUS;
		below_modulus[FP_LENGTH - 1] = 0xaa;
		let decoded = read_fp(&below_modulus).unwrap();
		let mut both = [0u8; FP2_LENGTH];
		both[..FP_LENGTH].copy_from_slice(&below_modulus);
		both[FP_LENGTH..].copy_from_slice(&below_modulus);
		assert_eq!(read_fp2(&both).unwrap(), Fq2::new(decoded, decoded));
	}

	#[test]
	fn a_point_off_its_curve_is_refused_by_the_five_precompiles_that_take_points() {
		fails(
			&Bls12G1Add,
			&off_curve(G1_ADD_G1_PLUS_IDENTITY_INPUT, G1_LENGTH - 1),
			POINT,
		);
		fails(
			&Bls12G1Msm,
			&off_curve(G1_MSM_ONE_TIMES_G1_INPUT, G1_LENGTH - 1),
			POINT,
		);
		fails(
			&Bls12G2Add,
			&off_curve(G2_ADD_G2_PLUS_IDENTITY_INPUT, G2_LENGTH - 1),
			POINT,
		);
		fails(
			&Bls12G2Msm,
			&off_curve(G2_MSM_ONE_TIMES_G2_INPUT, G2_LENGTH - 1),
			POINT,
		);
		fails(
			&Bls12PairingCheck,
			&off_curve(PAIRING_NON_DEGENERATE_INPUT, G1_LENGTH - 1),
			POINT,
		);
		fails(
			&Bls12PairingCheck,
			&off_curve(PAIRING_NON_DEGENERATE_INPUT, G1_LENGTH + G2_LENGTH - 1),
			POINT,
		);
	}

	#[test]
	fn a_point_outside_the_subgroup_is_accepted_by_the_additions() {
		assert_eq!(
			ok(&Bls12G1Add, G1_ADD_NON_SUBGROUP_PLUS_G1_INPUT, 375),
			G1_ADD_NON_SUBGROUP_PLUS_G1_EXPECTED
		);
		assert_eq!(
			ok(&Bls12G2Add, G2_ADD_NON_SUBGROUP_PLUS_G2_INPUT, 600),
			G2_ADD_NON_SUBGROUP_PLUS_G2_EXPECTED
		);
	}

	#[test]
	fn a_point_outside_the_subgroup_is_refused_by_the_msms_and_the_pairing() {
		let g1 = &G1_ADD_NON_SUBGROUP_PLUS_G1_INPUT[..G1_LENGTH];
		let g2 = &G2_ADD_NON_SUBGROUP_PLUS_G2_INPUT[..G2_LENGTH];
		let p1 = &PAIRING_NON_DEGENERATE_INPUT[..G1_LENGTH];
		let p2 = &PAIRING_NON_DEGENERATE_INPUT[G1_LENGTH..];
		fails(&Bls12G1Msm, &g1_msm_input(g1, &SCALAR_ONE, 1), SUBGROUP);
		fails(&Bls12G2Msm, &g2_msm_input(g2, &SCALAR_ONE, 1), SUBGROUP);
		fails(&Bls12PairingCheck, &pairing_input(g1, p2, 1), SUBGROUP);
		fails(&Bls12PairingCheck, &pairing_input(p1, g2, 1), SUBGROUP);
	}

	#[test]
	fn a_bad_point_is_refused_even_with_a_zero_scalar_or_an_identity_partner() {
		let g1 = &G1_ADD_NON_SUBGROUP_PLUS_G1_INPUT[..G1_LENGTH];
		let g2 = &G2_ADD_NON_SUBGROUP_PLUS_G2_INPUT[..G2_LENGTH];
		let zero = [0u8; SCALAR_LENGTH];
		fails(&Bls12G1Msm, &g1_msm_input(g1, &zero, 1), SUBGROUP);
		fails(&Bls12G2Msm, &g2_msm_input(g2, &zero, 1), SUBGROUP);
		fails(
			&Bls12PairingCheck,
			&pairing_input(g1, &[0u8; G2_LENGTH], 1),
			SUBGROUP,
		);
		fails(
			&Bls12PairingCheck,
			&pairing_input(&[0u8; G1_LENGTH], g2, 1),
			SUBGROUP,
		);
	}

	#[test]
	fn the_msms_reduce_scalars_modulo_the_group_order() {
		let g1 = &G1_MSM_ONE_TIMES_G1_INPUT[..G1_LENGTH];
		let g2 = &G2_MSM_ONE_TIMES_G2_INPUT[..G2_LENGTH];
		let zero = [0u8; SCALAR_LENGTH];
		let mut order_plus_one = GROUP_ORDER;
		order_plus_one[SCALAR_LENGTH - 1] += 1;
		let max = [0xffu8; SCALAR_LENGTH];
		for scalar in [zero, GROUP_ORDER, order_plus_one, max] {
			let single = ok(&Bls12G1Msm, &g1_msm_input(g1, &scalar, 1), g1_price(1));
			let mut input = g1_msm_input(g1, &scalar, 1);
			input.extend_from_slice(&g1_msm_input(g1, &zero, 1));
			let msm = ok(&Bls12G1Msm, &input, g1_price(2));
			assert_eq!(
				single, msm,
				"the single-pair path and the MSM path must agree"
			);
		}
		assert_eq!(
			ok(&Bls12G1Msm, &g1_msm_input(g1, &zero, 1), g1_price(1)),
			G1_MSM_ZERO_TIMES_G1_EXPECTED
		);
		assert_eq!(
			ok(&Bls12G1Msm, &g1_msm_input(g1, &GROUP_ORDER, 1), g1_price(1)),
			G1_MSM_ZERO_TIMES_G1_EXPECTED
		);
		assert_eq!(
			ok(
				&Bls12G1Msm,
				&g1_msm_input(g1, &order_plus_one, 1),
				g1_price(1)
			),
			G1_MSM_ONE_TIMES_G1_EXPECTED
		);
		assert_eq!(
			ok(
				&Bls12G2Msm,
				&g2_msm_input(g2, &order_plus_one, 1),
				g2_price(1)
			),
			G2_MSM_ONE_TIMES_G2_EXPECTED
		);
		let single = ok(&Bls12G2Msm, &g2_msm_input(g2, &max, 1), g2_price(1));
		let mut input = g2_msm_input(g2, &max, 1);
		input.extend_from_slice(&g2_msm_input(g2, &zero, 1));
		let msm = ok(&Bls12G2Msm, &input, g2_price(2));
		assert_eq!(
			single, msm,
			"the single-pair path and the MSM path must agree"
		);
	}

	#[test]
	fn the_empty_input_is_refused_by_every_precompile() {
		fails(&Bls12G1Add, &[], LENGTH);
		fails(&Bls12G1Msm, &[], LENGTH);
		fails(&Bls12G2Add, &[], LENGTH);
		fails(&Bls12G2Msm, &[], LENGTH);
		fails(&Bls12PairingCheck, &[], LENGTH);
		fails(&Bls12MapFpToG1, &[], LENGTH);
		fails(&Bls12MapFp2ToG2, &[], LENGTH);
	}

	#[test]
	fn a_fixed_length_one_byte_off_is_refused() {
		for length in [2 * G1_LENGTH - 1, 2 * G1_LENGTH + 1] {
			fails(
				&Bls12G1Add,
				&at_length(G1_ADD_G1_PLUS_IDENTITY_INPUT, length),
				LENGTH,
			);
		}
		for length in [2 * G2_LENGTH - 1, 2 * G2_LENGTH + 1] {
			fails(
				&Bls12G2Add,
				&at_length(G2_ADD_G2_PLUS_IDENTITY_INPUT, length),
				LENGTH,
			);
		}
		for length in [FP_LENGTH - 1, FP_LENGTH + 1] {
			fails(
				&Bls12MapFpToG1,
				&at_length(MAP_FP_TO_G1_0_INPUT, length),
				LENGTH,
			);
		}
		for length in [FP2_LENGTH - 1, FP2_LENGTH + 1] {
			fails(
				&Bls12MapFp2ToG2,
				&at_length(MAP_FP2_TO_G2_0_INPUT, length),
				LENGTH,
			);
		}
	}

	#[test]
	fn a_length_that_is_not_a_multiple_is_refused() {
		for length in [
			2 * (G1_LENGTH + SCALAR_LENGTH) - 1,
			2 * (G1_LENGTH + SCALAR_LENGTH) + 1,
		] {
			fails(
				&Bls12G1Msm,
				&at_length(G1_MSM_TWO_G1_PLUS_TWO_P1_INPUT, length),
				LENGTH,
			);
		}
		for length in [
			2 * (G2_LENGTH + SCALAR_LENGTH) - 1,
			2 * (G2_LENGTH + SCALAR_LENGTH) + 1,
		] {
			fails(
				&Bls12G2Msm,
				&at_length(G2_MSM_TWO_P2_PLUS_INFINITY_INPUT, length),
				LENGTH,
			);
		}
		for length in [
			2 * (G1_LENGTH + G2_LENGTH) - 1,
			2 * (G1_LENGTH + G2_LENGTH) + 1,
		] {
			fails(
				&Bls12PairingCheck,
				&at_length(PAIRING_G1_G2_TIMES_G1_MINUS_G2_INPUT, length),
				LENGTH,
			);
		}
	}

	#[test]
	fn the_fixed_prices_are_charged_exactly() {
		assert_eq!(
			ok(&Bls12G1Add, G1_ADD_G1_PLUS_IDENTITY_INPUT, 375).len(),
			G1_LENGTH
		);
		out_of_gas(&Bls12G1Add, G1_ADD_G1_PLUS_IDENTITY_INPUT, 374);
		assert_eq!(
			ok(&Bls12G2Add, G2_ADD_G2_PLUS_IDENTITY_INPUT, 600).len(),
			G2_LENGTH
		);
		out_of_gas(&Bls12G2Add, G2_ADD_G2_PLUS_IDENTITY_INPUT, 599);
		assert_eq!(
			ok(&Bls12MapFpToG1, MAP_FP_TO_G1_0_INPUT, 5_500).len(),
			G1_LENGTH
		);
		out_of_gas(&Bls12MapFpToG1, MAP_FP_TO_G1_0_INPUT, 5_499);
		assert_eq!(
			ok(&Bls12MapFp2ToG2, MAP_FP2_TO_G2_0_INPUT, 23_800).len(),
			G2_LENGTH
		);
		out_of_gas(&Bls12MapFp2ToG2, MAP_FP2_TO_G2_0_INPUT, 23_799);
	}

	#[test]
	fn the_g1_msm_price_matches_the_eips_table() {
		let point = &G1_MSM_ONE_TIMES_G1_INPUT[..G1_LENGTH];
		for k in [1usize, 2, 129] {
			let input = g1_msm_input(point, &SCALAR_ONE, k);
			let price = g1_price(k as u64);
			assert_eq!(ok(&Bls12G1Msm, &input, price).len(), G1_LENGTH);
			out_of_gas(&Bls12G1Msm, &input, price - 1);
		}
	}

	#[test]
	fn the_g2_msm_price_matches_the_eips_table() {
		let point = &G2_MSM_ONE_TIMES_G2_INPUT[..G2_LENGTH];
		for k in [1usize, 3, 129] {
			let input = g2_msm_input(point, &SCALAR_ONE, k);
			let price = g2_price(k as u64);
			assert_eq!(ok(&Bls12G2Msm, &input, price).len(), G2_LENGTH);
			out_of_gas(&Bls12G2Msm, &input, price - 1);
		}
	}

	#[test]
	fn the_pairing_price_matches_the_eips_formula() {
		let p1 = &PAIRING_NON_DEGENERATE_INPUT[..G1_LENGTH];
		let p2 = &PAIRING_NON_DEGENERATE_INPUT[G1_LENGTH..];
		for k in [1usize, 3] {
			let input = pairing_input(p1, p2, k);
			let price = pairing_price(k as u64);
			assert_eq!(ok(&Bls12PairingCheck, &input, price).len(), 32);
			out_of_gas(&Bls12PairingCheck, &input, price - 1);
		}
	}

	#[test]
	fn the_discount_tables_equal_the_eips() {
		assert_eq!(G1_MSM_DISCOUNTS, EIP_G1_MSM_DISCOUNTS);
		assert_eq!(G2_MSM_DISCOUNTS, EIP_G2_MSM_DISCOUNTS);
	}

	#[test]
	fn the_discount_cap_applies_above_128_points() {
		assert_eq!(
			msm_gas(129, G1_MSM_GAS, &G1_MSM_DISCOUNTS),
			Ok(g1_price(129))
		);
		assert_eq!(g1_price(129), 803_412);
		assert_eq!(
			msm_gas(1_000, G1_MSM_GAS, &G1_MSM_DISCOUNTS),
			Ok(g1_price(1_000))
		);
		assert_eq!(g1_price(1_000), 6_228_000);
		assert_eq!(
			msm_gas(129, G2_MSM_GAS, &G2_MSM_DISCOUNTS),
			Ok(g2_price(129))
		);
		assert_eq!(g2_price(129), 1_520_910);
		assert_eq!(
			msm_gas(1_000, G2_MSM_GAS, &G2_MSM_DISCOUNTS),
			Ok(g2_price(1_000))
		);
		assert_eq!(g2_price(1_000), 11_790_000);
	}

	/// A price that does not fit in `u64` is `OutOfGas`. `k = usize::MAX` is what makes the
	/// multiplication overflow, so this test runs only where `usize` is 64 bits wide: below
	/// that, no `k` that an input length can give comes near `u64::MAX`.
	#[cfg(target_pointer_width = "64")]
	#[test]
	fn a_price_that_overflows_is_out_of_gas() {
		assert_eq!(
			msm_gas(usize::MAX, G1_MSM_GAS, &G1_MSM_DISCOUNTS),
			Err(ExitException::OutOfGas.into())
		);
		assert_eq!(
			msm_gas(usize::MAX, G2_MSM_GAS, &G2_MSM_DISCOUNTS),
			Err(ExitException::OutOfGas.into())
		);
		assert_eq!(pairing_gas(usize::MAX), Err(ExitException::OutOfGas.into()));
	}

	#[test]
	fn the_pairing_check_is_bilinear_and_non_degenerate() {
		let mut one = [0u8; 32];
		one[31] = 1;
		assert_eq!(
			ok(
				&Bls12PairingCheck,
				PAIRING_G1_G2_TIMES_G1_MINUS_G2_INPUT,
				pairing_price(2)
			),
			one
		);
		assert_eq!(
			ok(
				&Bls12PairingCheck,
				PAIRING_NON_DEGENERATE_INPUT,
				pairing_price(1)
			),
			[0u8; 32]
		);
		assert_eq!(
			ok(
				&Bls12PairingCheck,
				PAIRING_IDENTITY_G2_INPUT,
				pairing_price(1)
			),
			one
		);
	}

	#[test]
	fn the_map_returns_the_identity_for_every_isogeny_kernel_value() {
		for value in ISOGENY_KERNEL_VALUES {
			let element = read_fp(&value).unwrap();
			let point = map_to_curve::<ark_bls12_381::g1::Config>(element).unwrap();
			// The identity as a point, not the non-point (0, 0) whose encoding is also all
			// zeros, so this is asserted before the serialization can hide it.
			assert!(point.is_zero());
			assert_eq!(write_g1(&point.clear_cofactor()), [0u8; G1_LENGTH]);
			assert_eq!(ok(&Bls12MapFpToG1, &value, 5_500), [0u8; G1_LENGTH]);
		}
	}

	/// The speed test of EIP-2537's precompiles, run by hand in a release build with the default
	/// features.
	#[cfg(feature = "std")]
	mod speed {
		use super::*;
		use crate::simple::ECRecover;
		use core::hint::black_box;
		use std::time::{Duration, Instant};

		/// The number of runs whose median each case reports.
		const RUNS: usize = 5;

		/// The gas of the EIP's baseline, `ecrecover`.
		const ECRECOVER_GAS: u64 = 3_000;

		/// The `ecrecover` sample: a prehash, `v`, `r` and `s` whose signer is the address below.
		const ECRECOVER_INPUT: &[u8] = &hex_literal::hex!(
			"1111111111111111111111111111111111111111111111111111111111111111000000000000000000000000000000000000000000000000000000000000001c"
			"f0e4cf63604ba82ebaa91c052b59e8f0f57fe9cbb3edf4bb2c59f5361237d3cf51dd5d3413a50b389d672508ae1185ebe472679941ef0741754805b89664df13"
		);

		/// The address that the `ecrecover` sample recovers.
		const ECRECOVER_ADDRESS: [u8; 20] =
			hex_literal::hex!("c0a2c7fb17bb91590ecd2a0a8127366d4dbcd012");

		/// One benchmark input of the EIP's `bench_vectors.md`: two G1 points.
		const G1_ADD_BENCH_INPUT: &[u8] = &hex_literal::hex!(
			"0000000000000000000000000000000012196c5a43d69224d8713389285f26b98f86ee910ab3dd668e413738282003cc5b7357af9a7af54bb713d62255e80f56"
			"0000000000000000000000000000000006ba8102bfbeea4416b710c73e8cce3032c31c6269c44906f8ac4f7874ce99fb17559992486528963884ce429a992fee"
			"000000000000000000000000000000000001101098f5c39893765766af4512a0c74e1bb89bc7e6fdf14e3e7337d257cc0f94658179d83320b99f31ff94cd2bac"
			"0000000000000000000000000000000003e1a9f9f44ca2cdab4f43a1a3ee3470fdf90b2fc228eb3b709fcd72f014838ac82a6d797aeefed9a0804b22ed1ce8f7"
		);

		/// One benchmark input of the EIP's `bench_vectors.md`: two G2 points.
		const G2_ADD_BENCH_INPUT: &[u8] = &hex_literal::hex!(
			"0000000000000000000000000000000018c0ada6351b70661f053365deae56910798bd2ace6e2bf6ba4192d1a229967f6af6ca1c9a8a11ebc0a232344ee0f6d6"
			"000000000000000000000000000000000cc70a587f4652039d8117b6103858adcd9728f6aebe230578389a62da0042b7623b1c0436734f463cfdd187d2090324"
			"0000000000000000000000000000000009f50bd7beedb23328818f9ffdafdb6da6a4dd80c5a9048ab8b154df3cad938ccede829f1156f769d9e149791e8e0cd9"
			"00000000000000000000000000000000079ba50d2511631b20b6d6f3841e616e9d11b68ec3368cd60129d9d4787ab56c4e9145a38927e51c9cd6271d493d9388"
			"00000000000000000000000000000000192fa5d8732ff9f38e0b1cf12eadfd2608f0c7a39aced7746837833ae253bb57ef9c0d98a4b69eeb2950901917e99d1e"
			"0000000000000000000000000000000009aeb10c372b5ef1010675c6a4762fda33636489c23b581c75220589afbc0cc46249f921eea02dd1b761e036ffdbae22"
			"0000000000000000000000000000000002d225447600d49f932b9dd3ca1e6959697aa603e74d8666681a2dca8160c3857668ae074440366619eb8920256c4e4a"
			"00000000000000000000000000000000174882cdd3551e0ce6178861ff83e195fecbcffd53a67b6f10b4431e423e28a480327febe70276036f60bb9c99cf7633"
		);

		/// The EIP's `bench_vectors.md` "double and add worst case" for G1: the generator and
		/// the scalar `2^256 - 1`.
		const G1_MUL_BENCH_INPUT: &[u8] = &hex_literal::hex!(
			"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
			"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
			"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
		);

		/// The EIP's `bench_vectors.md` "double and add worst case" for G2: the generator and
		/// the scalar `2^256 - 1`.
		const G2_MUL_BENCH_INPUT: &[u8] = &hex_literal::hex!(
			"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
			"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
			"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
			"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
			"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
		);

		/// The EIP's `bench_vectors.md` "pairing case for 2 pairs": the generator twice. Its
		/// cases for 4 and 6 pairs are this input repeated twice and three times.
		const PAIRING_BENCH_INPUT: &[u8] = &hex_literal::hex!(
			"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
			"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
			"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
			"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
			"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
			"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
			"0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
			"0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
			"00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
			"0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
			"000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
			"000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
		);

		/// How long each timed run of a case lasts, at least.
		const SPAN: Duration = Duration::from_millis(2);

		/// How long the untimed warm-up lasts, at least. The first calls of a process run at a
		/// third of their steady rate here until the clock has ramped, which took about 7 ms of
		/// work, so a warm-up of a few calls is not enough.
		const WARM_UP: Duration = Duration::from_millis(50);

		/// Return the median of the per-call times of five timed loops, each of which runs
		/// `run` until it has lasted `SPAN`. Untimed calls warm the code path and the clock
		/// first: the first calls of a process are otherwise measured cold, and here that was
		/// three times slower than the same calls warm.
		fn median<F: FnMut()>(mut run: F) -> Duration {
			let warm = Instant::now();
			while warm.elapsed() < WARM_UP {
				run();
			}
			let mut times = [Duration::ZERO; RUNS];
			for slot in times.iter_mut() {
				let start = Instant::now();
				let mut calls = 0u32;
				loop {
					run();
					calls += 1;
					if start.elapsed() >= SPAN {
						break;
					}
				}
				*slot = start.elapsed() / calls;
			}
			times.sort();
			times[RUNS / 2]
		}

		/// Run `precompile` once with exactly `gas`, and return its output.
		fn once<P: PurePrecompile<TestGas>>(precompile: &P, input: &[u8], gas: u64) -> Vec<u8> {
			let mut gasometer = TestGas {
				gas: U256::from(gas),
			};
			let (result, output) = precompile.execute(input, &mut gasometer);
			assert_eq!(result, Ok(ExitSucceed::Returned));
			output
		}

		/// Every case must run at least as much gas per second as `ecrecover`, the EIP's price
		/// baseline, in the same run. This is a floor measured on one host, not a worst-case
		/// bound.
		#[test]
		#[ignore = "the speed test runs in a release build with default features"]
		fn each_precompile_runs_at_least_as_fast_as_ecrecover() {
			let address = once(&ECRecover, ECRECOVER_INPUT, ECRECOVER_GAS);
			assert_eq!(
				&address[12..],
				&ECRECOVER_ADDRESS[..],
				"the ecrecover sample must return its known address"
			);
			let baseline = median(|| {
				black_box(once(&ECRecover, ECRECOVER_INPUT, ECRECOVER_GAS));
			});
			let baseline_rate = ECRECOVER_GAS as f64 / baseline.as_secs_f64() / 1_000_000.0;
			let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
				.map(|name| name.trim().to_string())
				.unwrap_or_else(|_| "unknown".to_string());
			println!(
				"host: {host}; {} runs per case, median; ecrecover {:.1} Mgas/s",
				RUNS, baseline_rate
			);
			println!(
				"{:<28} {:>10} {:>12} {:>10} verdict",
				"case", "gas", "median", "Mgas/s"
			);
			let mut slower = Vec::new();
			macro_rules! case {
				($name:expr, $precompile:expr, $input:expr, $gas:expr) => {{
					let input: &[u8] = $input;
					let gas: u64 = $gas;
					let time = median(|| {
						black_box(once(&$precompile, input, gas));
					});
					let rate = gas as f64 / time.as_secs_f64() / 1_000_000.0;
					let verdict = if rate < baseline_rate {
						slower.push($name.to_string());
						"FAIL"
					} else {
						"pass"
					};
					println!(
						"{:<28} {:>10} {:>12?} {:>10.1} {verdict}",
						$name, gas, time, rate
					);
				}};
			}

			case!("g1add benchmark", Bls12G1Add, G1_ADD_BENCH_INPUT, 375);
			case!("g2add benchmark", Bls12G2Add, G2_ADD_BENCH_INPUT, 600);
			case!(
				"g1msm k=1 benchmark",
				Bls12G1Msm,
				G1_MUL_BENCH_INPUT,
				g1_price(1)
			);
			case!(
				"g2msm k=1 benchmark",
				Bls12G2Msm,
				G2_MUL_BENCH_INPUT,
				g2_price(1)
			);
			let g1 = &G1_MSM_ONE_TIMES_G1_INPUT[..G1_LENGTH];
			let g2 = &G2_MSM_ONE_TIMES_G2_INPUT[..G2_LENGTH];
			let max = [0xffu8; SCALAR_LENGTH];
			for k in [2usize, 64, 128, 129, 256] {
				let input = g1_msm_input(g1, &max, k);
				case!(
					format!("g1msm k={k} full scalars"),
					Bls12G1Msm,
					&input,
					g1_price(k as u64)
				);
				let input = g2_msm_input(g2, &max, k);
				case!(
					format!("g2msm k={k} full scalars"),
					Bls12G2Msm,
					&input,
					g2_price(k as u64)
				);
			}
			let p1 = &PAIRING_NON_DEGENERATE_INPUT[..G1_LENGTH];
			let p2 = &PAIRING_NON_DEGENERATE_INPUT[G1_LENGTH..];
			for k in [1usize, 2, 8, 16] {
				let input = pairing_input(p1, p2, k);
				case!(
					format!("pairing k={k}"),
					Bls12PairingCheck,
					&input,
					pairing_price(k as u64)
				);
			}
			case!(
				"pairing k=2 benchmark",
				Bls12PairingCheck,
				PAIRING_BENCH_INPUT,
				pairing_price(2)
			);
			case!(
				"pairing k=4 benchmark",
				Bls12PairingCheck,
				&repeat(PAIRING_BENCH_INPUT, 2),
				pairing_price(4)
			);
			case!(
				"pairing k=6 benchmark",
				Bls12PairingCheck,
				&repeat(PAIRING_BENCH_INPUT, 3),
				pairing_price(6)
			);
			for (index, input) in [
				MAP_FP_TO_G1_0_INPUT,
				MAP_FP_TO_G1_1_INPUT,
				MAP_FP_TO_G1_2_INPUT,
				MAP_FP_TO_G1_3_INPUT,
				MAP_FP_TO_G1_4_INPUT,
			]
			.into_iter()
			.enumerate()
			{
				case!(
					format!("map_fp_to_g1 vector {index}"),
					Bls12MapFpToG1,
					input,
					5_500
				);
			}
			for (index, input) in [
				MAP_FP2_TO_G2_0_INPUT,
				MAP_FP2_TO_G2_1_INPUT,
				MAP_FP2_TO_G2_2_INPUT,
				MAP_FP2_TO_G2_3_INPUT,
				MAP_FP2_TO_G2_4_INPUT,
			]
			.into_iter()
			.enumerate()
			{
				case!(
					format!("map_fp2_to_g2 vector {index}"),
					Bls12MapFp2ToG2,
					input,
					23_800
				);
			}
			assert!(
				slower.is_empty(),
				"these cases ran slower than ecrecover: {slower:?}"
			);
		}
	}
}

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
}

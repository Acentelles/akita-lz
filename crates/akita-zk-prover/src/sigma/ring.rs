use super::*;

/// satisfying `G_1 * Bin(values) == values`, the inverse of
/// [`TwoLevelBinaryCompression::apply_g1`](akita_zk_common::TwoLevelBinaryCompression::apply_g1).
pub fn encode_negative_binary_bit_major<F: Field + CanonicalEncoding>(
    values: &[F],
) -> Result<Vec<i8>, AkitaError> {
    let mut out = zeroize::Zeroizing::new(Vec::new());
    encode_negative_binary_bit_major_into(values, &mut out)?;
    let out = core::mem::take(&mut *out);
    Ok(out)
}

pub(super) fn encode_negative_binary_bit_major_into<F: Field + CanonicalEncoding>(
    values: &[F],
    out: &mut Vec<i8>,
) -> Result<(), AkitaError> {
    let field_bits = usize::try_from(F::MODULUS_BITS)
        .map_err(|_| AkitaError::InvalidSetup("field bit width overflow".into()))?;
    let n = values.len();
    let total = n
        .checked_mul(field_bits)
        .ok_or_else(|| AkitaError::InvalidSetup("negative-binary length overflow".into()))?;
    if field_bits > u128::BITS as usize {
        return Err(AkitaError::InvalidSetup(
            "field bit width exceeds u128".into(),
        ));
    }
    out.resize(total, 0);
    // Each worker owns a contiguous panel of output bit planes. Decode
    // canonical field values once for the workers to share.
    #[cfg(feature = "parallel")]
    if n >= 2048 && akita_constant_time::in_secret_pool() {
        use rayon::prelude::*;
        let mut words = zeroize::Zeroizing::new(vec![0u128; n]);
        words
            .par_iter_mut()
            .with_min_len(512)
            .zip(values)
            .try_for_each(|(word, &value)| {
                *word = (-value)
                    .to_u128_checked()
                    .ok_or_else(|| AkitaError::InvalidSetup("field element exceeds u128".into()))?;
                Ok::<_, AkitaError>(())
            })?;
        const PANEL_BITS: usize = 8;
        out.par_chunks_mut(PANEL_BITS * n)
            .enumerate()
            .for_each(|(panel, dst)| {
                for (bit, plane) in dst.chunks_exact_mut(n).enumerate() {
                    let shift = panel * PANEL_BITS + bit;
                    for (dst, &word) in plane.iter_mut().zip(words.iter()) {
                        *dst = -(((word >> shift) & 1) as i8);
                    }
                }
            });
        return Ok(());
    }
    for (idx, &val) in values.iter().enumerate() {
        // (-val) in [0, q-1] has unsigned bits b_k ∈ {0, 1}; setting d_k = -b_k ∈ {-1, 0}
        // gives sum_k 2^k d_k = -(-val) = val (mod q).
        let neg_raw = (-val)
            .to_u128_checked()
            .ok_or_else(|| AkitaError::InvalidSetup("field element exceeds u128".into()))?;
        for bit in 0..field_bits {
            out[bit * n + idx] = -(((neg_raw >> bit) & 1) as i8);
        }
    }
    Ok(())
}

/// Multiply an `R_D` vector of `num_cols` columns (length `num_cols * ring_dim`,
/// where `ring_dim` is a multiple of 64) by a sparse `R_64` challenge `c(Y^{ring_dim/64})`
/// over `Z`, returning `Vec<i32>`.
pub fn mul_r64_challenge_on_rd_i8(
    c_dense: &[i8; CHALLENGE_RING_DIM],
    ring_dim: usize,
    digits: &[i8],
) -> Vec<i32> {
    let mut out = vec![0; digits.len()];
    let positions = core::array::from_fn::<_, CHALLENGE_RING_DIM, _>(|k| k as u8);
    mul_challenge_into::<false>(&positions, c_dense, ring_dim, digits, &mut out);
    out
}

/// Tap positions determine slice boundaries and must be public. For an
/// unpublished challenge, use all positions in order, including zero taps.
pub(super) fn mul_challenge_into<const SMALL_TAPS: bool>(
    positions: &[u8],
    coefficients: &[i8],
    ring_dim: usize,
    digits: &[i8],
    out: &mut [i32],
) {
    debug_assert_eq!(ring_dim % CHALLENGE_RING_DIM, 0);
    debug_assert_eq!(digits.len() % ring_dim, 0);
    debug_assert_eq!(digits.len(), out.len());
    assert_eq!(positions.len(), coefficients.len());
    let mut seen = 0u64;
    for &pos in positions {
        assert!(usize::from(pos) < CHALLENGE_RING_DIM);
        let bit = 1u64 << pos;
        assert_eq!(seen & bit, 0, "challenge tap positions must be distinct");
        seen |= bit;
    }
    let stride = ring_dim / CHALLENGE_RING_DIM;
    let apply = |(src, dst): (&[i8], &mut [i32])| {
        if SMALL_TAPS && ring_dim <= 512 {
            // The sampled challenge has at most 64 taps of magnitude at most
            // two, and each coordinate is an i8. The sum fits i16.
            let mut scratch = zeroize::Zeroizing::new([0i16; 512]);
            let acc = &mut scratch[..ring_dim];
            accumulate_challenge(positions, coefficients, stride, src, acc);
            for (slot, &value) in dst.iter_mut().zip(acc.iter()) {
                *slot += i32::from(value);
            }
        } else {
            accumulate_challenge(positions, coefficients, stride, src, dst);
        }
    };
    #[cfg(feature = "parallel")]
    if digits.len() >= 32 * ring_dim && akita_constant_time::in_secret_pool() {
        use rayon::prelude::*;
        digits
            .par_chunks_exact(ring_dim)
            .zip(out.par_chunks_exact_mut(ring_dim))
            .with_min_len(16)
            .for_each(apply);
        return;
    }
    digits
        .chunks_exact(ring_dim)
        .zip(out.chunks_exact_mut(ring_dim))
        .for_each(apply);
}

/// Multiply `digits` by the challenge and write both `shift_out = c * digits`
/// and `z_out = y + shift_out` in a single pass, overwriting both outputs.
///
/// Tap positions determine slice boundaries and must be public. For an
/// unpublished challenge, use all positions in order, including zero taps.
pub(super) fn mul_challenge_add_into<const SMALL_TAPS: bool>(
    positions: &[u8],
    coefficients: &[i8],
    ring_dim: usize,
    digits: &[i8],
    y: &[i32],
    shift_out: &mut [i32],
    z_out: &mut [i32],
) -> Result<(), AkitaError> {
    if ring_dim == 0 || !ring_dim.is_multiple_of(CHALLENGE_RING_DIM) {
        return Err(AkitaError::InvalidSetup(format!(
            "challenge ring_dim {ring_dim} must be a positive multiple of {CHALLENGE_RING_DIM}"
        )));
    }
    if !digits.len().is_multiple_of(ring_dim) {
        return Err(AkitaError::InvalidSize {
            expected: digits.len().next_multiple_of(ring_dim),
            actual: digits.len(),
        });
    }
    for actual in [y.len(), shift_out.len(), z_out.len()] {
        if actual != digits.len() {
            return Err(AkitaError::InvalidSize {
                expected: digits.len(),
                actual,
            });
        }
    }
    assert_eq!(positions.len(), coefficients.len());
    let mut seen = 0u64;
    for &pos in positions {
        assert!(usize::from(pos) < CHALLENGE_RING_DIM);
        let bit = 1u64 << pos;
        assert_eq!(seen & bit, 0, "challenge tap positions must be distinct");
        seen |= bit;
    }
    let stride = ring_dim / CHALLENGE_RING_DIM;
    let apply = |src: &[i8], y_src: &[i32], shift_dst: &mut [i32], z_dst: &mut [i32]| {
        if SMALL_TAPS && ring_dim <= 512 {
            // The sampled challenge has at most 64 taps of magnitude at most
            // two, and each coordinate is an i8. The sum fits i16.
            let mut scratch = zeroize::Zeroizing::new([0i16; 512]);
            let acc = &mut scratch[..ring_dim];
            accumulate_challenge(positions, coefficients, stride, src, acc);
            for (((s_slot, z_slot), &y_val), &value) in shift_dst
                .iter_mut()
                .zip(z_dst.iter_mut())
                .zip(y_src.iter())
                .zip(acc.iter())
            {
                let v = i32::from(value);
                *s_slot = v;
                *z_slot = y_val + v;
            }
        } else {
            shift_dst.fill(0);
            accumulate_challenge(positions, coefficients, stride, src, shift_dst);
            for ((z_slot, &y_val), &v) in z_dst.iter_mut().zip(y_src.iter()).zip(shift_dst.iter()) {
                *z_slot = y_val + v;
            }
        }
    };
    #[cfg(feature = "parallel")]
    if digits.len() >= 32 * ring_dim && akita_constant_time::in_secret_pool() {
        use rayon::prelude::*;
        digits
            .par_chunks_exact(ring_dim)
            .zip(y.par_chunks_exact(ring_dim))
            .zip(
                shift_out
                    .par_chunks_exact_mut(ring_dim)
                    .zip(z_out.par_chunks_exact_mut(ring_dim)),
            )
            .with_min_len(16)
            .for_each(|((src, y_src), (shift_dst, z_dst))| {
                apply(src, y_src, shift_dst, z_dst);
            });
        return Ok(());
    }
    for ((src, y_src), (shift_dst, z_dst)) in digits
        .chunks_exact(ring_dim)
        .zip(y.chunks_exact(ring_dim))
        .zip(
            shift_out
                .chunks_exact_mut(ring_dim)
                .zip(z_out.chunks_exact_mut(ring_dim)),
        )
    {
        apply(src, y_src, shift_dst, z_dst);
    }
    Ok(())
}

fn accumulate_challenge<T>(
    positions: &[u8],
    coefficients: &[i8],
    stride: usize,
    src: &[i8],
    dst: &mut [T],
) where
    T: From<i8> + Copy + core::ops::Mul<Output = T> + core::ops::AddAssign + core::ops::SubAssign,
{
    for (&pos, &sign) in positions.iter().zip(coefficients) {
        let shift = usize::from(pos) * stride;
        let sign = T::from(sign);
        // Split at the public wrap point for two contiguous vectorizable loops.
        let (head, tail) = src.split_at(src.len() - shift);
        let (wrapped, straight) = dst.split_at_mut(shift);
        for (dest, &value) in straight.iter_mut().zip(head) {
            *dest += sign * T::from(value);
        }
        for (dest, &value) in wrapped.iter_mut().zip(tail) {
            *dest -= sign * T::from(value);
        }
    }
}

fn multiply_polynomials<F: Field>(a: &[F], b: &[F], out: &mut [F], scratch: &mut [F]) {
    let n = a.len();
    if n <= 8 {
        out.fill(F::zero());
        for (i, &ai) in a.iter().enumerate() {
            for (dst, &bj) in out[i..].iter_mut().zip(b) {
                *dst = ai.mul_add(bj, *dst);
            }
        }
        return;
    }

    let half = n / 2;
    let (a0, a1) = a.split_at(half);
    let (b0, b1) = b.split_at(half);
    let (cross, rest) = scratch.split_at_mut(n);
    let (sums, next) = rest.split_at_mut(n);
    let (a_sum, b_sum) = sums.split_at_mut(half);
    let (lo, hi) = out.split_at_mut(n);
    multiply_polynomials(a0, b0, lo, next);
    multiply_polynomials(a1, b1, hi, next);
    for i in 0..half {
        a_sum[i] = a0[i] + a1[i];
        b_sum[i] = b0[i] + b1[i];
    }
    multiply_polynomials(a_sum, b_sum, cross, next);
    for i in 0..n {
        cross[i] -= lo[i] + hi[i];
    }
    for (dst, &v) in out[half..][..n].iter_mut().zip(cross.iter()) {
        *dst += v;
    }
}

fn r64_polynomial_product<F: Field>(
    a: &[F; CHALLENGE_RING_DIM],
    b: &[F; CHALLENGE_RING_DIM],
) -> crate::secret::SecretFields<F, [F; 2 * CHALLENGE_RING_DIM]> {
    use crate::secret::SecretFields;
    let mut out = SecretFields::new([F::zero(); 2 * CHALLENGE_RING_DIM]);
    let mut scratch = SecretFields::new([F::zero(); 4 * CHALLENGE_RING_DIM]);
    multiply_polynomials(a, b, &mut out[..], &mut scratch[..]);
    out
}

pub(super) fn mul_r64<F: Field>(
    a: CyclotomicRing<F, CHALLENGE_RING_DIM>,
    b: CyclotomicRing<F, CHALLENGE_RING_DIM>,
) -> CyclotomicRing<F, CHALLENGE_RING_DIM> {
    let out = r64_polynomial_product(a.coefficients(), b.coefficients());
    CyclotomicRing::from_coefficients(core::array::from_fn(|i| {
        out[i] - out[i + CHALLENGE_RING_DIM]
    }))
}

/// Accumulate the degree-at-most-126 product before reduction by X^64 + 1.
pub(super) fn add_unreduced_r64_poly_mul<F: Field>(
    scale: F,
    a: &[F; CHALLENGE_RING_DIM],
    b: &[F; CHALLENGE_RING_DIM],
    acc: &mut [F; 2 * CHALLENGE_RING_DIM - 1],
) {
    let out = r64_polynomial_product(a, b);
    for (dst, &value) in acc.iter_mut().zip(out.iter()) {
        *dst = scale.mul_add(value, *dst);
    }
}

pub(super) fn field_from_i32_ct<F: Field>(value: i32) -> F {
    let biased = (value as u32) ^ (1 << 31);
    F::from_u64(u64::from(biased)) - F::from_u64(1 << 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_chacha::ChaCha20Rng;
    use rand_core::SeedableRng;

    #[test]
    fn fused_mul_challenge_add_matches_two_pass_and_checks_geometry() {
        let mut rng = ChaCha20Rng::from_seed([0x3b; 32]);
        let positions = core::array::from_fn::<_, CHALLENGE_RING_DIM, _>(|k| k as u8);
        let coefficients = core::array::from_fn::<_, CHALLENGE_RING_DIM, _>(|k| match k % 5 {
            0 => 1i8,
            1 => -1,
            2 => 2,
            3 => -2,
            _ => 0,
        });
        for ring_dim in [128usize, 256, 512, 1024] {
            let n = 40 * ring_dim;
            let digits: Vec<i8> = (0..n).map(|_| ((rng.next_u32() & 15) as i8) - 8).collect();
            let y: Vec<i32> = (0..n)
                .map(|_| ((rng.next_u32() & 0xffff) as i32) - 0x8000)
                .collect();

            let mut expected_shift = vec![0i32; n];
            let mut expected_z = vec![0i32; n];
            let mut actual_shift_small = vec![0x5a5a_5a5ai32; n];
            let mut actual_z_small = vec![-0x1234_5678i32; n];
            let mut actual_shift_wide = vec![0x3c3c_3c3ci32; n];
            let mut actual_z_wide = vec![-0x2345_6789i32; n];
            akita_constant_time::run_secret(|| {
                mul_challenge_into::<true>(
                    &positions,
                    &coefficients,
                    ring_dim,
                    &digits,
                    &mut expected_shift,
                );
                for (dst, (&yv, &sv)) in expected_z
                    .iter_mut()
                    .zip(y.iter().zip(expected_shift.iter()))
                {
                    *dst = yv + sv;
                }
                mul_challenge_add_into::<true>(
                    &positions,
                    &coefficients,
                    ring_dim,
                    &digits,
                    &y,
                    &mut actual_shift_small,
                    &mut actual_z_small,
                )
                .unwrap();
                mul_challenge_add_into::<false>(
                    &positions,
                    &coefficients,
                    ring_dim,
                    &digits,
                    &y,
                    &mut actual_shift_wide,
                    &mut actual_z_wide,
                )
                .unwrap();
            })
            .unwrap();
            assert_eq!(
                actual_shift_small, expected_shift,
                "small ring_dim={ring_dim}"
            );
            assert_eq!(actual_z_small, expected_z, "small ring_dim={ring_dim}");
            assert_eq!(
                actual_shift_wide, expected_shift,
                "wide ring_dim={ring_dim}"
            );
            assert_eq!(actual_z_wide, expected_z, "wide ring_dim={ring_dim}");
        }

        // Non-multiple length and mismatched output length must error.
        let bad_digits = vec![1i8; 130];
        let bad_y = vec![0i32; 130];
        let mut bad_shift = vec![0i32; 130];
        let mut bad_z = vec![0i32; 130];
        assert!(mul_challenge_add_into::<true>(
            &positions,
            &coefficients,
            128,
            &bad_digits,
            &bad_y,
            &mut bad_shift,
            &mut bad_z,
        )
        .is_err());
        assert!(mul_challenge_add_into::<true>(
            &positions,
            &coefficients,
            128,
            &bad_digits[..128],
            &bad_y[..128],
            &mut bad_shift[..128],
            &mut bad_z[..64],
        )
        .is_err());
    }
}

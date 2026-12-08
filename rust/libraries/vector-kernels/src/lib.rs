// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Portable SIMD vector kernels.
//!
//! `simsimd` is the single implementation of the float32 L2 square kernel for
//! every platform and architecture; it picks AVX2/AVX-512/NEON/SVE at runtime
//! instead of carrying per-ISA hand-written kernels in the C++ tree. The
//! caller (`ob_vector_l2_distance.cpp`) owns the range contract: float32 lane
//! accumulation can overflow/underflow, so the C++ wrapper falls back to the
//! deterministic binary64 reference for those inputs.
//!
//! The crate must not use nightly-only `std::simd`; the workspace toolchain is
//! pinned to an exact stable version.

mod bridge;

pub fn l2_norm_square(a: &[f32]) -> f32 {
    simsimd::SpatialSimilarity::dot(a, a).map_or(f32::NAN, |square| square as f32)
}

pub fn l2_square_saturating_f32(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return f32::NAN;
    }
    let square =
        simsimd::SpatialSimilarity::sqeuclidean(a, b).map_or(f32::NAN, |square| square as f32);
    let bitwise_different = a
        .iter()
        .zip(b)
        .any(|(left, right)| left.to_bits() != right.to_bits());
    if !square.is_finite()
        || (square > 0.0 && square < f32::MIN_POSITIVE)
        || (square == 0.0 && bitwise_different)
    {
        let reference = a.iter().zip(b).fold(0.0_f64, |sum, (left, right)| {
            let difference = f64::from(*left) - f64::from(*right);
            sum + difference * difference
        });
        if reference > f64::from(f32::MAX) {
            f32::MAX
        } else {
            reference as f32
        }
    } else {
        square
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturating_l2_preserves_small_and_large_finite_distances() {
        let tiny = l2_square_saturating_f32(&[0.0], &[1.0e-19]);
        assert!(tiny > 0.0 && tiny < f32::MIN_POSITIVE);

        let large = l2_square_saturating_f32(&[f32::MAX], &[-f32::MAX]);
        assert_eq!(f32::MAX, large);
    }
}

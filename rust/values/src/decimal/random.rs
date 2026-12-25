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

use super::{BigInt, Decimal};

impl Decimal {
    pub fn random_between(&self, upper: &Self, mut offset: impl FnMut(u64) -> u64) -> Option<Self> {
        if !self.is_finite() || !upper.is_finite() {
            return None;
        }
        let scale = self.scale.max(upper.scale);
        let lower = self.coefficient_at(scale);
        let width = upper.coefficient_at(scale) - &lower;
        if width < BigInt::ZERO {
            return None;
        }
        let draw = if let Some(limit) = u64::try_from(&width)
            .ok()
            .filter(|limit| *limit < 10_u64.pow(16 - u32::from((4 - scale % 4) % 4)))
        {
            BigInt::from(offset(limit))
        } else {
            sample_wide(&width, scale, offset)
        };
        Some(Self {
            coefficient: lower + draw,
            scale,
            class: super::Class::Finite,
        })
    }
}

fn sample_wide(width: &BigInt, scale: u16, mut offset: impl FnMut(u64) -> u64) -> BigInt {
    let pad = (4 - scale % 4) % 4;
    let groups = (width.to_str_radix(10).len() + usize::from(pad)).div_ceil(4);
    let tail = groups - 4;
    let divisor = BigInt::from(10u32).pow((tail * 4 - usize::from(pad)) as u32);
    let prefix = u64::try_from(width / divisor).expect("four base-10000 digits fit in u64");
    let whole = tail - usize::from(pad != 0);
    loop {
        let mut result = BigInt::from(offset(prefix));
        for _ in 0..whole / 4 {
            let mut chunk = offset(9_999_999_999_999_999);
            for _ in 0..4 {
                result = result * 10000 + chunk % 10000;
                chunk /= 10000;
            }
        }
        for _ in 0..whole % 4 {
            result = result * 10000 + offset(9999);
        }
        if pad > 0 {
            let base = 10u64.pow(u32::from(4 - pad));
            result = result * base + offset(base - 1);
        }
        if result <= *width {
            return result;
        }
    }
}

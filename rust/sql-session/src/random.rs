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

use std::hash::{BuildHasher, RandomState};

pub struct RandomStream {
    first: u64,
    second: u64,
}

impl RandomStream {
    pub(crate) fn new() -> Self {
        Self::from_seed(RandomState::new().hash_one(()))
    }

    pub fn set_seed(&mut self, seed: f64) {
        *self = Self::from_seed((seed * ((1_u64 << 52) - 1) as f64) as i64 as u64);
    }

    fn from_seed(mut seed: u64) -> Self {
        let mut splitmix64 = || {
            seed = seed.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        };
        Self {
            first: splitmix64(),
            second: splitmix64(),
        }
    }

    fn xoroshiro128ss(&mut self) -> u64 {
        let first = self.first;
        let mix = self.second ^ first;
        self.first = first.rotate_left(24) ^ mix ^ (mix << 16);
        self.second = mix.rotate_left(37);
        first.wrapping_mul(5).rotate_left(7).wrapping_mul(9)
    }

    pub fn uniform(&mut self) -> f64 {
        (self.xoroshiro128ss() >> 12) as f64 / (1_u64 << 52) as f64
    }

    pub fn normal(&mut self) -> f64 {
        let radius = (-2.0 * (1.0 - self.uniform()).ln()).sqrt();
        radius * (std::f64::consts::TAU * (1.0 - self.uniform())).sin()
    }

    pub fn offset(&mut self, limit: u64) -> u64 {
        if limit == 0 {
            return 0;
        }
        loop {
            let draw = self.xoroshiro128ss() >> limit.leading_zeros();
            if draw <= limit {
                return draw;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::SessionState;

    #[test]
    fn seeded_stream_is_connection_local_and_nontransactional() {
        let mut session = SessionState::new(1);
        let other = SessionState::new(2);
        session.begin_statement().random().set_seed(0.5);
        assert_eq!(
            session.begin_statement().random().uniform(),
            0.9851677175347999
        );
        other.begin_statement().random().set_seed(-1.0);
        session.finish(false);
        assert_eq!(session.begin_statement().random().offset(0), 0);
        assert_eq!(
            session.begin_statement().random().uniform(),
            0.825301858027981
        );
    }
}

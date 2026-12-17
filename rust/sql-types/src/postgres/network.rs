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

use std::net::{IpAddr, Ipv4Addr};

#[derive(Debug, Clone, Copy)]
pub struct Network {
    pub address: IpAddr,
    pub bits: u8,
    pub cidr: bool,
}

impl Network {
    pub fn parse(input: &str, cidr: bool) -> Option<Self> {
        let (raw, mask) = input
            .trim()
            .split_once('/')
            .map_or((input.trim(), None), |(a, m)| (a, Some(m)));
        let (address, default_bits) = if raw.contains(':') {
            (IpAddr::V6(raw.parse().ok()?), 128)
        } else {
            let mut octets = [0u8; 4];
            let mut count = 0;
            for field in raw.split('.') {
                if field.is_empty() || !field.bytes().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                *octets.get_mut(count)? = field.parse().ok()?;
                count += 1;
            }
            if !cidr && count != 4 && mask.is_none() {
                return None;
            }
            let class = match octets[0] {
                0..=127 => 8,
                128..=191 => 16,
                192..=223 => 24,
                _ => 32,
            };
            let width = if cidr { class.max(count as u8 * 8) } else { 32 };
            (IpAddr::V4(Ipv4Addr::from(octets)), width)
        };
        let bits = match mask {
            Some(text) => text.parse().ok()?,
            None => default_bits,
        };
        Self::new(address, bits, cidr)
    }

    pub fn new(address: IpAddr, bits: u8, cidr: bool) -> Option<Self> {
        let (value, width) = match address {
            IpAddr::V4(v) => (u128::from(u32::from(v)), 32u8),
            IpAddr::V6(v) => (u128::from(v), 128u8),
        };
        if bits > width || (cidr && value.trailing_zeros() < u32::from(width - bits)) {
            return None;
        }
        Some(Self {
            address,
            bits,
            cidr,
        })
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.address)?;
        if self.cidr || self.bits != if self.address.is_ipv4() { 32 } else { 128 } {
            write!(f, "/{}", self.bits)?;
        }
        Ok(())
    }
}

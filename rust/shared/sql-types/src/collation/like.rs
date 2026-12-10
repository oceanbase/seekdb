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

use super::{compare_no_pad, decode_utf8};
use crate::TextCollation;

#[derive(Debug)]
pub enum LikeError {
    InvalidEncoding,
    Allocation,
}

enum Unit {
    Many,
    One,
    Literal([u8; 4], u8),
}

/// An SQL LIKE pattern over one database collation.
pub struct LikePattern {
    collation: TextCollation,
    units: Vec<Unit>,
}

impl LikePattern {
    pub fn compile(collation: TextCollation, mut bytes: &[u8], escape: Option<u32>) -> Result<Self, LikeError> {
        let mut units = Vec::new();
        units.try_reserve_exact(bytes.len()).map_err(|_| LikeError::Allocation)?;
        while !bytes.is_empty() {
            let (mut code, mut width) = decode_utf8(bytes).ok_or(LikeError::InvalidEncoding)?;
            let escaping = Some(code) == escape;
            if escaping && bytes.len() > width {
                bytes = &bytes[width..];
                (code, width) = decode_utf8(bytes).ok_or(LikeError::InvalidEncoding)?;
            }
            let unit = match (char::from_u32(code), escaping) {
                (Some('%'), false) => Unit::Many,
                (Some('_'), false) => Unit::One,
                _ => {
                    let mut literal = [0; 4];
                    literal[..width].copy_from_slice(&bytes[..width]);
                    Unit::Literal(literal, width as u8)
                }
            };
            bytes = &bytes[width..];
            if matches!(unit, Unit::Many) && matches!(units.last(), Some(Unit::Many)) {
                continue;
            }
            units.push(unit);
        }
        Ok(Self { collation, units })
    }

    /// Upper bound for compiling a pattern of this many bytes.
    pub fn allocation_bytes(pattern_len: usize) -> Option<usize> {
        pattern_len.checked_mul(size_of::<Unit>())
    }

    pub fn matches<E>(
        &self, subject: &[u8], mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut input = 0;
        let mut pattern = 0;
        let mut retry = None;
        let mut steps = 0usize;
        while input < subject.len() {
            if steps.is_multiple_of(256) {
                check()?;
            }
            steps += 1;
            let Some((_, width)) = decode_utf8(&subject[input..]) else { return Ok(false) };
            match self.units.get(pattern) {
                Some(Unit::Many) => {
                    pattern += 1;
                    retry = Some((pattern, input));
                    if pattern == self.units.len() {
                        return Ok(true);
                    }
                    continue;
                }
                Some(Unit::One) => {}
                Some(Unit::Literal(bytes, len)) if compare_no_pad(
                    self.collation, &bytes[..usize::from(*len)], &subject[input..input + width],
                ).is_eq() => {}
                _ => {
                    let Some((after_star, start)) = &mut retry else { return Ok(false) };
                    let Some((_, width)) = decode_utf8(&subject[*start..]) else { return Ok(false) };
                    *start += width;
                    input = *start;
                    pattern = *after_star;
                    continue;
                }
            }
            pattern += 1;
            input += width;
        }
        Ok(matches!(self.units[pattern..], [] | [Unit::Many]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    #[test]
    fn wildcards_follow_character_boundaries_and_escape_rules() {
        let matches = |pattern: &str, subject: &str| {
            LikePattern::compile(
                TextCollation::Utf8mb4GeneralCi, pattern.as_bytes(), Some(u32::from(b'\\')),
            ).unwrap().matches(subject.as_bytes(), || Ok::<_, Infallible>(())).unwrap()
        };
        assert!(matches(r"%cafe\_%", "CAFÉ_中"));
        assert!(!matches(r"%cafe\_%", "CAFÉX中"));
        assert!(matches("野_花", "野🙂花"));
        assert!(!matches("野_花", "野🙂🙂花"));
    }
}

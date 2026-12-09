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

//! Select the microblock rows or SSTable children intersecting a key range.

pub enum EndRule {
    DataRows,
    RawIndex { precise_key: bool },
    CachedIndex,
}

pub struct Range {
    pub rows: i64,
    pub left: Option<bool>,
    pub right: Option<bool>,
    pub end_rule: EndRule,
}

pub struct Start {
    pub index: i64,
    pub equal: bool,
    pub right_floor: i64,
    pub right_ceiling: i64,
}

pub struct End {
    pub index: i64,
    pub equal: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocateError<E> {
    Beyond,
    Invalid,
    Lookup(E),
}

pub trait RangeProbe {
    type Error;

    fn start(&mut self) -> Result<Start, Self::Error>;
    fn end(&mut self, start: i64, lower_bound: bool) -> Result<End, Self::Error>;
}

pub fn locate<P: RangeProbe>(
    range: Range,
    probe: &mut P,
) -> Result<(i64, i64), LocateError<P::Error>> {
    if range.rows < 0 {
        return Err(LocateError::Invalid);
    }
    if range.rows == 0 {
        return match range.end_rule {
            EndRule::CachedIndex if range.left.is_some() => Err(LocateError::Beyond),
            EndRule::CachedIndex => Ok((0, -1)),
            _ => Ok((-1, -1)),
        };
    }

    let (begin, floor, ceiling) = if let Some(inclusive) = range.left {
        let start = probe.start().map_err(LocateError::Lookup)?;
        if !(0..=range.rows).contains(&start.index) {
            return Err(LocateError::Invalid);
        }
        let begin = start
            .index
            .saturating_add(i64::from(start.equal && !inclusive));
        if begin >= range.rows {
            return Err(LocateError::Beyond);
        }
        (begin, start.right_floor, start.right_ceiling)
    } else {
        (0, 0, range.rows)
    };

    let end = if let Some(inclusive) = range.right {
        if floor < 0 || floor > ceiling || ceiling > range.rows {
            return Err(LocateError::Invalid);
        }
        let search_begin = begin.max(floor);
        let result = probe
            .end(search_begin, !inclusive)
            .map_err(LocateError::Lookup)?;
        if !(search_begin..=range.rows).contains(&result.index) {
            return Err(LocateError::Invalid);
        }
        let before_bound = match range.end_rule {
            EndRule::DataRows => true,
            EndRule::RawIndex { precise_key } => result.equal && inclusive && precise_key,
            EndRule::CachedIndex => false,
        };
        if before_bound || result.index == range.rows {
            if result.index == 0 {
                return Err(LocateError::Beyond);
            }
            result.index - 1
        } else {
            result.index
        }
    } else {
        range.rows - 1
    };
    Ok((begin, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Keys<'a>(&'a [i32]);

    impl RangeProbe for Keys<'_> {
        type Error = ();

        fn start(&mut self) -> Result<Start, ()> {
            let index = self.0.partition_point(|key| *key < 20);
            Ok(Start {
                index: index as i64,
                equal: self.0.get(index) == Some(&20),
                right_floor: index as i64,
                right_ceiling: self.0.len() as i64,
            })
        }

        fn end(&mut self, begin: i64, lower_bound: bool) -> Result<End, ()> {
            let tail = &self.0[begin as usize..];
            let offset = tail.partition_point(|key| *key < 40 || (!lower_bound && *key == 40));
            Ok(End {
                index: begin + offset as i64,
                equal: tail.contains(&40),
            })
        }
    }

    #[test]
    fn raw_and_cached_children_preserve_their_respective_end_key_rules() {
        let mut keys = Keys(&[10, 20, 30, 40, 50]);
        let range = |end_rule, left, right| Range {
            rows: 5,
            end_rule,
            left,
            right,
        };
        let raw = EndRule::RawIndex { precise_key: true };
        assert_eq!(
            locate(range(raw, Some(false), Some(true)), &mut keys),
            Ok((2, 3))
        );
        let prefix = EndRule::RawIndex { precise_key: false };
        assert_eq!(
            locate(range(prefix, Some(true), Some(true)), &mut keys),
            Ok((1, 4))
        );
        assert_eq!(
            locate(
                range(EndRule::CachedIndex, Some(false), Some(false)),
                &mut keys
            ),
            Ok((2, 3))
        );
        assert_eq!(
            locate(range(EndRule::DataRows, None, Some(false)), &mut keys),
            Ok((0, 2))
        );
    }
}

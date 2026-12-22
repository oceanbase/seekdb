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

//! Pair partitions by the key space they share. Every possible equality
//! must be local to a single pair, including values routed to DEFAULT.
use super::*;

struct Partners<'a> {
    active: [&'a [Tree]; 2],
    order: Vec<[usize; 2]>,
    left: Vec<Option<usize>>,
    right: Vec<Option<usize>>,
}

impl Partners<'_> {
    fn link(&mut self, i: usize, j: usize) -> bool {
        if self.active[0][i].leaves.is_empty() || self.active[1][j].leaves.is_empty() {
            return true;
        }
        if self.left[i].is_none() {
            self.order.push([i, j]);
        }
        *self.left[i].get_or_insert(j) == j && *self.right[j].get_or_insert(i) == i
    }

    fn lists(&mut self, a: &PartitionMap, b: &PartitionMap, preserve: [bool; 2]) -> Result<bool> {
        // A strict comparison never matches NULL. Use the non-null
        // values to prove partners even when both lists also accept NULL.
        let mut events = Vec::new();
        let mut nulls = [None, None];
        for (side, map) in [a, b].into_iter().enumerate() {
            for (i, (_, bound)) in map.items.iter().enumerate() {
                let Bound::List(values) = bound else { continue };
                for value in values {
                    if *value == Datum::Null {
                        nulls[side] = Some(i);
                    } else {
                        events.push((value, side, i));
                    }
                }
            }
        }
        let mut error = None;
        events.sort_unstable_by(|x, y| {
            a.orders[0].compare(x.0, y.0).unwrap_or_else(|e| {
                error = Some(e);
                Ordering::Equal
            })
        });
        if let Some(e) = error {
            return Err(e);
        }
        let defaults = [default(a), default(b)];
        let mut iter = events.into_iter().peekable();
        while let Some((value, side, i)) = iter.next() {
            let mut owners = defaults;
            owners[side] = Some(i);
            if let Some(&(next, other, j)) = iter.peek() {
                if a.orders[0].compare(value, next)?.is_eq() {
                    owners[other] = Some(j);
                    iter.next();
                }
            }
            if let [Some(i), Some(j)] = owners {
                if !self.link(i, j) {
                    return Ok(false);
                }
            }
        }
        // For outer joins a pair of as-yet unassigned NULL partitions
        // can emit their unmatched rows together.
        if preserve != [false, false] {
            if let [Some(i), Some(j)] = nulls {
                if self.left[i].is_none() && self.right[j].is_none() {
                    self.link(i, j);
                }
            }
        }
        Ok(true)
    }

    fn ranges(
        &mut self,
        a: &PartitionMap,
        b: &PartitionMap,
        interval: Option<(i64, i64)>,
    ) -> Result<bool> {
        // Sweep consecutive lower and upper bounds. At an endpoint the
        // old interval has already ended and the next one may start.
        let mut left = Ranges::new(a);
        let mut right = Ranges::new(b);
        while left.event().is_some() || right.event().is_some() {
            let order = match (left.event(), right.event()) {
                (Some(x), Some(y)) => a.compare(x, y)?,
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let start = if order.is_gt() {
                right.event()
            } else {
                left.event()
            };
            if !order.is_gt() {
                left.advance()?;
            }
            if !order.is_lt() {
                right.advance()?;
            }
            if let Some((lo, hi)) = interval {
                if matches!(start, Some([Datum::Number(n)]) if *n>hi) {
                    break;
                }
                if [left.event(), right.event()]
                    .iter()
                    .any(|e| matches!(e,Some([Datum::Number(n)]) if *n<=lo))
                {
                    continue;
                }
            }
            if let (Some(i), Some(j)) = (left.owner(), right.owner()) {
                if !self.link(i, j) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

struct Ranges<'a> {
    map: &'a PartitionMap,
    slot: usize,
    inside: bool,
    default: Option<usize>,
}

fn default(map: &PartitionMap) -> Option<usize> {
    map.default
        .and_then(|id| map.items.iter().position(|x| x.0 == id))
}

impl<'a> Ranges<'a> {
    fn new(map: &'a PartitionMap) -> Self {
        Self {
            map,
            slot: 0,
            inside: false,
            default: default(map),
        }
    }
    fn event(&self) -> Option<&'a [Datum]> {
        let (_, Bound::Range(lo, hi)) = self.map.items.get(self.slot)? else {
            return None;
        };
        Some(if self.inside { hi } else { lo })
    }
    fn owner(&self) -> Option<usize> {
        if self.inside {
            Some(self.slot)
        } else {
            self.default
        }
    }
    fn advance(&mut self) -> Result<()> {
        if self.inside {
            let end = self.event().ok_or(Error::InvalidCatalog)?;
            self.slot += 1;
            self.inside = false;
            if let Some(next) = self.event() {
                self.inside = self.map.compare(end, next)?.is_eq();
            }
        } else {
            self.inside = true;
        }
        Ok(())
    }
}

pub(super) fn pairs(
    a: &PartitionMap,
    b: &PartitionMap,
    bounds: query::PartitionJoinBounds,
    active: [&[Tree]; 2],
) -> Result<Option<Vec<[usize; 2]>>> {
    let query::PartitionJoinBounds { preserve, interval } = bounds;
    let mut pairs = Partners {
        active,
        order: vec![],
        left: vec![None; a.items.len()],
        right: vec![None; b.items.len()],
    };
    let unique = match a.strategy {
        Strategy::Range => pairs.ranges(a, b, interval)?,
        Strategy::List => pairs.lists(a, b, preserve)?,
        Strategy::Hash => false,
    };
    // The common default can own a prefix before the first range,
    // or values absent from both lists. A bounded inner join needs
    // this pair only if the prefix intersects its permitted interval.
    if let (Some(i), Some(j)) = (default(a), default(b)) {
        let prefix=interval.is_none_or(|(lo,_)| ![a,b].iter().any(|map|
            matches!(map.items.first(),Some((_,Bound::Range(start,_)))
                if matches!(start.as_slice(),[Datum::Min]) || matches!(start.as_slice(),[Datum::Number(n)] if *n<=lo))));
        if prefix && !pairs.link(i, j) {
            return Ok(None);
        }
    }
    if !unique
        || preserve[0]
            && pairs
                .left
                .iter()
                .zip(active[0])
                .any(|(p, t)| p.is_none() && !t.leaves.is_empty())
        || preserve[1]
            && pairs
                .right
                .iter()
                .zip(active[1])
                .any(|(p, t)| p.is_none() && !t.leaves.is_empty())
    {
        return Ok(None);
    }
    Ok(Some(pairs.order))
}

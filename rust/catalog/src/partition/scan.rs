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

//! A branch represents one conjunction. Only pass branches that matched a
//! parent to its children, so (a=1 AND b=2) OR (a=2 AND b=1) stays correlated.
use super::*;
use sql_types::postgres::Comparison;

#[derive(Clone, Default)]
pub struct ScanBranch<'a> {
    pub equal: Vec<Equality<'a>>,
    pub bounds: Vec<(RestrictionKey<'a>, ScanBound)>,
}

#[derive(Clone)]
pub enum ScanBound {
    Compare(Comparison, Datum),
    NotNull,
}

impl PartitionMap {
    pub(super) fn scan_children<'a>(
        &self,
        codec: &row_store::RowCodec,
        children: Vec<Class>,
        active: &[&'a ScanBranch<'a>],
        pending: &mut Vec<(Class, Vec<&'a ScanBranch<'a>>)>,
    ) -> Result<()> {
        if active.is_empty() {
            pending.extend(children.into_iter().rev().map(|child| (child, Vec::new())));
            return Ok(());
        }
        let mut selected = vec![Vec::new(); children.len()];
        for &branch in active {
            // Keep existing full-key hash and multicolumn prefix routing.
            let range = self.scan_range(codec, &branch.equal)?;
            let span = self.scan_span(codec, branch)?;
            let mut cursor = span.as_ref().map(|span| span.start);
            for index in range {
                if let (Some(span), Some(cursor)) = (&span, &mut cursor) {
                    if !span.intersects(&self.items[index].1, cursor)? {
                        continue;
                    }
                }
                selected[index].push(branch);
            }
        }
        pending.extend(
            children
                .into_iter()
                .zip(selected)
                .rev()
                .filter(|(_, branches)| !branches.is_empty()),
        );
        Ok(())
    }

    fn scan_span<'a>(
        &'a self,
        codec: &row_store::RowCodec,
        branch: &'a ScanBranch<'_>,
    ) -> Result<Option<Span<'a>>> {
        if self.strategy == Strategy::Hash
            || !matches!(
                self.orders.as_slice(),
                [KeyOrder::Native | KeyOrder::BlankPadded]
            )
        {
            return Ok(None);
        }
        let mut span = Span {
            order: &self.orders[0],
            start: Edge::before(&Datum::Min),
            end: Edge::before(&Datum::Max),
        };
        let mut constrained = false;
        for (key, bound) in &branch.bounds {
            if !key.matches(self, 0, codec) {
                continue;
            }
            constrained = true;
            if let ScanBound::Compare(comparison, value) = bound {
                span.restrict(*comparison, value)?;
            }
        }
        if !constrained {
            return Ok(None);
        }
        for (key, value) in &branch.equal {
            if key.matches(self, 0, codec) {
                span.restrict(Comparison::Eq, value)?;
            }
        }
        Ok(Some(span))
    }
}

// [start,end) with cuts immediately before or after a value. Integer cuts
// compare in a wider type so even a strict bound at i64::MAX cannot wrap.
#[derive(Clone, Copy)]
struct Edge<'a> {
    value: &'a Datum,
    after: bool,
}

impl<'a> Edge<'a> {
    fn before(value: &'a Datum) -> Self {
        Self {
            value,
            after: false,
        }
    }

    fn compare(self, other: Self, order: &KeyOrder) -> Result<Ordering> {
        if let (Datum::Number(a), Datum::Number(b)) = (self.value, other.value) {
            return Ok((i128::from(*a) + i128::from(self.after))
                .cmp(&(i128::from(*b) + i128::from(other.after))));
        }
        Ok(order
            .compare(self.value, other.value)?
            .then(self.after.cmp(&other.after)))
    }
}

struct Span<'a> {
    order: &'a KeyOrder,
    start: Edge<'a>,
    end: Edge<'a>,
}

impl<'a> Span<'a> {
    fn restrict(&mut self, comparison: Comparison, value: &'a Datum) -> Result<()> {
        use Comparison::*;
        if value == &Datum::Null {
            // Ordinary comparisons cannot be TRUE for NULL.
            self.end = self.start;
            return Ok(());
        }
        let before = Edge::before(value);
        let after = Edge { value, after: true };
        let start = match comparison {
            Gt => after,
            Eq | Ge => before,
            _ => self.start,
        };
        let end = match comparison {
            Lt => before,
            Eq | Le => after,
            _ => self.end,
        };
        if start.compare(self.start, self.order)?.is_gt() {
            self.start = start;
        }
        if end.compare(self.end, self.order)?.is_lt() {
            self.end = end;
        }
        Ok(())
    }

    fn intersects(&self, bound: &'a Bound, cursor: &mut Edge<'a>) -> Result<bool> {
        if !self.start.compare(self.end, self.order)?.is_lt() {
            return Ok(false);
        }
        match bound {
            Bound::List(values) => {
                for value in values {
                    if *value == Datum::Null {
                        continue;
                    }
                    let point = Edge::before(value);
                    if !point.compare(self.start, self.order)?.is_lt()
                        && point.compare(self.end, self.order)?.is_lt()
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Bound::Range(lower, upper) => {
                let lower = Edge::before(&lower[0]);
                let upper = Edge::before(&upper[0]);
                // RANGE children are sorted and disjoint. A gap before the end
                // of the query span can only be served by DEFAULT.
                if !lower.compare(*cursor, self.order)?.is_gt()
                    && upper.compare(*cursor, self.order)?.is_gt()
                {
                    *cursor = upper;
                }
                Ok(lower.compare(self.end, self.order)?.is_lt()
                    && upper.compare(self.start, self.order)?.is_gt())
            }
            Bound::Default => Ok(cursor.compare(self.end, self.order)?.is_lt()),
            Bound::Hash { .. } => unreachable!(),
        }
    }
}

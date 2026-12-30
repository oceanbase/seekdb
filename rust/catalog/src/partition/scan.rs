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
            let ordered = self
                .orders
                .iter()
                .all(|order| matches!(order, KeyOrder::Native | KeyOrder::BlankPadded));
            if self.strategy == Strategy::Range && ordered {
                self.scan_ranges(codec, branch, &mut selected)?;
                continue;
            }
            // Hash, list and special operator classes keep full-key routing.
            let range = self.scan_range(codec, &branch.equal)?;
            let list = self.strategy == Strategy::List && ordered;
            let span = list.then(|| self.key_span(codec, branch, 0)).transpose()?;
            for index in range {
                if let Some(span) = &span {
                    if span.empty()? {
                        break;
                    }
                    if let Bound::List(values) = &self.items[index].1 {
                        if !span.intersects_list(values)? {
                            continue;
                        }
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

    fn key_span<'a>(
        &'a self,
        codec: &row_store::RowCodec,
        branch: &'a ScanBranch<'_>,
        index: usize,
    ) -> Result<Span<'a>> {
        let mut span = Span {
            order: &self.orders[index],
            start: Edge::before(&Datum::Min),
            end: Edge::before(&Datum::Max),
            nullable: !matches!(self.sources[index], keys::Source::Slot(i) if codec.columns()[i].not_null_for_read),
            null_only: false,
        };
        for (key, bound) in &branch.bounds {
            if !key.matches(self, index, codec) {
                continue;
            }
            span.nullable = false;
            if let ScanBound::Compare(comparison, value) = bound {
                span.restrict(*comparison, value)?;
            }
        }
        for (key, value) in &branch.equal {
            if !key.matches(self, index, codec) {
                continue;
            }
            if *value == Datum::Null {
                span.null_only = true;
            } else if !self.equality_in_domain(index, value) {
                span.end = span.start;
            } else {
                span.nullable = false;
                span.restrict(Comparison::Eq, value)?;
            }
        }
        Ok(span)
    }

    fn scan_ranges<'a>(
        &self,
        codec: &row_store::RowCodec,
        branch: &'a ScanBranch<'a>,
        selected: &mut [Vec<&'a ScanBranch<'a>>],
    ) -> Result<()> {
        let mut spans = Vec::with_capacity(self.orders.len());
        for index in 0..self.orders.len() {
            let span = self.key_span(codec, branch, index)?;
            if span.empty()? {
                return Ok(());
            }
            spans.push(span);
        }
        // A NULL in any key routes exclusively to DEFAULT. Otherwise take
        // the lexicographic envelope of the per-column restrictions.
        let null_only = spans.iter().any(|span| span.null_only);
        let mut gap = spans.iter().any(|span| span.nullable);
        let mut covered_to: Option<&[Datum]> = None;
        for ((_, bound), slots) in self.items.iter().zip(selected) {
            match bound {
                Bound::Range(lower, upper) => {
                    if null_only
                        || !compare_endpoint(&spans, true, upper)?.is_lt()
                        || !compare_endpoint(&spans, false, lower)?.is_gt()
                    {
                        continue;
                    }
                    // Sorted, disjoint ranges cover the envelope only when
                    // the first starts early enough and every pair touches.
                    if !gap {
                        gap = match covered_to {
                            Some(last) => self.compare(last, lower)?.is_lt(),
                            None => compare_endpoint(&spans, true, lower)?.is_lt(),
                        };
                        covered_to = Some(upper);
                    }
                    slots.push(branch);
                }
                Bound::Default => {
                    if gap
                        || match covered_to {
                            Some(last) => compare_endpoint(&spans, false, last)?.is_gt(),
                            None => true,
                        }
                    {
                        slots.push(branch);
                    }
                }
                _ => return Err(Error::InvalidCatalog),
            }
        }
        Ok(())
    }
}

// At a strict non-final key, the suffix cannot tighten that endpoint.
// (a > 1) starts at (1, MAXVALUE, ...), (a < 1) ends at (1, MINVALUE, ...).
// Sentinels repeat to the end of a valid partition bound.
fn compare_endpoint(spans: &[Span<'_>], start: bool, bound: &[Datum]) -> Result<Ordering> {
    for (index, span) in spans.iter().enumerate() {
        let edge = if start { span.start } else { span.end };
        if index + 1 == spans.len() {
            return edge.compare(Edge::before(&bound[index]), span.order);
        }
        let cmp = span.order.compare(edge.value, &bound[index])?;
        if !cmp.is_eq() || matches!(edge.value, Datum::Min | Datum::Max) {
            return Ok(cmp);
        }
        if edge.after == start {
            let suffix = if start { &Datum::Max } else { &Datum::Min };
            return spans[index + 1].order.compare(suffix, &bound[index + 1]);
        }
    }
    Err(Error::InvalidCatalog)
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
    nullable: bool,
    null_only: bool,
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

    fn empty(&self) -> Result<bool> {
        Ok(self.null_only && !self.nullable || !self.start.compare(self.end, self.order)?.is_lt())
    }

    fn intersects_list(&self, values: &[Datum]) -> Result<bool> {
        for value in values {
            if *value == Datum::Null {
                if self.nullable {
                    return Ok(true);
                }
            } else if !self.null_only {
                let point = Edge::before(value);
                if !point.compare(self.start, self.order)?.is_lt()
                    && point.compare(self.end, self.order)?.is_lt()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

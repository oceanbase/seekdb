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

//! Ordering is by subtype value, then by the side and inclusivity of the bound.
//! An exclusive end precedes the value, an exclusive start follows it.
use super::Range::{self, Empty, Span};
use std::{
    cmp::Ordering,
    ops::Bound::{self, Excluded, Included, Unbounded},
};

fn cmp<T: Ord>(a: &Bound<T>, lower_a: bool, b: &Bound<T>, lower_b: bool) -> Ordering {
    let rank = |v: &Bound<T>, lower| match v {
        Excluded(_) if lower => 1,
        Excluded(_) => -1,
        _ => 0,
    };
    match (a, b) {
        (Unbounded, Unbounded) => lower_b.cmp(&lower_a),
        (Unbounded, _) => {
            if lower_a {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Unbounded) => {
            if lower_b {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Included(x) | Excluded(x), Included(y) | Excluded(y)) => x
            .cmp(y)
            .then_with(|| rank(a, lower_a).cmp(&rank(b, lower_b))),
    }
}

impl<T: Ord> Ord for Range<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Empty, Empty) => Ordering::Equal,
            (Empty, _) => Ordering::Less,
            (_, Empty) => Ordering::Greater,
            (Span { lower: a, upper: b }, Span { lower: c, upper: d }) => {
                cmp(a, true, c, true).then_with(|| cmp(b, false, d, false))
            }
        }
    }
}
impl<T: Ord> PartialOrd for Range<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: Ord> Range<T> {
    pub fn is_empty(&self) -> bool {
        matches!(self, Empty)
    }
    pub fn before(&self, other: &Self) -> bool {
        matches!((self,other),(Span{upper,..},Span{lower,..}) if cmp(upper,false,lower,true).is_lt())
    }
    pub fn overlaps(&self, other: &Self) -> bool {
        !self.is_empty() && !other.is_empty() && !self.before(other) && !other.before(self)
    }
    pub fn contains(&self, other: &Self) -> bool {
        other.is_empty()
            || matches!((self,other),(Span{lower:a,upper:b},Span{lower:c,upper:d})
            if !cmp(a,true,c,true).is_gt() && !cmp(b,false,d,false).is_lt())
    }
    pub fn overleft(&self, other: &Self) -> bool {
        matches!((self,other),(Span{upper:a,..},Span{upper:b,..}) if !cmp(a,false,b,false).is_gt())
    }
    pub fn overright(&self, other: &Self) -> bool {
        matches!((self,other),(Span{lower:a,..},Span{lower:b,..}) if !cmp(a,true,b,true).is_lt())
    }
    pub fn adjacent(&self, other: &Self) -> bool {
        let touches = |a: &Bound<T>, b: &Bound<T>| matches!((a,b),(Included(x),Excluded(y)) | (Excluded(x),Included(y)) if x==y);
        matches!((self,other),(Span{lower:a,upper:b},Span{lower:c,upper:d}) if touches(b,c)||touches(d,a))
    }
}

fn flip<T: Clone>(b: &Bound<T>) -> Bound<T> {
    match b {
        Included(v) => Excluded(v.clone()),
        Excluded(v) => Included(v.clone()),
        Unbounded => Unbounded,
    }
}
impl<T: Ord + Clone> Range<T> {
    pub fn hull(&self, other: &Self) -> Self {
        match (self, other) {
            (Empty, _) => other.clone(),
            (_, Empty) => self.clone(),
            (Span { lower: a, upper: b }, Span { lower: c, upper: d }) => Span {
                lower: if self.overright(other) { c } else { a }.clone(),
                upper: if self.overleft(other) { d } else { b }.clone(),
            },
        }
    }
    pub fn intersection(&self, other: &Self) -> Self {
        match (self, other) {
            (Span { lower: a, upper: b }, Span { lower: c, upper: d }) if self.overlaps(other) => {
                Span {
                    lower: if self.overright(other) { a } else { c }.clone(),
                    upper: if self.overleft(other) { b } else { d }.clone(),
                }
            }
            _ => Empty,
        }
    }
    pub fn subtract(&self, other: &Self) -> Vec<Self> {
        let (Span { lower: a, upper: b }, Span { lower: c, upper: d }) = (self, other) else {
            return if self.is_empty() {
                vec![]
            } else {
                vec![self.clone()]
            };
        };
        if !self.overlaps(other) {
            return vec![self.clone()];
        }
        let mut out = Vec::new();
        if !self.overright(other) {
            out.push(Span {
                lower: a.clone(),
                upper: flip(c),
            })
        }
        if !self.overleft(other) {
            out.push(Span {
                lower: flip(d),
                upper: b.clone(),
            })
        }
        out
    }

    /// A multirange is a sorted sequence of nonempty, disjoint, nonadjacent spans.
    pub fn normalize(mut spans: Vec<Self>) -> Vec<Self> {
        spans.retain(|r| !r.is_empty());
        spans.sort();
        let mut result: Vec<Self> = Vec::new();
        for span in spans {
            if let Some(last) = result
                .last_mut()
                .filter(|r| r.overlaps(&span) || r.adjacent(&span))
            {
                *last = last.hull(&span);
            } else {
                result.push(span)
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn r(v: &str) -> Range<String> {
        crate::postgres::range::parse_range(v).unwrap()
    }
    #[test]
    fn touching_bounds_and_holes() {
        let a = r("[a,b)");
        assert!(a.before(&r("[b,c]")));
        assert!(a.adjacent(&r("[b,c]")));
        assert!(!a.adjacent(&r("(b,c]")));
        assert_eq!(r("[a,b]").intersection(&r("[b,c)")), r("[b,b]"));
        assert_eq!(r("(,)").subtract(&r("[a,b)")), vec![r("(,a)"), r("[b,)")]);
    }
    #[test]
    fn multirange_union_is_canonical() {
        assert_eq!(
            Range::normalize(vec![r("[d,)"), r("[b,d)"), Empty, r("[a,b)"), r("(,a)")]),
            vec![r("(,)")]
        );
        assert_eq!(
            Range::normalize(vec![r("(a,)"), r("(,a)")]),
            vec![r("(,a)"), r("(a,)")]
        );
        assert!(r("empty").contains(&Empty));
    }
}

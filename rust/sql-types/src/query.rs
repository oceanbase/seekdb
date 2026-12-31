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

//! Logical SQL types shared by binders and scalar execution.

//! Query operator and option identities shared by SQL compilation stages.

/// The operator family used for comparison, independently of direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SortComparison {
    #[default]
    Default,
    TextPattern,
    RecordImage,
}

/// GROUP BY multiplies factors and combines alternatives within a factor.
/// Keep the GROUPING SETS wrapper even when it has just one alternative.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupingFactor<T> {
    pub explicit_sets: bool,
    pub elements: Vec<GroupingElement<T>>,
}

/// A tuple is a width in the parser and a list of key indices after binding.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum GroupingElement<T> {
    Simple(T),
    Rollup(Vec<T>),
    Cube(Vec<T>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FrameUnit {
    Rows,
    Range,
    Groups,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FrameExclusion {
    #[default]
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FrameBound {
    CurrentRow,
    UnboundedPreceding,
    UnboundedFollowing,
    Preceding,
    Following,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FrameIntervalUnit {
    Absent,
    Microsecond,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    SecondMicrosecond,
    MinuteMicrosecond,
    MinuteSecond,
    HourMicrosecond,
    HourSecond,
    HourMinute,
    DayMicrosecond,
    DaySecond,
    DayMinute,
    DayHour,
    YearMonth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FulltextMode {
    Natural,
    NaturalExpansion,
    Boolean,
    Expansion,
    Phrase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonColumnKind {
    Ordinality,
    Exists,
    Value,
    Nested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleMethod {
    Row,
    Block,
    Hybrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleScope {
    All,
    Base,
    Incremental,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SetOperator {
    None,
    Union,
    UnionAll,
    Intersect,
    Except,
    IntersectAll,
    ExceptAll,
}

impl SetOperator {
    pub fn command(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Union => "Union",
            Self::UnionAll => "Union All",
            Self::Intersect => "Intersect",
            Self::IntersectAll => "Intersect All",
            Self::Except => "Except",
            Self::ExceptAll => "Except All",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy)]
pub enum CursorMotion {
    Traverse(i64),
    Relative(i64),
    Absolute(i64),
}

/// The caller owns the policy and the diagnostic for names that may
/// designate either a SQL column or an external parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameConflict<'a> {
    PreferParameter,
    PreferColumn,
    Error(&'a str),
}

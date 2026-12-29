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

//! Append-only alternatives for a single search. Result identities are
//! local to the search. A parent records concrete inputs, never a mutable
//! pointer to the current winner of an equivalence class.

#[derive(Clone, Copy, Default)]
pub(crate) struct Estimate {
    pub cost: f64,
    pub rows: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResultId(pub usize);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathId(usize);

/// The result of an Order node owns the entire typed key list. A child can
/// borrow its identity only after checking the exact ordering requested.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OrderId(pub ResultId);

/// A parameter is a column of a binding in the enclosing lexical scope.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Properties {
    pub order: Option<OrderId>,
    pub parallel: bool,
    pub rewindable: bool,
    pub outer: Vec<OuterColumn>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OuterColumn {
    pub levels: usize,
    pub relation: Option<query::RelationIndex>,
    pub column: query::ColumnIdentity,
}

/// One lexical row shared by its probe inputs. Even an empty row
/// consumes a level. Projection ordinals occupy a separate namespace.
pub(crate) struct OuterFrame {
    pub parent: Option<std::rc::Rc<OuterFrame>>,
    pub columns: Vec<OuterColumn>,
    pub outputs: usize,
}

impl OuterFrame {
    pub fn contains(&self, column: &OuterColumn) -> bool {
        if column.levels == 0 {
            return false;
        }
        let mut frame = self;
        for _ in 1..column.levels {
            let Some(parent) = frame.parent.as_deref() else { return false; };
            frame = parent;
        }
        if column.relation.is_none() {
            return matches!(column.column, query::ColumnIdentity::Output(index) if index.0 < frame.outputs);
        }
        frame.columns.contains(&OuterColumn { levels: 1, ..*column })
    }
}

pub(crate) struct Request<'a> {
    pub result: ResultId,
    pub order: Option<OrderId>,
    pub allow_parallel: bool,
    pub rewindable: bool,
    pub available: Option<&'a OuterFrame>,
    pub row_goal: Option<u64>,
    pub tolerance: f64,
}

impl Request<'_> {
    pub fn serial(result: ResultId) -> Self {
        Self {
            result,
            order: None,
            allow_parallel: false,
            rewindable: false,
            available: None,
            row_goal: None,
            tolerance: 1.,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) enum Inputs {
    #[default]
    None,
    One(PathId),
    Pair(PathId, PathId),
    Many(Vec<PathId>),
}

impl Inputs {
    pub fn push(&mut self, id: PathId) {
        *self = match std::mem::take(self) {
            Self::None => Self::One(id),
            Self::One(first) => Self::Pair(first, id),
            Self::Pair(first, second) => Self::Many(vec![first, second, id]),
            Self::Many(mut ids) => {
                ids.push(id);
                Self::Many(ids)
            }
        };
    }

    pub fn get(&self, index: usize) -> Option<PathId> {
        match (self, index) {
            (Self::One(id) | Self::Pair(id, _), 0) | (Self::Pair(_, id), 1) => Some(*id),
            (Self::Many(ids), _) => ids.get(index).copied(),
            _ => None,
        }
    }
}

/// Rule-only decisions have no cardinality or cost. Never let an unknown
/// cost compete as a free alternative with a measured one.
#[derive(Clone, Copy)]
pub(crate) enum Cost {
    Rule,
    Estimated { startup: f64, total: Estimate },
}

impl Cost {
    pub fn estimate(self) -> Option<Estimate> {
        match self {
            Self::Estimated { total, .. } => Some(total),
            Self::Rule => None,
        }
    }

    fn score(self, goal: Option<u64>) -> Option<f64> {
        let Self::Estimated { startup, total } = self else {
            return None;
        };
        let fraction = match goal {
            Some(n) if total.rows > n as f64 => n as f64 / total.rows,
            _ => 1.,
        };
        Some(startup + (total.cost - startup) * fraction)
    }
}

pub(crate) struct Path<S> {
    pub result: ResultId,
    pub inputs: Inputs,
    pub strategy: S,
    pub properties: Properties,
    pub cost: Cost,
}

impl<S> Path<S> {
    pub fn satisfies(&self, request: &Request<'_>) -> bool {
        let delivered = &self.properties;
        self.result == request.result
            && (request.order.is_none() || request.order == delivered.order)
            && (request.allow_parallel || !delivered.parallel)
            && (!request.rewindable || delivered.rewindable)
            && delivered
                .outer
                .iter()
                .all(|column| request.available.is_some_and(|frame| frame.contains(column)))
    }
}

pub(crate) struct Paths<S> {
    entries: Vec<Path<S>>,
}

impl<S> Paths<S> {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    pub fn add(&mut self, path: Path<S>) -> PathId {
        let id = PathId(self.entries.len());
        self.entries.push(path);
        id
    }

    pub fn get(&self, id: PathId) -> &Path<S> {
        &self.entries[id.0]
    }

    /// Keep the first feasible path on a tie. Callers supply the old
    /// winner first when incrementally extending a frontier.
    pub fn choose(
        &self,
        request: &Request<'_>,
        candidates: impl IntoIterator<Item = PathId>,
    ) -> Option<PathId> {
        candidates
            .into_iter()
            .filter(|id| self.get(*id).satisfies(request))
            .reduce(|old, new| {
                let score = |id| self.get(id).cost.score(request.row_goal);
                match (score(old), score(new)) {
                    (Some(previous), Some(next))
                        if next.is_finite() && next * request.tolerance < previous =>
                    {
                        new
                    }
                    _ => old,
                }
            })
    }

    pub fn take_strategy(&mut self, id: PathId) -> S
    where
        S: Default,
    {
        std::mem::take(&mut self.entries[id.0].strategy)
    }
}

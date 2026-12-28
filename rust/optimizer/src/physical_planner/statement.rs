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

//! Statement output policy. Check the actual winning child paths before
//! extraction. The debug worker cannot access session state or local tables.
use super::{
    OrderStrategy,
    join::{JoinStrategy, fractional::Choice},
    scan::{AccessMethod, IndexKey},
    search::Step,
    set::SetMethod,
};
use crate::{
    LogicalOperator, Statistics,
    path::{PathId, Paths},
};
use query::Expr;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Statement {
    #[default]
    Local,
    Empty,
    SingleCopy,
}

pub(super) fn choose<C: Statistics>(
    catalog: &C,
    root: &LogicalOperator<'_>,
    paths: &Paths<Step>,
    path: PathId,
    empty: bool,
    allow_worker: bool,
) -> Statement {
    if empty {
        Statement::Empty
    } else if allow_worker && catalog.debug_worker() && safe(catalog, root, paths, path) {
        Statement::SingleCopy
    } else {
        Statement::Local
    }
}

fn safe<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    paths: &Paths<Step>,
    path: PathId,
) -> bool {
    use LogicalOperator::*;
    let path = paths.get(path);
    let child = |node: &LogicalOperator<'_>, index| {
        path.inputs
            .get(index)
            .is_some_and(|id| safe(catalog, node, paths, id))
    };
    match (node, &path.strategy) {
        (Limit { input, .. }, _) | (Order { input, .. }, Step::Order(OrderStrategy::Input)) => {
            child(input, 0)
        }
        (Project { input, columns, .. }, _) => {
            columns.iter().all(|field| {
                matches!(
                    &field.expression,
                    Expr::Column(_)
                        | Expr::SignedInteger { .. }
                        | Expr::UnsignedInteger { .. }
                        | Expr::Null
                        | Expr::Boolean(_)
                        | Expr::OutputRef { .. }
                )
            }) && child(input, 0)
        }
        (Set { branches, .. }, Step::Set(set)) => {
            !branches.is_empty()
                && matches!(set.method, SetMethod::Append | SetMethod::MergeAppend)
                && branches
                    .iter()
                    .enumerate()
                    .all(|(index, (branch, _))| child(branch, index))
        }
        (Join { left, right, .. }, Step::Join(join)) => {
            matches!(&join.method, JoinStrategy::Partitioned(plan)
                if matches!(plan.choice, Choice::Lookup | Choice::Hash))
                && child(left, 0)
                && child(right, 1)
        }
        (
            Scan {
                table, lock: None, ..
            },
            Step::Scan(scan),
        ) if scan.gather.is_none() && catalog.worker_source(table) => match &scan.access {
            AccessMethod::Base(values::PrimaryKeySelection::Full) => true,
            AccessMethod::Index {
                value: IndexKey::Tuple(search),
                ..
            } => search.bound.is_empty() && !search.bitmap,
            _ => false,
        },
        _ => false,
    }
}

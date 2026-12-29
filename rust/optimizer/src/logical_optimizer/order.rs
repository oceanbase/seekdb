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

//! Remove ordering requirements that cannot break a tie.

use super::PlanRule;
use super::predicate::{column, comparison};
use crate::{LogicalOperator, Unsupported};
use query::{Comparison, Expr};
use sql_types::query::SortComparison;
use std::collections::BTreeSet;

pub struct SimplifyOrder;

impl PlanRule for SimplifyOrder {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        let LogicalOperator::Order { input, keys, .. } = node else {
            return Ok(());
        };
        // DISTINCT ON owns a key prefix. Windows and set operations can
        // also have their own ordering contracts.
        let LogicalOperator::Project { input, columns, .. } = input.as_ref() else {
            return Ok(());
        };
        if keys.len() < 2
            || !columns
                .iter()
                .all(|c| matches!(c.expression, Expr::Column(_)))
        {
            return Ok(());
        }
        let filters = match input.as_ref() {
            LogicalOperator::Scan { .. } => &[][..],
            LogicalOperator::Filter { input, predicates }
                if matches!(**input, LogicalOperator::Scan { .. }) =>
            {
                predicates
            }
            _ => return Ok(()),
        };
        let mut known: BTreeSet<_> = filters
            .iter()
            .filter_map(comparison)
            .filter(|cmp| cmp.op == Comparison::Eq)
            .map(|cmp| cmp.column)
            .collect();

        // The first occurrence determines direction and NULL placement.
        // Leave one key if all are fixed, since FETCH WITH TIES needs it.
        let mut remaining = keys.len();
        keys.retain(|key| {
            if remaining == 1 || key.comparison != SortComparison::Default {
                return true;
            }
            let expr = match &key.expression {
                Expr::OutputRef { index, .. } => columns.get(index.0).map(|c| &c.expression),
                expr => Some(expr),
            };
            if expr.and_then(column).is_some_and(|id| !known.insert(id)) {
                remaining -= 1;
                return false;
            }
            true
        });
        Ok(())
    }
}

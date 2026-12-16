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

//! Transaction ownership for side effects in an expanded query tree.
use crate::{Expr, Predicate, Query, RangeTableEntry, SetInput, Source};
use sql_types::postgres::routines::Implementation;

impl Expr {
    fn requires_transaction(&self) -> bool {
        matches!(self, Self::Call { sql: Some(def), .. } if matches!(def.body, crate::FunctionBody::Block { .. }))
            || matches!(self, Self::Call { function, .. }
            if matches!(function.implementation(), Some(Implementation::NextValue |
                Implementation::Session(sql_types::postgres::routines::SessionFunction::CurrentXactId |
                    sql_types::postgres::routines::SessionFunction::CurrentValue |
                    sql_types::postgres::routines::SessionFunction::SetValue |
                    sql_types::postgres::routines::SessionFunction::SequenceData |
                    sql_types::postgres::routines::SessionFunction::SequenceLastValue |
                    sql_types::postgres::routines::SessionFunction::LastValue))))
            || self.any_operand(Self::requires_transaction)
    }
}

impl Query<'_> {
    pub fn requires_transaction(&self) -> bool {
        let condition = |test: &Predicate| test.any_operand(Expr::requires_transaction);
        self.projection
            .iter()
            .any(|col| col.expression.requires_transaction())
            || self.filter.iter().chain(&self.having).any(condition)
            || self.sources.nodes.iter().any(|(_, source)| {
                matches!(source,
                Source::Join { conditions, .. } if conditions.iter().any(condition))
            })
            || self
                .order
                .iter()
                .chain(self.grouping.iter().flat_map(|g| &g.keys))
                .any(|key| key.expression.requires_transaction())
            || self.limit.as_ref().is_some_and(|limit| {
                limit.count.expression.requires_transaction()
                    || limit
                        .offset
                        .as_ref()
                        .is_some_and(|v| v.expression.requires_transaction())
            })
            || self.subqueries.iter().any(Self::requires_transaction)
            || self
                .common_tables
                .iter()
                .any(|cte| cte.query.requires_transaction())
            || self.relations.iter().any(|entry| match entry {
                RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                    query.requires_transaction()
                }
                RangeTableEntry::Values { cells, .. } => {
                    cells.iter().any(Expr::requires_transaction)
                }
                RangeTableEntry::Generator { argument, .. } => argument.requires_transaction(),
                _ => false,
            })
            || self.set.as_ref().is_some_and(|set| match &set.input {
                SetInput::Compound(branches) => branches
                    .iter()
                    .any(|branch| branch.query.requires_transaction()),
                SetInput::Recursive(branches) => branches.iter().any(Self::requires_transaction),
                SetInput::Values { rows, .. } => rows.iter().any(Expr::requires_transaction),
            })
    }
}

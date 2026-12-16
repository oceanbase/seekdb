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

//! Transaction needs and procedure calls in an expanded query tree.
use crate::{Expr, Function, Query, RangeTableEntry, SetInput, Source};
use sql_types::postgres::routines::Implementation;
use sql_types::Oid;
use std::collections::BTreeSet;

impl Expr {
    /// A procedure mentioned as a regproc constant is a dependency, not a
    /// call. Only invoked procedures need EXECUTE from the statement's role.
    pub fn called_function(&self) -> Option<Oid> {
        let Self::Call {
            function,
            operands,
            return_type,
            ..
        } = self
        else {
            return None;
        };
        match *function {
            Function::Procedure(p) | Function::ArrayComparison { procedure: p, .. } => Some(p.oid),
            Function::Sql { oid, .. } => Some(oid),
            Function::Cast | Function::AssignmentCast => {
                let from = operands.first()?.try_return_type()?.base_type().builtin()?;
                let to = return_type.base_type().builtin()?;
                sql_types::postgres::routines::builtin_cast_function(from, to)
            }
            _ => None,
        }
    }

    pub fn called_functions(&self) -> BTreeSet<Oid> {
        let mut calls = BTreeSet::new();
        self.collect_functions(&mut calls);
        calls
    }

    fn collect_functions(&self, calls: &mut BTreeSet<Oid>) {
        if let Some(oid) = self.called_function() {
            calls.insert(oid);
        }
        if let Self::Call { sql: Some(def), .. } = self {
            if let crate::FunctionBody::Expression(body) = &def.body {
                body.collect_functions(calls);
            }
        }
        self.any_operand(|expr| {
            expr.collect_functions(calls);
            false
        });
    }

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
        self.any_root(&mut Expr::requires_transaction)
    }

    pub fn called_functions(&self) -> BTreeSet<Oid> {
        let mut calls = BTreeSet::new();
        self.any_root(&mut |expr| {
            expr.collect_functions(&mut calls);
            false
        });
        calls
    }

    fn any_root(&self, test: &mut impl FnMut(&Expr) -> bool) -> bool {
        self.projection
            .iter()
            .any(|col| test(&col.expression))
            || self.filter.iter().chain(&self.having).any(|p| p.any_operand(&mut *test))
            || self.sources.nodes.iter().any(|(_, source)| {
                matches!(source,
                Source::Join { conditions, .. } if conditions.iter().any(|p| p.any_operand(&mut *test)))
            })
            || self
                .order
                .iter()
                .chain(self.grouping.iter().flat_map(|g| &g.keys))
                .any(|key| test(&key.expression))
            || self.limit.as_ref().is_some_and(|limit| {
                test(&limit.count.expression)
                    || limit
                        .offset
                        .as_ref()
                        .is_some_and(|v| test(&v.expression))
            })
            || self.subqueries.iter().any(|q| q.any_root(test))
            || self
                .common_tables
                .iter()
                .any(|cte| cte.query.any_root(test))
            || self.relations.iter().any(|entry| match entry {
                RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                    query.any_root(test)
                }
                RangeTableEntry::Values { cells, .. } => {
                    cells.iter().any(&mut *test)
                }
                RangeTableEntry::Generator { argument, .. } => test(argument),
                _ => false,
            })
            || self.set.as_ref().is_some_and(|set| match &set.input {
                SetInput::Compound(branches) => branches
                    .iter()
                    .any(|branch| branch.query.any_root(test)),
                SetInput::Recursive(branches) => branches.iter().any(|q| q.any_root(test)),
                SetInput::Values { rows, .. } => rows.iter().any(&mut *test),
            })
    }
}

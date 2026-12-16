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

use crate::{ColumnRef, Expr, Var};
use std::{collections::BTreeMap, sync::Arc};

/// User objects in a virtual expression would be invoked by readers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VirtualDependency {
    Function,
    Type,
}

impl Expr {
    /// Visit the bound call itself before any inlining or expansion.
    pub fn virtual_dependency(&self) -> Option<VirtualDependency> {
        if matches!(self, Self::Call { function: crate::Function::Sql { .. }, .. }) {
            return Some(VirtualDependency::Function);
        }
        if self.try_return_type().is_some_and(|ty| !ty.is_null() && !ty.oid().is_builtin()) {
            return Some(VirtualDependency::Type);
        }
        let mut found = None;
        self.any_operand(|input| {
            found = input.virtual_dependency();
            found.is_some()
        });
        found
    }
}

/// Bound once per relation revision. Keys are local column identities, never
/// SQL ordinals. A virtual expression may refer only to ordinary columns.
#[derive(Clone, Default)]
pub struct VirtualColumns(Option<Arc<BTreeMap<u64, Expr>>>);

impl VirtualColumns {
    pub fn new(values: BTreeMap<u64, Expr>) -> Self {
        Self((!values.is_empty()).then(|| Arc::new(values)))
    }

    pub fn expression(&self, id: u64) -> Option<&Expr> {
        self.0.as_ref()?.get(&id)
    }

    pub fn contains(&self, id: u64) -> bool {
        self.expression(id).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub fn expand(&self, var: Var, levels: usize) -> Option<Expr> {
        let mut expression = self.expression(var.catalog_id()?.0)?.clone();
        // Generation expressions are bound in a single-table scope. A join
        // alias or correlated subquery may reference that table in any slot.
        if var.relation.0 != 0 || levels != 0 {
            expression.substitute_columns(&mut |mut input, _| {
                input.relation = var.relation;
                let value = ColumnRef::Column(input);
                Some(if levels == 0 {
                    Expr::Column(value)
                } else {
                    Expr::OuterColumn { levels, value }
                })
            });
        }
        Some(expression)
    }

    pub fn expand_row(&self, expression: &mut Expr) {
        if !self.is_empty() {
            expression.substitute_columns(&mut |v, levels| self.expand(v, levels));
        }
    }
}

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

//! Transform related query blocks while range and output identities are in scope.

use crate::logical_plan::scope::{Operand, Scope};
use query::{Expr};

mod exists;
mod lateral;
mod product;

/// An inline view retains its physical output width. Do not evaluate an
/// invalidated attribute just to fill a slot the consumer never reads.
fn discard_unused_attributes(block: &mut Scope<'_>) {
    use query::{ColumnIdentity, ColumnRef};
    let stale = |e: &Expr| matches!(e, Expr::Column(ColumnRef::Column(v))
        if matches!(v.identity, ColumnIdentity::Stale { .. }));
    for entry in &mut block.input.operands {
        let Operand::View { referenced, query, .. } = entry else { continue };
        if !query.order.is_empty() || query.group.is_some() || query.output.distinct { continue; }
        for (i, target) in query.output.columns.iter_mut().enumerate() {
            if stale(&target.expression) && !referenced.contains(&(i as u64 + 1)) {
                let Some(ty) = target.sql_type.clone() else { continue };
                target.expression = Expr::Call {
                    function: query::Function::Cast, sql: None, operands: Box::new([Expr::Null]),
                    return_type: ty, nullable: true,
                };
            }
        }
    }
}

pub(super) fn rewrite(block: &mut Scope<'_>) {
    discard_unused_attributes(block);
    for child in block.nested() {
        rewrite(child);
    }
    for relation in &mut block.input.operands {
        if let Operand::Derived { query, .. } | Operand::View { query, .. } = relation {
            rewrite(query);
        }
    }
    exists::lift(block);
    lateral::pull_up(block);
    product::lift(block);
}

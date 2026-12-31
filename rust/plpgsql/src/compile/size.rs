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

//! Estimate the allocations retained by an immutable program on admission.
//! Include container capacity. Inline fields are part of the parent already.
//! Shared labels and expression text are conservatively counted per reference.

use super::*;
use crate::syntax::CursorDirection;

fn storage<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

fn tree<K, V>(map: &BTreeMap<K, V>) -> usize {
    // BTreeMap exposes no capacity. Allow for partially filled nodes.
    if map.is_empty() { 0 } else { (2 * map.len()).max(11) * size_of::<(K, V, usize)>() }
}

impl Program {
    pub(crate) fn retained_bytes(&self) -> usize {
        let ns = &self.namespace;
        size_of::<Self>() + storage(&self.outputs) + storage(&self.expression_uses)
            + self.type_names.as_ref().map_or(0, |names| {
                storage(names) + names.iter().map(|(s, _)| s.capacity()).sum::<usize>()
            })
            + storage(&ns.bindings) + storage(&ns.refnames) + storage(&ns.types)
            + ns.bindings.iter().map(|b| {
                b.name.capacity() + b.label.as_ref().map_or(0, |s| s.len() + 2 * size_of::<usize>())
            }).sum::<usize>()
            + storage(&ns.shadows) + ns.shadows.iter().map(|(s, _)| s.capacity()).sum::<usize>()
            + tree(&ns.not_null) + ns.not_null.values().map(String::capacity).sum::<usize>()
            + tree(&ns.declared) + tree(&ns.layouts)
            + ns.layouts.values().map(|fields| {
                storage(fields) + fields.iter().flatten().map(|(s, _)| s.capacity()).sum::<usize>()
            }).sum::<usize>()
            + ns.constants.len() * 2 * size_of::<usize>()
            + tree(&ns.cursors) + ns.cursors.values().map(|c| {
                c.parameters.heap_bytes() + c.query.heap_bytes()
            }).sum::<usize>()
            + self.root.heap_bytes()
    }
}

impl Expression {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.sql.len() + 2 * size_of::<usize>()
            + self.assignment.as_ref().map_or(0, |s| s.len())
            + self.row.as_ref().map_or(0, storage)
            + self.variable.as_ref().and_then(|(_, s)| s.as_ref()).map_or(0, String::capacity)
    }
}

fn optional(expr: &Option<Expression>) -> usize {
    expr.as_ref().map_or(0, Expression::heap_bytes)
}

impl IntoTarget {
    fn heap_bytes(&self) -> usize {
        storage(&self.slots)
            + self.slots.iter().filter_map(|s| s.field.as_ref()).map(String::capacity).sum::<usize>()
    }
}

impl Query {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Static(sql) => sql.capacity(),
            Self::Dynamic { query, using } => query.heap_bytes() + storage(using)
                + using.iter().map(Expression::heap_bytes).sum::<usize>(),
        }
    }
}

impl Open {
    fn heap_bytes(&self) -> usize {
        match &self.source {
            Source::Bound(sql) => sql.as_ref().map_or(0, Vec::capacity),
            Source::Query(query) => query.heap_bytes(),
        }
    }
}

impl Cursor {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Open(open) => open.heap_bytes(),
            Self::Close(_) => 0,
            Self::Fetch { direction, into, .. } => {
                use CursorDirection::*;
                let expr = match direction {
                    Absolute(e) | Relative(e) | Count(e) => e.heap_bytes(),
                    Forward(e) | Backward(e) => optional(e),
                    Next | Prior | First | Last => 0,
                };
                expr + into.as_ref().map_or(0, IntoTarget::heap_bytes)
            }
        }
    }
}

impl LoopKind {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Loop => 0,
            Self::While(e) => e.heap_bytes(),
            Self::Integer(i) => i.lower.heap_bytes() + i.upper.heap_bytes() + optional(&i.step),
            Self::Foreach(f) => size_of::<Foreach>() + f.target.heap_bytes() + f.array.heap_bytes(),
            Self::Query(target, query) => target.heap_bytes() + query.heap_bytes(),
            Self::Cursor(target, open) => target.heap_bytes() + size_of::<Open>() + open.heap_bytes(),
        }
    }
}

impl Block {
    fn heap_bytes(&self) -> usize {
        storage(&self.locals) + self.locals.iter().map(|l| optional(&l.default)).sum::<usize>()
            + statements(&self.body) + storage(&self.handlers)
            + self.handlers.iter().map(|h| storage(&h.conditions) + statements(&h.body)).sum::<usize>()
    }
}

fn statements(body: &Vec<Statement>) -> usize {
    storage(body) + body.iter().map(|s| s.action.heap_bytes()).sum::<usize>()
}

impl Action {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Transaction { .. } | Self::Rethrow => 0,
            Self::Cursor(c) => size_of::<Cursor>() + c.heap_bytes(),
            Self::Loop(l) => size_of::<Loop>() + l.kind.heap_bytes() + statements(&l.body),
            Self::Jump { condition, .. } => optional(condition),
            Self::Diagnostics { items, .. } => storage(items),
            Self::Block(block) => block.heap_bytes(),
            Self::If { branches, else_body } => storage(branches) + statements(else_body)
                + branches.iter().map(|(e, body)| e.heap_bytes() + statements(body)).sum::<usize>(),
            Self::Case { operand, branches, else_body } => storage(branches)
                + operand.as_ref().map_or(0, |(name, expr)| name.capacity() + expr.heap_bytes())
                + branches.iter().map(|(e, body)| e.heap_bytes() + statements(body)).sum::<usize>()
                + else_body.as_ref().map_or(0, statements),
            Self::Assign { path, value, .. } => value.heap_bytes() + path.as_ref().map_or(0, |p| {
                size_of::<AssignmentPath>() + p.field.as_ref().map_or(0, String::capacity)
                    + storage(&p.indices) + p.indices.iter().map(|i| i.expr.heap_bytes()).sum::<usize>()
            }),
            Self::Perform(sql) => sql.source.capacity(),
            Self::Sql { into, sql } => sql.source.capacity() + into.as_ref().map_or(0, IntoTarget::heap_bytes),
            Self::Raise(raise) => size_of_val(&**raise) + raise.heap_bytes(),
            Self::Assert { condition, message } => condition.heap_bytes() + optional(message),
            Self::Execute { query, into, using } => query.heap_bytes()
                + into.as_ref().map_or(0, IntoTarget::heap_bytes) + storage(using)
                + using.iter().map(Expression::heap_bytes).sum::<usize>(),
            Self::ReturnNext(e) | Self::Return(e) => optional(e),
            Self::ReturnQuery(query) => query.heap_bytes(),
        }
    }
}

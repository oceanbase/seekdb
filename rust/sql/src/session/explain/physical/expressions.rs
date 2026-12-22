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

//! A slot is relative to the actual input of an operator. Never use a
//! catalog OID alone to look up a self-join column.
use crate::rows::BindingId;
use executor::plan::{Projection, ProjectionItem};
use scalar::{PhysicalExpr, PhysicalExprKind as Expr};
use sql_types::postgres::{builtins::OPERATORS, identifier::quote};
use std::sync::Arc;

pub(super) type Slots = Vec<Option<String>>;

pub(super) struct Relation {
    pub id: BindingId,
    pub name: String,
    pub alias: String,
    pub schema: String,
    pub columns: Slots,
    pub ids: Vec<u64>,
}

impl Relation {
    pub fn capture(scan: &codegen::ScanTable<BindingId>) -> Option<Self> {
        if scan.handle.is_virtual() {
            return None;
        }
        let by_id: std::collections::HashMap<_, _> =
            scan.columns.iter().map(|c| (c.id, c)).collect();
        let columns = scan
            .slots
            .iter()
            .map(|id| {
                let c = by_id.get(id)?;
                if c.visibility != catalog_types::ColumnVisibility::Visible {
                    return None;
                }
                Some(quote(std::str::from_utf8(&c.name).ok()?.to_owned()))
            })
            .collect();
        Some(Self {
            id: scan.handle,
            ids: scan.slots.clone(),
            name: std::str::from_utf8(&scan.origin.table).ok()?.to_owned(),
            alias: std::str::from_utf8(&scan.origin.alias).ok()?.to_owned(),
            schema: std::str::from_utf8(&scan.origin.schema).ok()?.to_owned(),
            columns,
        })
    }

    pub fn slots(&self, qualified: bool) -> Slots {
        if !qualified {
            return self.columns.clone();
        }
        let alias = quote(self.alias.clone());
        self.columns
            .iter()
            .map(|c| c.as_ref().map(|c| format!("{alias}.{c}")))
            .collect()
    }
}

pub(super) fn project(projection: &Projection, mut input: Slots) -> Option<(Slots, bool)> {
    match projection {
        Projection::Prefix(width) => {
            if *width > input.len() {
                return None;
            }
            input.truncate(*width);
            Some((input, false))
        }
        Projection::Expressions { items, .. } => {
            let mut computed = false;
            let output = items
                .iter()
                .map(|item| match item {
                    ProjectionItem::Forward(slot) => input.get(slot.0).cloned(),
                    ProjectionItem::Compute { expr, .. } => {
                        computed = true;
                        Some(Some(term(expr, &input, 0)?))
                    }
                    ProjectionItem::Constant(_) => None,
                })
                .collect::<Option<_>>()?;
            Some((output, computed))
        }
    }
}

pub(super) fn predicates(tests: &[Arc<PhysicalExpr>], slots: &Slots) -> Option<Vec<String>> {
    tests.iter().map(|expr| term(expr, slots, 0)).collect()
}

// A hash equality can also appear as a recheck. Compare input ports and
// physical slots before formatting, even when aliases print identically.
pub(super) fn residual(
    tests: &[Arc<PhysicalExpr>],
    slots: &Slots,
    width: usize,
    keys: &[(scalar::InputSlot, scalar::InputSlot)],
) -> Option<Vec<String>> {
    use sql_types::postgres::Comparison::Eq;
    let is_key = |test: &PhysicalExpr| {
        let (l, r) = match test.kind() {
            Expr::Call {
                function,
                arguments,
                ..
            } if function.comparison() == Some(Eq) => {
                let [l, r] = arguments.as_ref() else {
                    return false;
                };
                (l, r)
            }
            Expr::NativeCompare(Eq, None, l, r) => (l, r),
            _ => return false,
        };
        let (Expr::Input(l), Expr::Input(r)) = (l.kind(), r.kind()) else {
            return false;
        };
        keys.iter()
            .any(|(a, b)| (a.0, width + b.0) == (l.0.min(r.0), l.0.max(r.0)))
    };
    tests
        .iter()
        .filter(|test| !is_key(test))
        .map(|test| term(test, slots, 0))
        .collect()
}

fn term(expr: &PhysicalExpr, slots: &Slots, depth: usize) -> Option<String> {
    if depth >= 48 {
        return None;
    }
    let child = |e: &PhysicalExpr| term(e, slots, depth + 1);
    let binary = |l: &PhysicalExpr, op: &str, r: &PhysicalExpr| {
        let (a, b) = (child(l)?, child(r)?);
        (a.len() + b.len() <= 8192).then(|| format!("({a} {op} {b})"))
    };
    match expr.kind() {
        Expr::Input(slot) => slots.get(slot.0)?.clone(),
        Expr::Parameter { slot } => Some(format!("${}", slot + 1)),
        Expr::Constant(value) if expr.result_type().is_signed_integer() => {
            Some(value.as_i64().ok()??.to_string())
        }
        Expr::Constant(value) if expr.result_type().oid() == sql_types::Oid::TEXT => {
            let bytes = value.as_bytes().ok()??;
            if bytes.len() > 1024 {
                return None;
            }
            Some(format!(
                "'{}'::text",
                std::str::from_utf8(bytes).ok()?.replace('\'', "''")
            ))
        }
        Expr::Truth(input) => child(input),
        Expr::IsNull(input) => Some(format!("({} IS NULL)", child(input)?)),
        Expr::IsNotNull(input) => Some(format!("({} IS NOT NULL)", child(input)?)),
        Expr::NativeCompare(op, None, l, r) => binary(l, op.symbol(), r),
        Expr::Call {
            function,
            arguments,
            ..
        } => {
            let [l, r] = arguments.as_ref() else {
                return None;
            };
            let op = OPERATORS
                .iter()
                .find(|op| op.procedure.oid == function.oid())?;
            binary(l, op.name.symbol(), r)
        }
        _ => None,
    }
}

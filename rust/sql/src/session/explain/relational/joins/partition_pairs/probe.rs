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

//! Values projected by the driving scan remain parameters of the leaf index filter.
use super::*;
use crate::rows::BindingId;
use executor::plan::IndexNestedLoopJoin;
use sql_types::Oid;

pub(super) fn term(
    e: &scalar::PhysicalExpr,
    field: &impl Fn(usize) -> Option<String>,
) -> Option<String> {
    if let Some(slot) = e.input_slot() {
        return field(slot.0);
    }
    match e.kind() {
        Kind::FirstNonNull { inputs, .. } => {
            let args = inputs
                .iter()
                .map(|v| term(v, field))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("COALESCE({})", args.join(", ")))
        }
        Kind::Convert { input } if input.result_type().builtin() == e.result_type().builtin() => {
            term(input, field)
        }
        Kind::Constant(v)
            if matches!(e.result_type().builtin(), Some(Oid::VARCHAR | Oid::TEXT)) =>
        {
            let ty = if e.result_type().builtin() == Some(Oid::VARCHAR) {
                "character varying"
            } else {
                "text"
            };
            let s = std::str::from_utf8(v.as_bytes().ok()??)
                .ok()?
                .replace('\'', "''");
            Some(format!("'{s}'::{ty}"))
        }
        _ => predicate(e, field),
    }
}

pub(super) fn filter(
    access: &Access<'_>,
    j: &IndexNestedLoopJoin<BindingId, catalog::Oid>,
    driver: &Range,
    number: usize,
) -> Option<String> {
    let (source, items) = singleton::items(&j.outer)?;
    let [_, test] = j.condition.predicates.as_slice() else {
        return None;
    };
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let (outer, inner) = if a.input_slot()?.0 < items.len() {
        (a, b)
    } else {
        (b, a)
    };
    let outer_slot = outer.input_slot()?.0;
    let inner_slot = inner.input_slot()?.0.checked_sub(items.len())?;
    let binding = access.binding(&j.inner.table).ok()?;
    let inner_name = quote(
        String::from_utf8(
            binding
                .table
                .codec()
                .columns()
                .get(inner_slot)?
                .name
                .clone(),
        )
        .ok()?,
    );
    let alias = quote(if number == 0 {
        driver.alias.clone()
    } else {
        format!("{}_{number}", driver.alias)
    });
    let field = |id| {
        Some(format!(
            "{alias}.{}",
            ordered::input_name(access, source, id)?
        ))
    };
    let value = match items.get(outer_slot)? {
        ProjectionItem::Forward(slot) => field(slot.0)?,
        ProjectionItem::Compute { expr, .. } => format!("({})", term(expr, &field)?),
        _ => return None,
    };
    if function.comparison() != Some(query::Comparison::Eq) {
        return None;
    }
    let typed = |e: &scalar::PhysicalExpr, s: String| match e.result_type().builtin() {
        Some(Oid::VARCHAR) => Some(format!("({s})::text")),
        Some(Oid::TEXT) => Some(s),
        _ if e.result_type().is_signed_integer() => Some(s),
        _ => None,
    };
    Some(format!(
        "({} = {})",
        typed(outer, value)?,
        typed(inner, inner_name)?
    ))
}

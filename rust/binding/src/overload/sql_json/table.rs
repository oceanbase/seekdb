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

//! Bind JSON_TABLE as a set-returning expression. Like transformJsonTableColumns,
//! bind each level's ordinary columns before appending its nested outputs.
use super::*;
use sql_types::{
    postgres::sql_json::{Behavior, PathFunction, TableOp, Wrapper},
    SqlType,
};
use std::collections::HashSet;

fn label(node: &Node) -> error::Result<String> {
    Ok(std::str::from_utf8(node.as_text())
        .map_err(|_| sql_error::invalid_row())?
        .to_owned())
}

fn name(name: &Node, seen: &mut HashSet<String>) -> error::Result<String> {
    let text = label(name)?;
    if !text.is_empty() && !seen.insert(text.clone()) {
        return Err(Diagnostic::error(
            SqlState::DUPLICATE_ALIAS,
            format!("duplicate JSON_TABLE column or path name: {text}"),
        )
        .at_offset(name.span().start)
        .into());
    }
    Ok(text)
}

fn layout(
    args: &[Node],
    values: &[Expr],
    seen: &mut HashSet<String>,
    out: &mut Vec<(String, SqlType)>,
) -> error::Result<()> {
    let mut ordinality = false;
    for (node, value) in args.iter().zip(values) {
        let Some((SqlJson::Table(op), fields)) = node.sql_json() else {
            return Err(sql_error::invalid_row());
        };
        let text = name(&fields[0], seen)?;
        match op {
            TableOp::Nested => continue,
            TableOp::Ordinality if ordinality => {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "only one FOR ORDINALITY column is allowed",
                )
                .at_offset(node.span().start)
                .into())
            }
            TableOp::Ordinality => ordinality = true,
            _ => (),
        }
        out.push((text, value.sql_type().ok_or_else(sql_error::invalid_row)?));
    }
    for (node, value) in args.iter().zip(values) {
        if let Some((SqlJson::Table(TableOp::Nested), fields)) = node.sql_json() {
            let Expr::Call { operands, .. } = value else {
                return Err(sql_error::invalid_row());
            };
            layout(&fields[2..], &operands[2..], seen, out)?;
        }
    }
    Ok(())
}

pub(super) fn bind(
    catalog: &dyn Builtins,
    node: &Node,
    mut op: TableOp,
    args: &[Node],
    mut values: Vec<Expr>,
) -> error::Result<Expr> {
    if !SqlJson::Table(op).accepts_arity(values.len()) || args.len() != values.len() {
        return Err(sql_error::invalid_row());
    }
    if !matches!(op, TableOp::Ordinality)
        && !matches!(InputType::of(&values[1]), InputType::String(_))
    {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "only string constants are supported in JSON_TABLE path specification",
        )
        .at_offset(crate::boolean::offset(&args[1]))
        .into());
    }
    for (i, value) in values.iter_mut().take(op.inputs()).enumerate() {
        let oid = match i {
            0 => Oid::TEXT,
            1 => Oid::JSONPATH,
            2 if matches!(op, TableOp::Root { .. }) => Oid::JSONB,
            _ if matches!(InputType::of(value), InputType::String(_) | InputType::Null) => {
                Oid::TEXT
            }
            _ => continue,
        };
        if i == 1 || oid == Oid::JSONB {
            super::super::validate_literal(value, oid, -1, Some(args[i].span().start), None)?;
        }
        if oid == Oid::TEXT && matches!(value, Expr::Literal(_)) {
            continue;
        }
        if oid == Oid::JSONB && matches!(InputType::of(value), InputType::String(_)) {
            *value = coerce(
                catalog,
                std::mem::replace(value, Expr::Null),
                Oid::TEXT.sql_type(),
                Coercion::Explicit,
            )?;
        }
        *value = coerce(
            catalog,
            std::mem::replace(value, Expr::Null),
            oid.sql_type(),
            Coercion::Explicit,
        )?;
    }
    path::normalize_constants(&mut values[..op.inputs()]);
    let ty = match op {
        TableOp::Ordinality => Oid::INT4.sql_type(),
        TableOp::Column(mut spec) => {
            let (schema, ty, mods) = node.json_returning().ok_or_else(sql_error::invalid_row)?;
            let target = CastTarget::resolve(catalog, schema, ty, mods)?;
            let result = returning_type(catalog, target)?;
            let base = result.base_type();
            if spec.function == PathFunction::Value
                && (base.is_composite()
                    || base.record_element().is_some()
                    || base.oid().is_true_array()
                    || matches!(base.oid(), Oid::JSON | Oid::JSONB | Oid::RECORD))
            {
                spec.function = PathFunction::Query;
            }
            if spec.omit_quotes && spec.wrapper != Wrapper::None {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used",
                )
                .at_offset(node.span().start)
                .into());
            }
            let key = label(&args[0])?;
            path::check_behavior(node, spec, true, Some(&key))?;
            path::check_behavior(node, spec, false, Some(&key))?;
            op = TableOp::Column(spec);
            result
        }
        TableOp::Nested => Oid::JSONPATH.sql_type(),
        TableOp::Root { error, .. } => {
            if !matches!(error, Behavior::Array | Behavior::Error) {
                let mut d = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid ON ERROR behavior")
                    .at_offset(
                        node.json_behavior_offset(false)
                            .unwrap_or(node.span().start),
                    );
                d.diagnostic.detail = Some(
                    "Only EMPTY [ ARRAY ] or ERROR is allowed in the top-level ON ERROR clause."
                        .into(),
                );
                return Err(d.into());
            }
            let mut names = HashSet::new();
            name(&args[0], &mut names)?;
            let mut fields = Vec::new();
            layout(
                &args[op.inputs()..],
                &values[op.inputs()..],
                &mut names,
                &mut fields,
            )?;
            SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?
        }
    };
    Ok(Expr::Call {
        function: Function::SqlJson(SqlJson::Table(op)),
        operands: values.into(),
        return_type: ty,
        sql: None,
        nullable: true,
    })
}

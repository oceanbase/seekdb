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

use super::{
    ArrayIndex, AssignmentPath, BlockExpr, Compiler, Diagnostic, Foreach, IntoTarget, Oid, Scope,
    SqlState,
};
use crate::syntax::BlockAssignmentExpr;

impl Compiler<'_, '_> {
    pub(super) fn path(
        &self,
        offset: usize,
        field: Option<String>,
        subscripts: Vec<BlockAssignmentExpr>,
        value: &BlockAssignmentExpr,
        scope: Scope,
    ) -> Option<Box<AssignmentPath>> {
        if field.is_none() && subscripts.is_empty() {
            return None;
        }
        let subquery = value.subquery || subscripts.iter().any(|key| key.subquery);
        let indices = subscripts
            .into_iter()
            .map(|key| ArrayIndex {
                offset: key.expr.span.start - offset,
                unknown_literal: key.unknown_literal,
                expr: self.expression(key.expr, scope),
            })
            .collect();
        Some(Box::new(AssignmentPath {
            field,
            indices,
            subquery,
            unknown_literal: value.unknown_literal,
        }))
    }

    pub(super) fn foreach(
        &self,
        targets: Vec<(sql_types::query::Span, crate::syntax::BlockName)>,
        slice: usize,
        array: BlockExpr,
        scope: Scope,
    ) -> error::Result<Foreach> {
        let mut slots = Vec::with_capacity(targets.len());
        for (span, name) in &targets {
            let Some(slot) = self
                .namespace
                .lookup(scope, name.label.as_deref(), &name.name)
            else {
                let message = if slots.is_empty() {
                    "loop variable of FOREACH must be a known variable or list of variables".into()
                } else {
                    format!(r#""{}" is not a known variable"#, name.name)
                };
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, message)
                    .at_offset(span.start)
                    .into());
            };
            self.namespace.check_assignable(slot, span.start)?;
            if targets.len() > 1 {
                let ty = self.namespace.types[slot];
                if ty == Oid::RECORD
                    || (ty.as_builtin().is_none() && self.resolver.array_type(ty)?.is_none())
                {
                    if slots.is_empty() {
                        return Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            r#"syntax error at or near ",""#,
                        )
                        .at_offset(span.end)
                        .into());
                    }
                    return Err(Diagnostic::error(
                        SqlState::SYNTAX_ERROR,
                        format!(r#""{}" is not a scalar variable"#, name.name),
                    )
                    .at_offset(span.start)
                    .into());
                }
            }
            slots.push(super::Destination::variable(slot));
        }
        Ok(Foreach {
            target: IntoTarget {
                strict: false,
                slots,
            },
            slice,
            array: self.expression(array, scope),
        })
    }
}

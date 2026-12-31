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

//! Bound function names and output columns follow their lowered expression
//! when products reorder scans. No positional map lives in the cached plan.
use super::{
    expressions, Access, Description, Input, Label, Node, Operator, Origins, Slots, Source,
};
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use sql_types::postgres::{identifier::quote, routines::SessionFunction};
use std::sync::{Arc, Weak};

pub(super) struct Origin {
    pub(super) function: Weak<PhysicalExpr>,
    oid: Option<sql_types::Oid>,
    alias: String,
    pub columns: Slots,
}

impl Origin {
    pub fn capture(
        function: &Arc<PhysicalExpr>,
        argument: &query::Expr,
        alias: &[u8],
        columns: &[Vec<u8>],
    ) -> Option<Self> {
        let oid = match argument {
            query::Expr::Call {
                function: query::Function::Procedure(p),
                ..
            } => Some(p.oid),
            query::Expr::Call {
                function: query::Function::Sql { oid, .. },
                ..
            } => Some(*oid),
            query::Expr::Call { function: query::Function::UnnestArrays, .. } => Some(sql_types::postgres::builtins::procedure::UNNEST),
            _ => None,
        };
        Some(Self {
            oid,
            function: Arc::downgrade(function),
            alias: std::str::from_utf8(alias).ok()?.to_owned(),
            columns: columns
                .iter()
                .map(|name| Some(Label::Plain(quote(String::from_utf8(name.clone()).ok()?))))
                .collect(),
        })
    }
}

impl Origins {
    pub(super) fn function_origin(&self, function: &Arc<PhysicalExpr>) -> Option<&Origin> {
        self.functions
            .iter()
            .find(|f| f.function.as_ptr() == Arc::as_ptr(function))
    }
}

pub(super) enum Arguments<'a> {
    Direct {
        adjacent: Option<&'a Slots>,
        outer: Option<&'a Slots>,
    },
    Projected(&'a Input),
}

impl<'a> Description<'a> {
    pub(super) fn function(
        &mut self,
        access: &Access<'_>,
        origins: &Origins,
        node: &'a Node,
        arguments: Arguments<'_>,
    ) -> Option<Input> {
        let (adjacent, outer, children) = match arguments {
            Arguments::Direct { adjacent, outer } => (adjacent, outer, vec![]),
            Arguments::Projected(input) => (Some(&input.slots), Some(&input.slots), vec![input.id]),
        };
        let Node::FunctionScan { functions, .. } = node else {
            return None;
        };
        let function = &functions.first()?.expression;
        let origin = origins.function_origin(function)?;
        let (schema, name) = match origin.oid {
            Some(oid) => access
                .resolver()
                .ok()?
                .function_name(oid, self.verbose)
                .ok()?,
            None => {
                // SQL/JSON syntax has no catalog OID. Its range alias can
                // differ from the operation being executed.
                let name = match function.kind() {
                    PhysicalExprKind::SessionCall {
                        function: SessionFunction::SqlJson(options),
                        ..
                    } => options.name().to_owned(),
                    _ => origin.alias.clone(),
                };
                (None, name)
            }
        };
        let mut alias = origin.alias.clone();
        let mut i = 0;
        while self
            .steps
            .iter()
            .any(|s| matches!(&s.op,Operator::Function { alias:used,.. } if *used==alias))
        {
            i += 1;
            alias = format!("{}_{i}", origin.alias);
        }
        let columns = if self.verbose
            || origins.ranges > 1
            || origins.functions.len() + origins.relations.len() > 1
        {
            let qualifier = quote(alias.clone());
            origin
                .columns
                .iter()
                .map(|label| {
                    Some(Label::Plain(format!(
                        "{qualifier}.{}",
                        label.as_ref()?.text()?
                    )))
                })
                .collect()
        } else {
            origin.columns.clone()
        };
        let call = if self.verbose {
            let empty = Slots::new();
            // After a lateral rewrite Input reads the adjacent tuple,
            // while OuterInput still addresses the enclosing row.
            let slots = adjacent.unwrap_or(&empty);
            let call = |args: &[Arc<PhysicalExpr>]| {
                let args = args
                    .iter()
                    .map(|arg| expressions::term(access, arg, slots, outer, 0))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!("{}({})", quote(name.clone()), args.join(", ")))
            };
            Some(match function.kind() {
                _ if functions.len() > 1 => functions
                    .iter()
                    .map(|member| expressions::term(access, &member.expression, slots, outer, 0))
                    .collect::<Option<Vec<_>>>()
                    .map(|calls| calls.join(", ")),
                PhysicalExprKind::SessionCall {
                    function: SessionFunction::SqlJson(_),
                    ..
                } => expressions::term(access, function, slots, outer, 0),
                PhysicalExprKind::Call { arguments, .. } => call(arguments),
                PhysicalExprKind::SessionCall { arguments, .. }
                | PhysicalExprKind::SqlCall { arguments, .. } => call(arguments),
                // An inlined SQL function may already be a bound row
                // expression, a folded composite or an argument slot.
                _ => expressions::term(access, function, slots, outer, 0),
            }?)
        } else {
            None
        };
        let input = self.push(
            Operator::Function {
                name: (functions.len() == 1).then_some(name),
                schema,
                alias,
                call,
            },
            Source::Node(node),
            children,
            columns,
        );
        if self.verbose {
            self.steps[input.id.0].output = expressions::output(&input.slots)?;
        }
        Some(input)
    }
}

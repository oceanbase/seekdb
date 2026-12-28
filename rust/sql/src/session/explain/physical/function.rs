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
use sql_types::postgres::identifier::quote;
use std::sync::{Arc, Weak};

pub(super) struct Origin {
    pub(super) function: Weak<PhysicalExpr>,
    kind: Kind,
    alias: String,
    pub columns: Slots,
}

enum Kind {
    Other,
    Routine(sql_types::Oid),
    Table(Box<query::Expr>),
}

impl Origin {
    pub fn capture(
        function: &Arc<PhysicalExpr>,
        argument: &query::Expr,
        alias: &[u8],
        columns: &[Vec<u8>],
    ) -> Option<Self> {
        let kind = match argument {
            query::Expr::Call { function: query::Function::Procedure(p), .. } => Kind::Routine(p.oid),
            query::Expr::Call { function: query::Function::Sql { oid, .. }, .. } => Kind::Routine(*oid),
            query::Expr::Call { function: query::Function::SqlJson(sql_types::postgres::sql_json::SqlJson::Table(_)), .. } => {
                Kind::Table(Box::new(argument.clone()))
            }
            _ => Kind::Other,
        };
        Some(Self {
            kind,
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
        let [member] = functions.as_slice() else {
            return None;
        };
        let function = &member.expression;
        let origin = origins.function_origin(function)?;
        let table = matches!(origin.kind, Kind::Table(_));
        let (schema, name) = match &origin.kind {
            Kind::Routine(oid) => access
                .resolver()
                .ok()?
                .function_name(*oid, self.verbose)
                .ok()?,
            Kind::Other => (None, origin.alias.clone()),
            Kind::Table(_) => (None, "json_table".to_owned()),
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
        let columns = if (self.verbose && (!table || alias == name))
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
                PhysicalExprKind::SessionCall {
                    function:
                        sql_types::postgres::routines::SessionFunction::SqlJson(
                            sql_types::postgres::sql_json::SqlJson::Table(op),
                            _,
                        ),
                    arguments,
                    ..
                } => {
                    let Kind::Table(expr) = &origin.kind else {
                        return None;
                    };
                    let passing = arguments
                        .get(3..op.inputs())?
                        .chunks_exact(2)
                        .map(|pair| {
                            let mut value = &pair[1];
                            if let PhysicalExprKind::SessionCall {
                                function: sql_types::postgres::routines::SessionFunction::ToJson(_),
                                arguments,
                                ..
                            } = value.kind()
                            {
                                value = arguments.first()?;
                            }
                            // Plan display folds immutable constant operators. Do not
                            // evaluate session-dependent or volatile PASSING values.
                            if matches!(value.kind(), PhysicalExprKind::Call {volatility:sql_types::postgres::routines::Volatility::Immutable,arguments,..}
                                if arguments.iter().all(|a|matches!(a.kind(),PhysicalExprKind::Constant(_)))) {
                                if let Ok(v)=value.evaluate(&[]) {
                                    let label=expressions::constant(access,&v,value.result_type())?;
                                    return Some(label.text()?.to_owned());
                                }
                            }
                            let text = expressions::term(access, value, slots, outer, 0)?;
                            Some(match text.strip_suffix("::json") {
                                Some(raw) => format!("{raw}::jsonb"),
                                None => text,
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    access.resolver().ok()?.json_table_plan(expr, &passing).ok()
                }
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
                table,
                name,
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

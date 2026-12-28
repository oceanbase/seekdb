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

//! Render bound JSON_TABLE expressions without reconstructing the source SQL.
use super::*;
use sql_types::postgres::{
    identifier::quote,
    sql_json::{Behavior, PathFunction, SqlJson, TableOp},
};

pub(super) fn references_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column(_) | Expr::OuterColumn { .. }) || expr.any_child(references_column)
}

fn literal(expr: &Expr) -> Result<&str> {
    match expr {
        Expr::Literal(l) => utf8(&l.bytes),
        Expr::Call {
            function: Function::Cast | Function::CatalogCast { .. },
            operands,
            ..
        } if operands.len() == 1 => literal(&operands[0]),
        _ => Err(Error::InvalidCatalog),
    }
}

fn path(expr: &Expr) -> Result<String> {
    Ok(format!("'{}'", literal(expr)?.replace('\'', "''")))
}

impl Resolver<'_, '_> {
    pub fn json_table_plan(self, expr: &Expr, passing: &[String]) -> Result<String> {
        let mut def = Definition::new(self, None);
        def.plan_aliases = Some(false);
        def.render_table(expr, 0, &mut 0, passing)
    }
}

impl<'a> Definition<'a, '_, '_> {
    pub(super) fn json_table(
        &mut self,
        expr: &'a Expr,
        level: usize,
        next: &mut usize,
    ) -> Result<String> {
        self.render_table(expr, level, next, &[])
    }

    fn render_table(
        &mut self,
        expr: &'a Expr,
        level: usize,
        next: &mut usize,
        passing: &[String],
    ) -> Result<String> {
        let Expr::Call {
            function: Function::SqlJson(SqlJson::Table(op)),
            operands: args,
            return_type: ty,
            ..
        } = expr
        else {
            return Err(Error::InvalidCatalog);
        };
        if !SqlJson::Table(*op).accepts_arity(args.len()) {
            return Err(Error::InvalidCatalog);
        }
        let label = literal(&args[0])?;
        let name = if label.is_empty() {
            let name = format!("json_table_path_{next}");
            *next += 1;
            name
        } else {
            quote(label.to_owned())
        };
        let sep = |indent| {
            if self.pretty {
                format!("\n{}", " ".repeat(indent))
            } else {
                " ".to_string()
            }
        };
        let line = sep(level);
        let pad = sep(level + 4);
        let end = if self.pretty {
            sep(level.saturating_sub(4))
        } else {
            String::new()
        };
        let root = matches!(op, TableOp::Root { .. });
        let mut sql = match op {
            TableOp::Ordinality => return Ok(format!("{name} FOR ORDINALITY")),
            TableOp::Column(spec) => {
                let mut text = format!(
                    "{name} {}",
                    self.resolver.format_type(ty.oid(), Some(ty.typmod()))?
                );
                let base = ty.base_type();
                match spec.function {
                    PathFunction::Exists => text.push_str(" EXISTS"),
                    PathFunction::Query
                        if matches!(
                            base.oid(),
                            Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA
                        ) && !base.oid().is_true_array()
                            && !base.is_composite()
                            && base.record_element().is_none() =>
                    {
                        text.push_str(" FORMAT JSON")
                    }
                    _ => (),
                }
                text.push_str(&format!(" PATH {}", path(&args[1])?));
                let defaults = args[2..]
                    .iter()
                    .map(|v| self.expr(v))
                    .collect::<Result<Vec<_>>>()?;
                text.push_str(
                    &spec
                        .render_options(&defaults)
                        .ok_or(Error::InvalidCatalog)?,
                );
                return Ok(text);
            }
            TableOp::Nested => format!("NESTED PATH {} AS {name}", path(&args[1])?),
            TableOp::Root { .. } => {
                let doc = match &args[2] {
                    Expr::Call {
                        function: Function::Cast | Function::CatalogCast { .. },
                        operands,
                        ..
                    } if matches!(operands.as_ref(),[Expr::Call{return_type,..}] if return_type.oid()==Oid::TEXT) => {
                        self.expr(&operands[0])?
                    }
                    doc => self.expr(doc)?,
                };
                let mut text = format!(
                    "JSON_TABLE({}{doc}, {} AS {name}",
                    if self.pretty { &line } else { "" },
                    path(&args[1])?
                );
                for (i, pair) in args[3..op.inputs()].chunks_exact(2).enumerate() {
                    if i == 0 {
                        text.push_str(&format!("{line}PASSING"));
                    } else {
                        text.push(',');
                    }
                    let value = if let Some(p) = passing.get(i) {
                        p.clone()
                    } else {
                        let value = self.expr(&pair[1])?;
                        if self.pretty
                            && matches!(&pair[1],Expr::Call{function:Function::Procedure(p),..} if p.operator.is_some())
                        {
                            value
                                .strip_prefix('(')
                                .and_then(|v| v.strip_suffix(')'))
                                .unwrap_or(&value)
                                .to_owned()
                        } else {
                            value
                        }
                    };
                    text.push_str(&format!(
                        "{pad}{value} AS {}",
                        quote(literal(&pair[0])?.to_owned())
                    ));
                }
                text
            }
        };
        let mut columns = Vec::new();
        // PG assigns output slots to all parent columns before its child plans.
        for nested in [false, true] {
            for column in &args[op.inputs()..] {
                let child = matches!(
                    column,
                    Expr::Call {
                        function: Function::SqlJson(SqlJson::Table(TableOp::Nested)),
                        ..
                    }
                );
                if child == nested {
                    columns.push(self.json_table(column, level + 4, next)?);
                }
            }
        }
        sql.push_str(&format!("{line}COLUMNS ("));
        if self.pretty {
            sql.push_str(&pad);
        }
        sql.push_str(&columns.join(&format!(",{pad}")));
        if self.pretty {
            sql.push_str(&line);
        }
        sql.push(')');
        if matches!(
            op,
            TableOp::Root {
                error: Behavior::Error,
                ..
            }
        ) {
            sql.push_str(" ERROR ON ERROR");
        }
        if root {
            sql.push_str(&end);
            sql.push(')');
        }
        Ok(sql)
    }
}

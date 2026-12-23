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

//! Describe the selected physical join, retaining bound names from before
//! view pull-up. All filter text comes from the normal catalog deparser.
use super::*;
use crate::select::joins::{Input, Join};
use sql_types::postgres::identifier::quote;

struct Scan<'a> {
    source: &'a Input,
    alias: String,
}

impl Scan<'_> {
    fn label(&self) -> String {
        if self.alias == self.source.name {
            quote(self.alias.clone())
        } else {
            format!(
                "{} {}",
                quote(self.source.name.clone()),
                quote(self.alias.clone())
            )
        }
    }

    fn key(&self, resolver: catalog::Resolver<'_, '_>, qualified: bool) -> error::Result<String> {
        if qualified {
            let range = if self.source.above.is_empty() {
                &self.alias
            } else {
                self.source
                    .view
                    .as_ref()
                    .ok_or_else(sql_error::invalid_row)?
            };
            Ok(resolver.plan_renderer(
                self.source.relation,
                &quote(range.clone()),
                None,
            )?(&self.source.key)?)
        } else {
            resolver
                .render_expressions(self.source.relation, std::slice::from_ref(&self.source.key))?
                .pop()
                .ok_or_else(sql_error::invalid_row)
        }
    }

    fn append(
        &self,
        lines: &mut Vec<String>,
        resolver: catalog::Resolver<'_, '_>,
        indent: &str,
        probe: Option<(&str, String)>,
    ) -> error::Result<()> {
        let nested = format!("{indent}      ");
        if !self.source.above.is_empty() {
            let alias = quote(
                self.source
                    .view
                    .clone()
                    .ok_or_else(sql_error::invalid_row)?,
            );
            lines.push(format!("{indent}->  Subquery Scan on {alias}"));
            let mut render = resolver.plan_renderer(self.source.relation, &alias, None)?;
            for p in &self.source.above {
                let Predicate::Truth(expr) = p else {
                    return Err(sql_error::unsupported());
                };
                lines.push(format!("{indent}      Filter: {}", render(expr)?));
            }
            let label = self.label();
            lines.push(format!("{nested}->  Seq Scan on {label}"));
        } else if let Some((index, bound)) = probe {
            lines.push(format!(
                "{indent}->  Index Scan using {} on {}",
                quote(index.to_owned()),
                self.label()
            ));
            lines.push(format!(
                "{indent}      Index Cond: ({} = {bound})",
                self.key(resolver, false)?
            ));
        } else {
            lines.push(format!("{indent}->  Seq Scan on {}", self.label()));
        }
        if !self.source.filters.is_empty() {
            let terms = self
                .source
                .filters
                .iter()
                .map(|p| {
                    let Predicate::Truth(expr) = p else {
                        return Err(sql_error::unsupported());
                    };
                    resolver
                        .render_expressions(self.source.relation, std::slice::from_ref(expr))?
                        .pop()
                        .ok_or_else(sql_error::invalid_row)
                })
                .collect::<error::Result<Vec<_>>>()?;
            let condition = if terms.len() == 1 {
                terms[0].clone()
            } else {
                format!("({})", terms.join(" AND "))
            };
            let pad = if self.source.above.is_empty() {
                indent
            } else {
                &nested
            };
            lines.push(format!("{pad}      Filter: {condition}"));
        }
        Ok(())
    }
}

pub(super) fn render(
    access: &Access<'_>,
    join: &Join,
    index: Option<catalog::Oid>,
    hash: bool,
) -> error::Result<Vec<String>> {
    let resolver = access.resolver()?;
    let mut outer = Scan {
        source: &join.outer,
        alias: join.outer.alias.clone(),
    };
    let mut inner = Scan {
        source: &join.inner,
        alias: join.inner.alias.clone(),
    };
    if outer.alias == inner.alias {
        let suffix = if join.swapped && !outer.source.barrier {
            &mut outer
        } else {
            &mut inner
        };
        suffix.alias.push_str("_1");
    }
    let mut lines = Vec::new();
    if let Some(id) = index {
        let bindings = access.bindings.borrow();
        let name = bindings
            .iter()
            .flat_map(|b| b.table.indexes())
            .find(|i| i.oid == id)
            .ok_or_else(sql_error::invalid_row)?;
        lines.push("Nested Loop".into());
        outer.append(&mut lines, resolver, "  ", None)?;
        inner.append(
            &mut lines,
            resolver,
            "  ",
            Some((std::str::from_utf8(&name.name)?, outer.key(resolver, true)?)),
        )?;
    } else {
        let (left, right) = if join.swapped {
            (&inner, &outer)
        } else {
            (&outer, &inner)
        };
        let (node, condition) = if hash {
            ("Hash Join", "Hash Cond")
        } else {
            ("Nested Loop", "Join Filter")
        };
        lines.push(node.into());
        lines.push(format!(
            "  {condition}: ({} = {})",
            left.key(resolver, true)?,
            right.key(resolver, true)?
        ));
        outer.append(&mut lines, resolver, "  ", None)?;
        let indent = if hash {
            lines.push("  ->  Hash".into());
            "        "
        } else if join.outer.above.is_empty() {
            lines.push("  ->  Materialize".into());
            "        "
        } else {
            "  "
        };
        inner.append(&mut lines, resolver, indent, None)?;
    }
    Ok(lines)
}

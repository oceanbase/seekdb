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

//! PostgreSQL text representation of a rewritten modification. Keep the
//! target, its OLD scan and any rule actions distinct: they may name the
//! same physical relation with different range aliases.
mod modify;
pub(in crate::session) use modify::Modification;
pub(in crate::session) mod view;

use super::{Access, Parameters, QueryRows, system_view};

use crate::{WriteKind, session::write::{PairJoin, WritePlan}, write::WriteView};
use catalog::{Relation, Resolver, TriggerEvent};
use crate::write::{ModifyTarget, TriggerView};
use error::Result;
use query::{Expr, Predicate};
use sql_types::postgres::identifier::quote;
use std::collections::BTreeMap;

fn ident(name: &[u8]) -> Result<String> {
    Ok(quote(std::str::from_utf8(name)?.to_owned()))
}

fn qualified(range: &str, field: String) -> String {
    if range.is_empty() {
        field
    } else {
        format!("{range}.{field}")
    }
}

pub(super) fn row_identity(table: &Relation, range: &str) -> Result<Vec<String>> {
    common_identity(table.leaves(), range)
}

fn common_identity(members: &[Relation], range: &str) -> Result<Vec<String>> {
    let key = |member: &Relation| -> Result<Vec<String>> {
        let codec = member.codec();
        codec.primary_slots().iter().map(|&slot| {
            let column = &codec.columns()[slot];
            let name = if member.has_rowid() && column.id == catalog_types::ROWID_COLUMN {
                catalog::ROWID_NAME.to_owned()
            } else {
                ident(&column.name)?
            };
            Ok(qualified(range, name))
        }).collect()
    };
    let Some((first, rest)) = members.split_first() else { return Ok(Vec::new()) };
    let fields = key(first)?;
    for member in rest {
        if key(member)? != fields { return Ok(Vec::new()); }
    }
    Ok(fields)
}

pub(super) fn extend_fields(output: &mut Vec<String>, fields: impl IntoIterator<Item = String>) {
    for field in fields {
        if !output.contains(&field) { output.push(field); }
    }
}

fn fields(table: &Relation, range: &str) -> Result<BTreeMap<u64, String>> {
    table
        .codec()
        .columns()
        .iter()
        .map(|c| Ok((c.id, qualified(range, ident(&c.name)?))))
        .collect()
}

fn and(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}

/// One input of a plan, with indents relative to the owning operation.
#[derive(Default)]
struct Tree(Vec<String>);

impl Tree {
    fn node(label: impl Into<String>) -> Self {
        Self(vec![label.into()])
    }

    fn detail(&mut self, line: impl AsRef<str>) {
        self.0.push(format!("  {}", line.as_ref()));
    }

    fn child(&mut self, child: Tree) {
        for (i, line) in child.0.into_iter().enumerate() {
            let lead = if i == 0 { "  ->  " } else { "      " };
            self.0.push(format!("{lead}{line}"));
        }
    }

    fn subplan(&mut self, title: &str, input: &Tree) {
        self.detail(title);
        for (i, line) in input.0.iter().enumerate() {
            let lead = if i == 0 { "    ->  " } else { "        " };
            self.0.push(format!("{lead}{line}"));
        }
    }

    fn rows(self) -> QueryRows {
        (
            super::columns(),
            self.0
                .into_iter()
                .map(|s| vec![system_view::text(s)])
                .collect(),
        )
    }
}

fn render(
    resolver: Resolver<'_, '_>,
    names: &BTreeMap<u64, String>,
    params: &[String],
    p: &Predicate,
) -> Result<String> {
    Ok(resolver.write_term("", names, params, &Expr::Predicate(Box::new(p.clone())))?)
}

fn assigned_value(
    resolver: Resolver<'_, '_>, range: &str, fields: &BTreeMap<u64, String>,
    oid: sql_types::Oid, expr: &Expr,
) -> Result<String> {
    use sql_types::Oid;
    if let Some(value) = crate::select::constant_value(expr) {
        if value.is_null() {
            return Ok(format!("NULL::{}", resolver.format_type(oid, None)?));
        }
        if matches!(oid, Oid::FLOAT4 | Oid::FLOAT8) {
            let number = if let Ok(Some(n)) = value.as_i64() {
                Some(n.to_string())
            } else {
                scalar::type_output(&value, oid).ok()
            };
            if let Some(number) = number {
                return Ok(format!("'{number}'::{}", oid.display_name()));
            }
        }
        if matches!(oid, Oid::INT8 | Oid::INT2 | Oid::INT4) {
            if let Ok(Some(n)) = value.as_i64() {
                return Ok(if oid == Oid::INT4 && n >= 0 { n.to_string() }
                    else { format!("'{n}'::{}", resolver.format_type(oid, None)?) });
            }
        }
        if oid == Oid::TEXT {
            if let Ok(Some(bytes)) = value.as_bytes() {
                let text = std::str::from_utf8(bytes)?.replace(char::from(39), "''");
                return Ok(format!("'{text}'::text"));
            }
        }
    }
    Ok(resolver.write_term(range, fields, &[], expr)?)
}

fn conflict_params(resolver: Resolver<'_, '_>, plan: &WritePlan, table: &Relation) -> Result<Vec<String>> {
    let views = &plan.target.views;
    let params = if let Some(view) = views.last() {
        let names = fields(table, "excluded")?;
        view.metadata
            .columns
            .iter()
            .map(|c| {
                let expr = WriteView::base_field(views, c.id).ok_or_else(sql_error::unsupported)?;
                Ok(resolver.write_term("excluded", &names, &[], &expr)?)
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        table
            .codec()
            .columns()
            .iter()
            .map(|c| Ok(qualified("excluded", ident(&c.name)?)))
            .collect::<Result<_>>()?
    };
    Ok(params)
}

struct ConflictInfo {
    action: &'static str,
    arbiters: Vec<String>,
    filter: Option<String>,
}

fn conflict(
    access: &Access<'_>,
    plan: &WritePlan,
    table: &Relation,
    values: &[values::ScalarValue],
) -> Result<Option<ConflictInfo>> {
    let Some(terms) = plan.conflict_terms() else {
        // Unqualified DO NOTHING is part of the insert operation itself.
        return Ok(matches!(plan.target.operation, executor::plan::write::WriteOperation::Insert { on_conflict_do_nothing: true, .. }).then(|| ConflictInfo {
            action: "NOTHING", arbiters: Vec::new(), filter: None,
        }));
    };
    let arbiters = table
        .logical_indexes()
        .filter(|i| terms.indexes.contains(&i.tablet))
        .map(|i| Ok(std::str::from_utf8(i.name)?.to_owned()))
        .collect::<Result<Vec<_>>>()?;
    let info = |filter| Ok(Some(ConflictInfo { action:terms.action, arbiters, filter }));
    if terms.exists.is_some() {
        let name = super::physical::SubplanName::conflict_guard();
        return info(Some(format!("EXISTS({})",name.title())));
    }
    if terms.guard_query.is_some() {
        let name = super::physical::SubplanName::conflict_projection(true);
        return info(Some(format!("EXISTS({})",name.title())));
    }
    if terms.guard.is_empty() {
        return info(None);
    }
    let params = conflict_params(access.resolver()?, plan, table)?;
    let alias = plan.target.terms.as_ref().and_then(|t|t.alias.as_deref()).unwrap_or(&table.name);
    let filter = super::physical::conflict_filter(access,table,alias,&terms,&params,values)
        .ok_or_else(sql_error::unsupported)?;
    info(Some(and(&filter)))
}

fn merge_read(access: &Access<'_>, query: crate::QuerySource<'_>, types: Parameters<'_>, verbose: bool, display: &[values::ScalarValue]) -> Result<Option<Modification>> {
    let Some(node) = query.node.merge_read() else { return Ok(None) };
    let bound = crate::select::analyze_select(access.resolver()?, b"", crate::QuerySource { node, ..query },
        crate::select::SelectPurpose::Execute(types), || Ok(access))?;
    if let Some(pair) = PairJoin::read_only(access, &bound.query) {
        return Modification::merge(access, &pair, &[], verbose, display, None).map(Some);
    }
    let (action, read, origins) = Modification::read_merge(access, bound, verbose)?;
    let source = origins.bound(access, &read, verbose, display).ok_or_else(sql_error::unsupported)?;
    Ok(Some(action.read_result(source.finish(), None)))
}

pub(in crate::session) fn describe(
    access: &Access<'_>, write: crate::WriteSource<'_>, types: Parameters<'_>,
    options: parser::query::PgExplainOptions, named: Option<&crate::session::write::NamedWrite<'_>>,
) -> Result<QueryRows> {
    use crate::session::write::commands;
    let verbose = options.verbose;
    let display = named.map_or(&[][..], |n| n.display);
    let query = write.into();
    let materialized = write.node.requires_cte_materialization();
    if materialized && commands::has_commands(query) {
        return commands::describe(access, query, types, verbose, named)?.rows(options.json);
    }
    let validate = |columns: &[crate::SelectColumn]| {
        if let Some(named) = named { named.metadata.validate_result(columns)?; }
        Ok::<_, error::Error>(())
    };
    let (common, definitions) = if materialized {
        super::definitions(access, query, types, verbose, display, None, None)?
    } else {
        (Vec::new(), Vec::new())
    };
    let (scope, body);
    let (access, write) = if materialized {
        scope = access.with_common(&common);
        body = write.node.without_with_clause();
        (&scope, crate::WriteSource { node: &body, ..write })
    } else {
        (access, write)
    };
    if let Some(action) = merge_read(access, write.into(), types, verbose, display)? {
        validate(&[])?;
        return action.with_definitions(definitions, options.json);
    }
    let plan = WritePlan::describe_command(access, write, types)?;
    validate(plan.columns())?;
    Modification::direct(access,&plan,verbose,display)?.with_definitions(definitions,options.json)
}

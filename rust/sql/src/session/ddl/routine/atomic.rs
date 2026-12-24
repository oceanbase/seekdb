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

//! Bind SQL-standard statements while the creating transaction
//! still owns the namespace and relation locks.
use super::Notices;
use crate::{
    WriteSource,
    session::{Access, Notice},
};
use binding::state::Parameters;
use error::Result;
use query::{AtomicUpdate, codec::Catalog};

pub(super) fn bind_select(
    access: &Access<'_>, name: catalog::TableName<'_>, source: crate::QuerySource<'_>,
    types: &[Option<sql_types::SqlType>], slots: Vec<usize>, args: &[sql_types::SqlType], messages: &mut Notices,
) -> Result<query::AtomicSelect> {
    let resolver = access.resolver()?;
    let purpose = crate::select::SelectPurpose::Execute(Parameters::Prepared(types));
    let tree = crate::select::analyze_select(resolver, b"", source, purpose, || Ok(access))?.query;
    if let Some((_, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
        let mut note = Notice::new("NOTICE", sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(r#"function "{}" will be effectively temporary"#, name.table));
        note.detail = Some(format!("It depends on temporary {kind} {relation}."));
        messages.0.push(note);
    }
    query::codec::encode_atomic_select(tree, slots, args, &resolver).map_err(|e| match e {
        query::codec::Error::Catalog(err) => err.into(),
        _ => sql_error::unsupported(),
    })
}

pub(super) fn bind(
    access: &Access<'_>,
    name: catalog::TableName<'_>,
    write: WriteSource<'_>,
    messages: &mut Notices,
) -> Result<Vec<AtomicUpdate>> {
    let clause = write.node.with_clause();
    if clause.is_recursive() {
        return Err(sql_error::unsupported());
    }
    let mut updates = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    let mut temporary = None;
    for cte in clause.definitions() {
        let alias = std::str::from_utf8(cte.name.as_text())?.to_owned();
        if !names.insert(alias.clone())
            || !cte.columns.is_empty()
            || cte.materialized
            || cte.query.with_clause().definitions().len() != 0
        {
            return Err(sql_error::unsupported());
        }
        updates.push(statement(
            access,
            name.schema,
            WriteSource {
                node: cte.query,
                ..write
            },
            Some(alias),
            &mut temporary,
        )?);
    }
    let main = write.node.without_with_clause();
    updates.push(statement(
        access,
        name.schema,
        WriteSource { node: &main, ..write },
        None,
        &mut temporary,
    )?);
    if let Some((kind, relation)) = temporary {
        let mut note = Notice::new(
            "NOTICE",
            sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(r#"function "{}" will be effectively temporary"#, name.table),
        );
        note.detail = Some(format!("It depends on temporary {kind} {relation}."));
        messages.0.push(note);
    }
    Ok(updates)
}

fn statement(
    access: &Access<'_>,
    schema: &str,
    write: WriteSource<'_>,
    cte: Option<String>,
    temporary: &mut Option<(&'static str, String)>,
) -> Result<AtomicUpdate> {
    let resolver = access.resolver()?;
    let aliases = write
        .node
        .returning_aliases()
        .map(|(new, name, _)| Ok((new, std::str::from_utf8(name)?.to_owned())))
        .collect::<Result<Vec<_>>>()?;
    let returning = write.node.returning_projection();
    let plain = returning.is_none();
    let (node, projection) = match returning {
        Some(pair) => pair,
        None => (
            write.node.copy_subtree(),
            write.node.update_scope().ok_or_else(sql_error::unsupported)?,
        ),
    };
    if node.as_update().is_none() {
        return Err(sql_error::unsupported());
    }
    let target = binding::write_target(&node).ok_or_else(sql_error::unsupported)?;
    let table = access.write_target((&target.source).into(), &target.kind, None)?;
    if table.via_view {
        return Err(sql_error::unsupported());
    }
    let bound = crate::write::bind_action(
        resolver,
        WriteSource { node: &node, ..write },
        Parameters::Simple,
        &target,
        &table,
    )?;
    let query::BoundWrite::Update(query::UpdateRows {
        assignments, filter, ..
    }) = bound
    else {
        return Err(sql_error::unsupported());
    };
    let query = crate::QuerySource {
        node: &projection,
        source: write.source,
        settings: write.settings,
    };
    let purpose = crate::select::SelectPurpose::Returning {
        parameters: Parameters::Simple,
        insert: false,
    };
    let mut tree = crate::select::analyze_select(resolver, b"", query, purpose, || Ok(access))?.query;
    if plain {
        tree.projection.clear();
    }
    tree.filter = filter;
    let relation = resolver.relation_by_oid(table.catalog.id)?;
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for item in assignments {
        let query::AssignmentValue::Scalar(expression) = item.value else {
            return Err(sql_error::unsupported());
        };
        let (&num, (_, ty)) = relation
            .attributes
            .iter()
            .find(|(_, (id, _))| *id == item.column)
            .ok_or_else(sql_error::invalid_row)?;
        if columns.contains(&num) {
            return Err(sql_error::unsupported());
        }
        columns.push(num);
        values.push(query::TargetEntry {
            sql_type: Some(ty.clone()),
            expression,
            source_name: Default::default(),
            original_name: None,
            display_name: Default::default(),
            from_star: false,
            explicit_alias: false,
            parameter_template: None,
        });
    }
    tree.projection.splice(0..0, values);
    if temporary.is_none() {
        *temporary = resolver
            .temporary_view_dependency(schema, &tree)?
            .map(|(_, kind, name)| (kind, name));
    }
    let bytes = query::codec::encode(tree, &resolver).map_err(|e| match e {
        query::codec::Error::Catalog(err) => err.into(),
        _ => sql_error::unsupported(),
    })?;
    Ok(AtomicUpdate {
        cte,
        columns,
        aliases,
        query: String::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?,
    })
}

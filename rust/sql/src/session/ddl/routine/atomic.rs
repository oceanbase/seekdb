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

pub(super) fn report_temporary(messages: &mut Notices, name: &str, kind: &str, relation: &str) {
    let mut note = Notice::new(
        "NOTICE",
        sql_error::SqlState::SUCCESSFUL_COMPLETION,
        format!(r#"function "{name}" will be effectively temporary"#),
    );
    note.detail = Some(format!("It depends on temporary {kind} {relation}."));
    messages.0.push(note);
}

pub(super) fn bind_select(
    access: &Access<'_>, name: catalog::TableName<'_>, source: crate::QuerySource<'_>,
    types: &[Option<sql_types::SqlType>], slots: Vec<usize>, args: &[sql_types::SqlType], messages: &mut Notices,
) -> Result<query::AtomicSelect> {
    let resolver = access.resolver()?;
    let purpose = crate::select::SelectPurpose::Execute(Parameters::Prepared(types));
    let tree = crate::select::analyze_select(resolver, b"", source, purpose, || Ok(access))?.query;
    if let Some((_, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
        report_temporary(messages, name.table, kind, &relation);
    }
    query::codec::encode_atomic_select(tree, slots, args, &resolver).map_err(|e| match e {
        query::codec::Error::Catalog(err) => err.into(),
        _ => sql_error::unsupported(),
    })
}

pub(super) fn bind_insert(
    access: &Access<'_>,
    write: WriteSource<'_>,
    slots: Vec<usize>,
    args: &[sql_types::SqlType],
) -> Result<query::AtomicInsert> {
    let resolver = access.resolver()?;
    let mut types = slots
        .iter()
        .map(|&i| Some(args[i].clone()))
        .collect::<Vec<_>>();
    let mut slots = slots;
    let mut select = None;
    let template;
    let write = if let Some(node) = write.node.insert_select() {
        let input = crate::QuerySource {
            node,
            source: write.source,
            settings: write.settings,
        };
        let purpose = crate::select::SelectPurpose::Execute(Parameters::Prepared(&types));
        let tree =
            crate::select::analyze_select(resolver, b"", input, purpose, || Ok(access))?.query;
        types = tree
            .projection
            .iter()
            .map(|item| item.sql_type.clone())
            .collect();
        template = write
            .node
            .insert_parameter_row(types.len())
            .ok_or_else(sql_error::unsupported)?;
        select = Some(
            query::codec::encode_atomic_select(tree, std::mem::take(&mut slots), args, &resolver)
                .map_err(|e| match e {
                query::codec::Error::Catalog(err) => err.into(),
                _ => sql_error::unsupported(),
            })?,
        );
        WriteSource {
            node: &template,
            ..write
        }
    } else {
        write
    };
    let target = binding::write_target(write.node).ok_or_else(sql_error::unsupported)?;
    let table = access.write_target((&target.source).into(), &target.kind, None)?;
    if table.via_view || write.node.returning_projection().is_some() {
        return Err(sql_error::unsupported());
    }
    let query::BoundWrite::Insert(query::InsertValues {
        rows,
        on_conflict_do_nothing: false,
    }) = crate::write::bind_action(
        resolver,
        write,
        Parameters::Prepared(&types),
        &target,
        &table,
    )?
    else {
        return Err(sql_error::unsupported());
    };
    let relation = resolver.relation_by_oid(table.catalog.id)?;
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for row in rows {
        let mut cells = Vec::new();
        let mut attrs = Vec::new();
        for item in row {
            let query::AssignmentValue::Scalar(expr) = item.value else {
                return Err(sql_error::unsupported());
            };
            let (&num, _) = relation
                .attributes
                .iter()
                .find(|(_, (id, _))| *id == item.column)
                .ok_or_else(sql_error::invalid_row)?;
            attrs.push(num);
            cells.push(expr);
        }
        if values.is_empty() {
            columns = attrs;
        } else if columns != attrs {
            return Err(sql_error::unsupported());
        }
        values.push(cells);
    }
    Ok(query::AtomicInsert {
        relation: table.catalog.id,
        columns,
        rows: if select.is_some() { Vec::new() } else { values },
        select,
        slots,
    })
}

pub(super) fn bind(
    access: &Access<'_>,
    name: catalog::TableName<'_>,
    write: WriteSource<'_>,
    messages: &mut Notices,
) -> Result<Vec<AtomicUpdate>> {
    if write.node.kind() == parser::NodeKind::Merge {
        return bind_merge(access, name, write, messages).map(|statement| vec![statement]);
    }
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

fn bind_merge(
    access: &Access<'_>,
    name: catalog::TableName<'_>,
    write: WriteSource<'_>,
    messages: &mut Notices,
) -> Result<AtomicUpdate> {
    let (projection, names, split) = write
        .node
        .merge_assignment_query()
        .ok_or_else(sql_error::unsupported)?;
    crate::session::write::WritePlan::compile(access, write, Parameters::Simple)?;
    let resolver = access.resolver()?;
    let input = crate::QuerySource {
        node: &projection,
        source: write.source,
        settings: write.settings,
    };
    let purpose = crate::select::SelectPurpose::Execute(Parameters::Simple);
    let tree = crate::select::analyze_select(resolver, b"", input, purpose, || Ok(access))?.query;
    let [query::RangeTableEntry::Table(target), query::RangeTableEntry::Table(_)] =
        tree.relations.as_slice()
    else {
        return Err(sql_error::unsupported());
    };
    let columns = resolver.assignment_attributes(target.id, &names)?;
    if let Some((_, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
        report_temporary(messages, name.table, kind, &relation);
    }
    let bytes = query::codec::encode(tree, &resolver).map_err(|e| match e {
        query::codec::Error::Catalog(err) => err.into(),
        _ => sql_error::unsupported(),
    })?;
    Ok(AtomicUpdate {
        merge_insert_start: Some(split),
        cte: None,
        columns,
        aliases: Vec::new(),
        query: String::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?,
    })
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
        merge_insert_start: None,
        cte,
        columns,
        aliases,
        query: String::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?,
    })
}

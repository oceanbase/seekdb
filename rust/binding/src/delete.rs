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

use parser::{query::RelationName, Node};

use crate::{
    bind_write_from, bound_write_target, supported_identifier, table_name_matches,
    tail::{BoundTail, TailInput, TailScope},
    view::WriteTargetMode,
    RangeTableEntry, BoundWriteFrom, CatalogSnapshot, ColumnScope, Conditions,
    ParameterFacts, Predicate, BindingContext, RelationIndex, Scope, StatementContext, ParseState,
};

pub struct BoundDelete<'sql> {
    pub from: BoundWriteFrom<'sql>,
    pub targets: Vec<RelationIndex>,
    pub filter: error::Result<Option<Vec<Predicate>>>,
    pub tail: error::Result<Option<BoundTail>>,
}

pub(crate) fn bind_delete<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: StatementContext<'sql>,
    catalog: &C,
) -> error::Result<Option<BoundDelete<'sql>>> {
    let Some(delete) = syntax.as_delete() else {
        return Ok(None);
    };
    let context = StatementContext {
        query: BindingContext { unicode_column_names: true, ..context.query },
        ..context
    };
    let filter = Conditions::read(delete.filter().map(parser::AstExpr::as_node), context.query);
    let tail = TailInput::read(
        delete.order(),
        delete.limit(),
        context.query,
        TailScope::Write,
    );
    let explicit_targets = delete.targets().len() != 0;
    if !explicit_targets && (filter.is_none() || tail.is_none()) {
        return Ok(None);
    }
    let scope = ParseState::default();
    let mut frame = scope.frame(original_sql, crate::ViewScope::root(context.query.view_definitions));
    let Some(common_tables) = scope.common_tables(syntax, frame, context.query, catalog)? else {
        return Ok(None);
    };
    let ctes = crate::cte::CteScope::definitions(&common_tables, None);
    if !common_tables.is_empty() {
        frame.ctes = Some(&ctes);
    }
    let Some(from) = bind_write_from(delete.sources(), frame, context.query, WriteTargetMode::DeleteRows, context.target, catalog)? else {
        return Ok(None);
    };
    let Some(targets) = delete_write_targets(delete.targets(), &from.scope, context.query)? else {
        return Ok(None);
    };
    let implicit_target = [RelationIndex(0)];
    let target_ids = if explicit_targets { targets.as_slice() } else { &implicit_target };
    for id in target_ids {
        let relation = &from.scope[id.0].relation;
        if matches!(relation, RangeTableEntry::CommonTable { .. }) {
            return Err(crate::diagnostic::unsupported_relation(relation.visible_name(), "cannot delete from this relation"));
        }
    }
    let namespace = from.source_namespace(frame);
    let has_column_filter = filter.as_ref().is_some_and(Conditions::references_column);
    let mut filter = filter.map_or(Ok(None), |filter| {
        filter.bind(&namespace, context.query, ColumnScope::Where, catalog)
    });
    let mut tail = tail.map_or(Ok(None), |tail| {
        tail.bind(&namespace, context.query, catalog)
    });
    if scope.deferred_child_checks.get()
        || (scope.deferred_fulltext_checks.get() && (filter.is_err() || tail.is_err()))
    {
        return Ok(None);
    }
    if !explicit_targets {
        let [target] = &from.scope[..] else {
            return Ok(None);
        };
        if !bound_write_target(&target.relation, WriteTargetMode::DeleteRows) {
            return Ok(None);
        }
        if matches!(target.relation, RangeTableEntry::Table(_)) {
            let (Some(conditions), Some(order)) = (filter?, tail?) else {
                return Ok(None);
            };
            if context.safe_updates
                && (conditions.is_empty() || (order.limit.is_some() && !has_column_filter))
            {
                return Err(sql_error::unsupported());
            }
            filter = Ok(Some(conditions));
            tail = Ok(Some(order));
        }
    }
    if !common_tables.is_empty() && (matches!(filter, Ok(None)) || matches!(tail, Ok(None))) {
        return Ok(None);
    }
    Ok(Some(BoundDelete {
        from: from.into_write_from(common_tables, scope.subqueries.into_inner()),
        targets,
        filter,
        tail,
    }))
}

pub(crate) enum DeleteTargetAction {
    Unique,
    UseDefaultSchema,
    NoSchema,
    Unknown,
}

pub(crate) fn classify_delete_target(
    matches: usize, qualified: bool, has_default_schema: bool,
) -> DeleteTargetAction {
    match (matches, qualified, has_default_schema) {
        (1, _, _) => DeleteTargetAction::Unique,
        (_, true, _) => DeleteTargetAction::Unknown,
        (_, false, true) => DeleteTargetAction::UseDefaultSchema,
        (_, false, false) => DeleteTargetAction::NoSchema,
    }
}

fn delete_write_targets<'sql>(
    targets: impl ExactSizeIterator<Item = RelationName<'sql>>,
    scope: &Scope<'sql>,
    context: BindingContext<'_>,
) -> error::Result<Option<Vec<RelationIndex>>> {
    let mut bound = Vec::with_capacity(targets.len());
    for target in targets {
        let schema = target.schema.map(Node::as_text);
        let name = target.name.as_text();
        if !supported_identifier(name) || schema.is_some_and(|qualifier| !supported_identifier(qualifier)) {
            return Ok(None);
        }
        let mut matches = scope.iter().filter(|table| {
            table_name_matches(name, table.relation.visible_name(), context)
                && schema
                    .is_none_or(|qualifier| table_name_matches(qualifier, table.relation.schema(), context))
        });
        let first = matches.next();
        let second = matches.next();
        let action = classify_delete_target(
            usize::from(first.is_some()) + usize::from(second.is_some()),
            schema.is_some(),
            !context.default_schema.is_empty(),
        );
        let selected = match action {
            DeleteTargetAction::Unique => first,
            DeleteTargetAction::UseDefaultSchema => {
                let mut selected = None;
                for candidate in [first, second].into_iter().flatten().chain(matches) {
                    let Some(table) = candidate.relation.named_table() else {
                        return Ok(None);
                    };
                    if context
                        .default_schema
                        .eq_ignore_ascii_case(&table.schema)
                        && table.name.eq_ignore_ascii_case(name)
                    {
                        selected = Some(candidate);
                        break;
                    }
                }
                selected
            }
            DeleteTargetAction::NoSchema => return Err(crate::diagnostic::no_schema()),
            DeleteTargetAction::Unknown => None,
        };
        let unknown_target = || {
            let mut target = schema.map_or_else(|| name.to_vec(), |qualifier| [qualifier, b".", name].concat());
            if context.lowercase_table_names {
                target.make_ascii_lowercase();
            }
            crate::diagnostic::unsupported_relation(&target, "unknown delete target")
        };
        let Some(selected) = selected else {
            return Err(unknown_target());
        };
        let (base_name, has_alias) = match &selected.relation {
            RangeTableEntry::CommonTable { name, alias, .. } => (name.as_ref(), alias.is_some()),
            relation if bound_write_target(relation, WriteTargetMode::DeleteRows) => {
                let Some(table) = relation.named_table() else { return Ok(None) };
                (table.name.as_slice(), table.alias.is_some())
            }
            _ => return Ok(None),
        };
        if schema.is_some() && has_alias {
            return Err(unknown_target());
        }
        if bound.contains(&selected.id) {
            return Err(crate::diagnostic::duplicate_table(base_name));
        }
        bound.push(selected.id);
    }
    Ok(Some(bound))
}

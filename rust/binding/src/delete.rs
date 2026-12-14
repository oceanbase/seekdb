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
    BindError, BoundRelation, BoundWriteFrom, CatalogSnapshot, ColumnScope, Conditions,
    ParameterFacts, BoundPredicate, BindingContext, RelationId, Scope, StatementContext, WriteScope,
};

pub struct BoundDelete<'sql, E> {
    pub from: BoundWriteFrom<'sql>,
    pub targets: Vec<RelationId>,
    pub filter: Result<Option<Vec<BoundPredicate>>, BindError<E>>,
    pub tail: Result<Option<BoundTail>, BindError<E>>,
}

pub(crate) fn bind_delete<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: StatementContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundDelete<'sql, C::Error>>, BindError<C::Error>> {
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
    let scope = WriteScope::default();
    let mut frame = scope.frame(original_sql, context.query);
    let Some(common_tables) = scope.common_tables(syntax, frame, context.query, catalog)? else {
        return Ok(None);
    };
    let ctes = crate::cte::CteScope::definitions(&common_tables, None);
    if !common_tables.is_empty() {
        frame.ctes = Some(&ctes);
    }
    let Some(from) = bind_write_from(delete.sources(), frame, context.query, WriteTargetMode::DeleteRows, catalog)? else {
        return Ok(None);
    };
    let Some(targets) = delete_write_targets(delete.targets(), &from.scope, context.query)? else {
        return Ok(None);
    };
    let implicit_target = [RelationId(0)];
    let target_ids = if explicit_targets { targets.as_slice() } else { &implicit_target };
    for id in target_ids {
        let relation = &from.scope[id.0].relation;
        if matches!(relation, BoundRelation::CommonTable { .. }) {
            return Err(BindError::NonUpdatableDeleteTarget(relation.visible_name().to_vec()));
        }
    }
    let namespace = from.write_namespace(frame);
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
        let [target] = from.scope.as_slice() else {
            return Ok(None);
        };
        if !bound_write_target(&target.relation, WriteTargetMode::DeleteRows) {
            return Ok(None);
        }
        if matches!(target.relation, BoundRelation::Table(_)) {
            let (Some(conditions), Some(order)) = (filter?, tail?) else {
                return Ok(None);
            };
            if context.safe_updates
                && (conditions.is_empty() || (order.limit.is_some() && !has_column_filter))
            {
                return Err(BindError::SafeUpdatesRequiresFilter);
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
    UseDefaultDatabase,
    NoDatabase,
    Unknown,
}

pub(crate) fn classify_delete_target(
    matches: usize, qualified: bool, has_default_database: bool,
) -> DeleteTargetAction {
    match (matches, qualified, has_default_database) {
        (1, _, _) => DeleteTargetAction::Unique,
        (_, true, _) => DeleteTargetAction::Unknown,
        (_, false, true) => DeleteTargetAction::UseDefaultDatabase,
        (_, false, false) => DeleteTargetAction::NoDatabase,
    }
}

fn delete_write_targets<'sql, E>(
    targets: impl ExactSizeIterator<Item = RelationName<'sql>>,
    scope: &Scope<'sql>,
    context: BindingContext<'_>,
) -> Result<Option<Vec<RelationId>>, BindError<E>> {
    let mut bound = Vec::with_capacity(targets.len());
    for target in targets {
        let database = target.database.map(Node::as_text);
        let name = target.name.as_text();
        if !supported_identifier(name) || database.is_some_and(|db| !supported_identifier(db)) {
            return Ok(None);
        }
        let mut matches = scope.iter().filter(|table| {
            table_name_matches(name, table.relation.visible_name(), context)
                && database
                    .is_none_or(|db| table_name_matches(db, table.relation.database(), context))
        });
        let first = matches.next();
        let second = matches.next();
        let action = classify_delete_target(
            usize::from(first.is_some()) + usize::from(second.is_some()),
            database.is_some(),
            !context.default_database.is_empty(),
        );
        let selected = match action {
            DeleteTargetAction::Unique => first,
            DeleteTargetAction::UseDefaultDatabase => {
                let mut selected = None;
                for candidate in [first, second].into_iter().flatten().chain(matches) {
                    let Some(table) = candidate.relation.named_table() else {
                        return Ok(None);
                    };
                    if context
                        .default_database
                        .eq_ignore_ascii_case(&table.database)
                        && table.name.eq_ignore_ascii_case(name)
                    {
                        selected = Some(candidate);
                        break;
                    }
                }
                selected
            }
            DeleteTargetAction::NoDatabase => return Err(BindError::NoDatabase),
            DeleteTargetAction::Unknown => None,
        };
        let qualified = || {
            let mut name = if let Some(database) = database {
                [database, b".", name].concat()
            } else {
                name.to_vec()
            };
            if context.lowercase_table_names {
                name.make_ascii_lowercase();
            }
            name
        };
        let Some(selected) = selected else {
            return Err(BindError::UnknownDeleteTarget(qualified()));
        };
        let (base_name, has_alias) = match &selected.relation {
            BoundRelation::CommonTable { name, alias, .. } => (*name, alias.is_some()),
            relation if bound_write_target(relation, WriteTargetMode::DeleteRows) => {
                let Some(table) = relation.named_table() else { return Ok(None) };
                (table.name.as_slice(), table.alias.is_some())
            }
            _ => return Ok(None),
        };
        if database.is_some() && has_alias {
            return Err(BindError::UnknownDeleteTarget(qualified()));
        }
        if bound.contains(&selected.id) {
            return Err(BindError::DuplicateTable(base_name.to_vec()));
        }
        bound.push(selected.id);
    }
    Ok(Some(bound))
}

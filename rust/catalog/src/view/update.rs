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

//! Structural updatability of a stored SELECT, independent of the caller's ACL.
use super::*;
use query::{ColumnRef, Expr, Function, RangeTableEntry, RelationRef, ViewColumn};
use std::collections::BTreeMap;

impl Class {
    pub(crate) fn view_check_value(&self) -> Option<&str> {
        self.reloptions
            .as_deref()?
            .trim_matches(['{', '}'])
            .split(',')
            .find_map(|item| item.strip_prefix("check_option="))
    }
}

pub struct ViewMapping {
    pub source: RelationRef<'static>,
    pub columns: Vec<ViewColumn>,
    pub filter: Vec<query::Predicate>,
}

fn has_filter_subquery(query: &Query<'_>) -> bool {
    fn nested(expr: &Expr) -> bool {
        matches!(expr, Expr::Subquery { .. }) || expr.any_child(nested)
    }
    query.filter.iter().any(|p| p.any_child(nested))
}

/// Turn the current tuple's attributes into parameters in a standalone
/// membership query. A correlated reference belongs to the candidate
/// only if it crosses exactly the number of nested query levels.
pub(crate) fn parameterize_filter(query: &mut Query<'_>) -> Vec<Expr> {
    fn visit(query: &mut Query<'_>, depth: usize, args: &mut Vec<Expr>) {
        let mut bind = |var: query::Var, levels| {
            if levels != depth || var.relation.0 != 0 { return None; }
            let ty = var.column_type.sql_type.clone();
            let expr = Expr::Column(ColumnRef::Column(var));
            let index = args.iter().position(|arg| arg == &expr).unwrap_or_else(|| {
                args.push(expr);
                args.len() - 1
            });
            Some(Expr::Parameter(query::BoundParameter::Prepare { index, sql_type: Some(ty) }))
        };
        for condition in &mut query.filter { condition.substitute_columns(&mut bind); }
        if depth > 0 {
            for entry in &mut query.projection { entry.expression.substitute_columns(&mut bind); }
        }
        for child in &mut query.subqueries { visit(child, depth + 1, args); }
    }
    // Projection-only subqueries do not participate in membership. Drop
    // them before preparing probes and renumber the remaining references.
    fn remap(expr: &mut Expr, slots: &mut Vec<usize>) {
        if let Expr::Subquery { index, .. } = expr {
            *index = slots.iter().position(|i| *i == *index).unwrap_or_else(|| {
                slots.push(*index);
                slots.len() - 1
            });
        } else {
            expr.for_each_child_mut(|e| remap(e, slots));
        }
    }
    let mut slots = Vec::new();
    for predicate in &mut query.filter {
        predicate.for_each_child_mut(|e| remap(e, &mut slots));
    }
    let mut children = std::mem::take(&mut query.subqueries).into_iter().map(Some).collect::<Vec<_>>();
    query.subqueries = slots.into_iter().filter_map(|i| children.get_mut(i)?.take()).collect();
    let mut args = Vec::new();
    visit(query, 0, &mut args);
    args
}

impl ViewMapping {
    pub fn bind_filter(view: Oid, query: &mut Query<'_>) {
        if !has_filter_subquery(query) { return; }
        let operands = parameterize_filter(query);
        query.filter = vec![query::Predicate::Truth(Expr::Call {
            function: Function::ViewPredicate(view), return_type: Oid::BOOL.sql_type(),
            operands: operands.into(), nullable: false, sql: None,
        })];
        query.subqueries.clear();
    }

    pub const NO_SOURCE: &'static str =
        "Views that do not select from a single table or view are not automatically updatable.";

    pub const NO_COLUMNS: &'static str =
        "Views that have no updatable columns are not automatically updatable.";

    fn validate(query: &Query<'_>) -> std::result::Result<(), &'static str> {
        if query.options.distinct {
            return Err("Views containing DISTINCT are not automatically updatable.");
        }
        if query.grouping.is_some() {
            return Err("Views containing GROUP BY are not automatically updatable.");
        }
        if !query.having.is_empty() {
            return Err("Views containing HAVING are not automatically updatable.");
        }
        if query.set.is_some() {
            return Err(
                "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.",
            );
        }
        if !query.common_tables.is_empty() {
            return Err("Views containing WITH are not automatically updatable.");
        }
        if query.limit.is_some() {
            return Err("Views containing LIMIT or OFFSET are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_aggregate())
        {
            return Err("Views that return aggregate functions are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_window())
        {
            return Err("Views that return window functions are not automatically updatable.");
        }
        if query
            .projection
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
        {
            return Err(
                "Views that return set-returning functions are not automatically updatable.",
            );
        }
        if !matches!(query.relations.as_slice(), [RangeTableEntry::Table(_)])
            || (!query.subqueries.is_empty() && !has_filter_subquery(query)
                && (query.subqueries.len() != query.projection.iter()
                .filter(|t| matches!(t.expression, Expr::Subquery { .. })).count()
                || (0..query.projection.len()).any(|i| query.scalar_projection(i).is_none())))
        {
            return Err(Self::NO_SOURCE);
        }
        Ok(())
    }

    // A stored view identifies its first output by attnum 1. Only a
    // physical table can use that same ID for the hidden locator.
    pub(crate) fn rowid_source(reader: Reader<'_>, query: &Query<'_>) -> Result<bool> {
        let [RangeTableEntry::Table(source)] = query.relations.as_slice() else { return Ok(false) };
        if !query.projection.iter().any(|t| matches!(&t.expression, Expr::Column(ColumnRef::Column(var))
            if var.catalog_id() == Some(query::CatalogColumnId(ROWID_COLUMN)))) {
            return Ok(false);
        }
        Ok(source.id >= Oid(crate::FIRST) && matches!(
            reader.require::<Class>(source.id)?.relkind.as_str(), "r" | "p"))
    }

    pub(crate) fn validate_check(reader: Reader<'_>, query: &Query<'_>) -> Result<()> {
        Self::validate(query).map_err(Error::InvalidViewCheck)?;
        let rowid = Self::rowid_source(reader, query)?;
        if !query
            .projection
            .iter()
            .any(|t| Self::target(&t.expression, rowid).is_ok())
        {
            return Err(Error::InvalidViewCheck(Self::NO_COLUMNS));
        }
        Ok(())
    }

    fn target(expression: &Expr, rowid: bool) -> std::result::Result<u64, &'static str> {
        match expression {
            Expr::Column(ColumnRef::Column(var)) if var.relation.0 == 0 => match var.catalog_id() {
                Some(query::CatalogColumnId(id)) if matches!(id, TABLE_OID_COLUMN | XMIN_COLUMN | XMAX_COLUMN)
                    || rowid && id == ROWID_COLUMN => {
                    Err("View columns that refer to system columns are not updatable.")
                }
                Some(id) => Ok(id.0),
                None => Err(
                    "View columns that are not columns of their base relation are not updatable.",
                ),
            },
            Expr::Call {
                function: Function::WholeRow(..),
                ..
            } => Err("View columns that return whole-row references are not updatable."),
            _ => Err("View columns that are not columns of their base relation are not updatable."),
        }
    }

    pub fn analyze(mut query: Query<'static>, rowid: bool) -> std::result::Result<Self, &'static str> {
        Self::validate(&query)?;
        if !query.subqueries.is_empty() && !has_filter_subquery(&query) {
            for i in 0..query.projection.len() {
                query.projection[i].expression = query.scalar_projection(i).ok_or(Self::NO_SOURCE)?;
            }
        }
        let Some(RangeTableEntry::Table(source)) = query.relations.pop() else {
            return Err(Self::NO_SOURCE);
        };
        let columns = query
            .projection
            .into_iter()
            .map(|entry| {
                let expression = entry.expression;
                let target = Self::target(&expression, rowid);
                ViewColumn { expression, target }
            })
            .collect();
        Ok(Self {
            source,
            columns,
            filter: query.filter,
        })
    }
}

/// pg_relation_is_updatable returns one bit per PostgreSQL CmdType.
#[derive(Clone, Copy, Default)]
pub(crate) struct Events(u8);

impl Events {
    const UPDATE: u8 = 1 << 2;
    const INSERT: u8 = 1 << 3;
    const DELETE: u8 = 1 << 4;
    const ALL: Self = Self(Self::INSERT | Self::UPDATE | Self::DELETE);

    pub fn mask(self) -> i32 {
        self.0.into()
    }

    pub fn inserts(self) -> bool {
        self.0 & Self::INSERT != 0
    }
    pub fn updates(self) -> bool {
        self.0 & Self::UPDATE != 0
    }
    pub fn deletes(self) -> bool {
        self.0 & Self::DELETE != 0
    }
    pub fn updatable(self) -> bool {
        self.updates() && self.deletes()
    }
}

#[derive(Default)]
pub(crate) struct RelationWrites {
    pub events: Events,
    pub triggers: Events,
    /// Tables accept every user attribute. View slots map to the events
    /// supported by the corresponding attribute of their direct source.
    columns: Option<Vec<Events>>,
}

impl RelationWrites {
    pub fn column(&self, number: u64) -> Events {
        match &self.columns {
            None => self.events,
            Some(columns) => number
                .checked_sub(1)
                .and_then(|n| columns.get(n as usize))
                .copied()
                .unwrap_or_default(),
        }
    }
}

fn instead_triggers(reader: Reader<'_>, class: &Class) -> Result<Events> {
    let mut events = Events::default();
    if class.relhastriggers != 0 {
        for trigger in reader.children::<Trigger>(Oid(2701), class.oid)? {
            let kind = trigger.tgtype;
            // pg_trigger uses separate timing, row and operation bits.
            if kind & (64 | 1) != (64 | 1) {
                continue;
            }
            if kind & 4 != 0 {
                events.0 |= Events::INSERT;
            }
            if kind & 8 != 0 {
                events.0 |= Events::DELETE;
            }
            if kind & 16 != 0 {
                events.0 |= Events::UPDATE;
            }
        }
    }
    Ok(events)
}

struct ResolvedWrites {
    writes: RelationWrites,
    depth: usize,
}

/// Memoize shared view chains within a single metadata scan and snapshot.
#[derive(Default)]
pub(crate) struct WriteCapabilities {
    include_triggers: bool,
    relations: BTreeMap<Oid, ResolvedWrites>,
}

impl WriteCapabilities {
    pub fn new(include_triggers: bool) -> Self {
        Self {
            include_triggers,
            ..Default::default()
        }
    }

    pub fn get(&mut self, reader: Reader<'_>, class: &Class) -> Result<&RelationWrites> {
        self.resolve(reader, class)?;
        Ok(&self.relations[&class.oid].writes)
    }

    fn resolve(&mut self, reader: Reader<'_>, class: &Class) -> Result<()> {
        struct PendingView {
            oid: Oid,
            writes: RelationWrites,
            columns: Vec<Events>,
            targets: Vec<Option<u64>>,
            base_oid: Oid,
        }

        let mut visiting = std::collections::BTreeSet::new();
        let mut chain = Vec::new();
        let mut current = class.clone();
        loop {
            if self.relations.contains_key(&current.oid) {
                break;
            }
            let mut writes = RelationWrites::default();
            if matches!(current.relkind.as_str(), "r" | "p") {
                writes.events = Events::ALL;
                self.relations.insert(current.oid, ResolvedWrites { writes, depth: 0 });
                break;
            }
            if current.relkind != "v" || SystemView::from_oid(current.oid).is_some() {
                self.relations.insert(current.oid, ResolvedWrites { writes, depth: usize::MAX });
                break;
            }
            writes.triggers = instead_triggers(reader, &current)?;
            if self.include_triggers {
                writes.events = writes.triggers;
            }
            let (query, _) = reader.view_definition(&current)?;
            let columns = vec![writes.events; query.projection.len()];
            let rowid = ViewMapping::rowid_source(reader, &query)?;
            let Ok(mapping) = ViewMapping::analyze(query, rowid) else {
                writes.columns = Some(columns);
                self.relations.insert(current.oid, ResolvedWrites { writes, depth: usize::MAX });
                break;
            };
            let base_oid = mapping.source.id;
            // A cyclic view chain (e.g. lock_view2 <-> lock_view3) is not
            // automatically updatable and must not fail metadata scans.
            if base_oid == current.oid || visiting.contains(&base_oid) {
                writes.columns = Some(columns);
                self.relations.insert(current.oid, ResolvedWrites { writes, depth: usize::MAX });
                break;
            }
            let targets = mapping.columns.into_iter().map(|field| field.target.ok()).collect();
            let base = reader.require::<Class>(base_oid)?;
            visiting.insert(current.oid);
            chain.push(PendingView {
                oid: current.oid,
                writes,
                columns,
                targets,
                base_oid,
            });
            current = base;
        }

        while let Some(mut frame) = chain.pop() {
            let depth = match self.relations.get(&frame.base_oid) {
                Some(source) => {
                    let depth = source.depth.saturating_add(1);
                    // Match rewrite::expand_views and writable_view so metadata
                    // stays consistent regardless of cache warm-up or OID order.
                    if depth <= query::MAX_VIEW_DEPTH {
                        // DELETE only needs a writable source, even if every
                        // projected column is an expression.
                        frame.writes.events.0 |= source.writes.events.0 & Events::DELETE;
                        for (column, target) in frame.columns.iter_mut().zip(frame.targets) {
                            if let Some(id) = target {
                                column.0 |= source.writes.column(id).0;
                            }
                            column.0 |= source.writes.events.0 & Events::DELETE;
                            frame.writes.events.0 |= column.0;
                        }
                    }
                    depth
                }
                None => usize::MAX,
            };
            frame.writes.columns = Some(frame.columns);
            self.relations.insert(frame.oid, ResolvedWrites { writes: frame.writes, depth });
        }
        Ok(())
    }
}

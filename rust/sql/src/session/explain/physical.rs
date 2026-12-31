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

//! Describe a complete supported tree before execution. Slots are consumed
//! bottom-up, while the physical plan remains borrowed for measurement.
use physical_plan::OperatorKind;
use crate::select::PlanningMemory;
use super::mutation::{extend_fields, row_identity};
mod aggregate;
mod details;
mod estimate;
mod expressions;
mod format;
mod function;
mod index;
mod join;
mod merge;
pub(super) mod recursive;
mod subplan;
pub(super) use subplan::Name as SubplanName;
mod view_filter;
mod window;
pub(crate) use view_filter::ViewFilters;
mod write;
pub(super) use write::{conflict_filter, ConflictParameters};

// Parameter values are local to the selected custom plan. Keep them
// out of cached plans and the ordinary execution context.
pub(super) enum Parameters<'a> {
    Values(&'a [values::ScalarValue]),
    Fields(&'a [String]),
    Conflict(write::ConflictParameters<'a>),
    Write(&'a [values::ScalarValue], &'a ViewFilters),
}

struct Access<'a> {
    base: &'a super::Access<'a>,
    parameters: Parameters<'a>,
}

impl<'a> std::ops::Deref for Access<'a> {
    type Target = super::Access<'a>;
    fn deref(&self) -> &Self::Target {
        self.base
    }
}
use crate::{rows::BindingId, session::ReadPlan};
use physical_plan::{
    AggregateExpr, GatherMode, Inner, InnerReuse, JoinMethod, JoinOutput, Operator as PhysicalOperator,
    PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use expressions::{Label, Relation, Slots};
use index::Index;

type Node = PhysicalOperator<BindingId, catalog::Oid>;

pub(super) fn assignment(
    base: &super::Access<'_>,
    expr: &physical_expr::PhysicalExpr,
    values: &[values::ScalarValue],
) -> Option<String> {
    let access = Access {
        base,
        parameters: Parameters::Values(values),
    };
    assignment_term(&access, expr, &Slots::new())
}

fn assignment_term(
    access: &Access<'_>,
    expr: &physical_expr::PhysicalExpr,
    slots: &Slots,
) -> Option<String> {
    use physical_expr::PhysicalExprKind::*;
    // Storage assignment enforces the destination type. Display the
    // physical value expression including its own SQL conversions.
    let value = match expr.kind() {
        AssignText { input, .. }
        | AssignDecimal { input, .. }
        | AssignFloating { input, .. }
        | AssignCharacter { input, .. }
        | AssignBinary { input, .. }
        | AssignSqlValue { input, .. } => input,
        _ => expr,
    };
    expressions::term(access, value, slots, None, 0)
}

#[derive(Default)]
struct Aliases(std::collections::HashMap<String, usize>);

impl Aliases {
    fn allocate(&mut self, base: &str, initial: usize) -> String {
        // Reserve only emitted ranges. Prefer the physical leaf ordinal
        // even when workers schedule partitions out of catalog order.
        let mut suffix = initial;
        if initial == 0 {
            if let Some(next) = self.0.get(base) {
                suffix = *next;
            }
        }
        loop {
            let alias = if suffix == 0 {
                base.to_owned()
            } else {
                format!("{base}_{suffix}")
            };
            if !self.0.contains_key(&alias) {
                self.0.insert(alias.clone(), 1);
                if initial == 0 && suffix > 0 {
                    if let Some(next) = self.0.get_mut(base) {
                        *next = suffix + 1;
                    }
                }
                return alias;
            }
            suffix += 1;
        }
    }
}

impl Operator {
    fn replacement(names: &[String]) -> Self {
        use sql_types::postgres::identifier::quote;
        match names {
            [] => Self::Gate("false".into()),
            [name] => Self::EmptyScan(name.clone()),
            names => Self::EmptyJoin(
                names
                    .iter()
                    .cloned()
                    .map(quote)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        }
    }
}

// Whole-query pruning removes even the projection. Bind its output to
// the exact gate so nested empty inputs cannot inherit the root's targets.
struct Rejected {
    gate: std::sync::Weak<physical_expr::PhysicalExpr>,
    aggregate: bool,
    ranges: Vec<String>,
    slots: Slots,
}

struct Eliminated {
    gate: std::sync::Weak<physical_expr::PhysicalExpr>,
    names: Vec<String>,
    slots: Slots,
    lateral: Option<physical_plan::Projection>,
}

pub(in crate::session) struct Origins {
    targets: aggregate::Origins,
    empty_joins: Vec<Eliminated>,
    empty_groups: Vec<aggregate::EmptyGroup>,
    rejected: Option<Rejected>,
    functions: Vec<function::Origin>,
    work_tables: Vec<recursive::Origin>,
    replaced_aggregate: bool,
    relations: Vec<Relation>,
    partitions: std::cell::RefCell<Vec<(BindingId, BindingId)>>,
    parents: std::cell::RefCell<Vec<(BindingId, BindingId)>>,
    derived: Vec<Derived>,
    value_rows: Vec<(usize, sql_types::RowLayout)>,
    set_outputs: Vec<(BindingId, Slots)>,
    ranges: usize,
    view: Option<(catalog::Oid, String)>,
    expanded: bool,
    pub(super) heap_input: Option<String>,
    pub(super) write_leaves: Vec<(BindingId, String)>,
    images: Option<Box<write::Images>>,
    barriers: Vec<Barrier>,
    retained: Option<Vec<String>>,
}

struct Barrier {
    schema: Vec<u8>,
    name: Vec<u8>,
    scope: Derived,
}

// A root can move when it is embedded into its parent. For unary inline
// inputs match the binding and the path from that binding in the final tree.
// If a later rewrite changes the path, do not guess the scope boundary.
struct Derived {
    alias: String,
    columns: Vec<Option<String>>,
    merged: bool,
    retained_output: Option<sql_types::RowLayout>,
    marker: Option<std::sync::Weak<physical_expr::PhysicalExpr>>,
    input: Option<(Anchor, Vec<std::mem::Discriminant<OperatorKind<BindingId, catalog::Oid>>>)>,
}

// Set operations have several leaf bindings. Their key layout survives
// the move into the enclosing plan even when the inputs are constants.
enum Anchor {
    Scan(BindingId),
    Set(std::sync::Weak<sql_types::RowLayout>),
}

impl Anchor {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Scan(a), Self::Scan(b)) => a == b,
            (Self::Set(a), Self::Set(b)) => a.ptr_eq(b),
            _ => false,
        }
    }
}

impl Derived {
    fn capture(entry: &query::RangeTableEntry<'_>) -> Option<Self> {
        use sql_types::postgres::identifier::quote;
        let query::RangeTableEntry::Derived {
            query: inner,
            column_aliases,
            ..
        } = entry
        else {
            return None;
        };
        let alias = std::str::from_utf8(entry.visible_name()).ok()?.to_owned();
        let columns = inner
            .projection
            .iter()
            .enumerate()
            .map(|(i, target)| {
                let name = column_aliases
                    .get(i)
                    .map_or(target.display_name.as_ref(), |a| a.as_ref());
                let name = quote(std::str::from_utf8(name).ok()?.to_owned());
                Some(name)
            })
            .collect();
        Some(Self {
            alias,
            columns,
            merged: false,
            retained_output: None,
            marker: None,
            input: None,
        })
    }

    // Use an actual range instance from a direct arm, not its table OID
    // or an alias that can be reused in another query block.
    fn append_binding(node: &Node) -> Option<BindingId> {
        let Node { kind: OperatorKind::Append { children }, .. } = node else {
            return None;
        };
        children.iter().find_map(|mut input| {
            while let Some(next) = input.unary_input() {
                input = next;
            }
            if let Node { kind: OperatorKind::Scan { table, .. }, .. } = input {
                Some(*table)
            } else {
                None
            }
        })
    }

    fn marker(node: &Node) -> Option<&std::sync::Arc<physical_expr::PhysicalExpr>> {
        use physical_plan::{Projection, ProjectionItem};
        // A projection that only forwards lazy slots owns no expression.
        // Use the probe's computed target to identify its inline boundary.
        let node = if let Some(plan) = node.scalar_application() {
            &plan.probes.first()?.input
        } else {
            node
        };
        match node {
            Node { kind: OperatorKind::Limit { input, .. }, .. }
            | Node { kind: OperatorKind::Page { input, .. }, .. }
            | Node { kind: OperatorKind::Sort { input, .. }, .. }
            | Node { kind: OperatorKind::Distinct { input, .. }, .. }
            | Node { kind: OperatorKind::Filter { input, .. }, .. }
            | Node { kind: OperatorKind::LockRows { input, .. }, .. } => Self::marker(input),
            Node { kind: OperatorKind::Values { rows }, .. } => rows.first()?.first(),
            Node { kind: OperatorKind::Append { children }, .. } => children
                .iter()
                .filter(|child| matches!(child, Node { kind: OperatorKind::Values { .. }, .. } | Node { kind: OperatorKind::Projection { .. }, .. }))
                .find_map(Self::marker),
            Node { kind: OperatorKind::Projection {
                expressions: Projection::Expressions { items, .. },
                ..
            }, .. } => items.iter().find_map(|item| match item {
                ProjectionItem::Compute { expr, .. } => Some(expr),
                _ => None,
            }),
            _ => None,
        }
    }

    fn slots(&self, alias: &str) -> Slots {
        let qualifier = sql_types::postgres::identifier::quote(alias.to_owned());
        self.columns
            .iter()
            .map(|name| Some(Label::Plain(format!("{qualifier}.{}", name.as_ref()?))))
            .collect()
    }

    fn path(mut node: &Node) -> Option<(Anchor, Vec<std::mem::Discriminant<OperatorKind<BindingId, catalog::Oid>>>)> {
        let mut path = Vec::new();
        let mut layout = None;
        while let Some(input) = node.unary_input() {
            if let Node { kind: OperatorKind::SetOp { input_layout, .. }, .. } | Node { kind: OperatorKind::Distinct { input_layout, .. }, .. } = node {
                layout = Some(input_layout);
            }
            path.push(std::mem::discriminant(&node.kind));
            node = input;
        }
        let anchor = match node {
            Node { kind: OperatorKind::Scan { table, .. }, .. } => Anchor::Scan(*table),
            Node { kind: OperatorKind::Append { .. }, .. } | Node { kind: OperatorKind::MergeAppend { .. }, .. } => {
                Anchor::Set(std::sync::Arc::downgrade(layout?))
            }
            _ => return None,
        };
        Some((anchor, path))
    }

    fn boundary<'a>(&self, mut root: &'a Node) -> Option<&'a Node> {
        let (binding, child) = self.input.as_ref()?;
        let (table, path) = Self::path(root)?;
        if !binding.matches(&table) || !path.ends_with(child) {
            return None;
        }
        let mut referenced = false;
        for _ in child.len()..path.len() {
            referenced |= matches!(
                root,
                PhysicalOperator { kind: OperatorKind::Sort { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Distinct { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Filter { .. }, .. }
            );
            root = root.unary_input()?;
        }
        // A forwarding subquery with no scoped keys needs no display node.
        let hidden = matches!(root, PhysicalOperator { kind: OperatorKind::Projection {
            expressions: physical_plan::Projection::Prefix(width), input
        }, .. } if matches!(input.as_ref(), PhysicalOperator { kind: OperatorKind::Sort { input_layout, .. }, .. } if input_layout.len() > *width));
        (referenced || hidden || self.retained_output.is_some()).then_some(root)
    }
}

impl Origins {
    pub fn new(query: &query::Query<'_>) -> Self {
        Self {
            targets: Default::default(),
            empty_joins: Vec::new(),
            empty_groups: Vec::new(),
            rejected: None,
            functions: Vec::new(),
            work_tables: Vec::new(),
            replaced_aggregate: false,
            relations: Vec::new(),
            partitions: Default::default(),
            parents: Default::default(),
            value_rows: Vec::new(),
            set_outputs: Vec::new(),
            derived: query
                .relations
                .iter()
                .filter_map(Derived::capture)
                .collect(),
            ranges: query.relations.len(),
            view: None,
            expanded: false,
            heap_input: None,
            write_leaves: Vec::new(),
            images: None,
            barriers: Vec::new(),
            retained: None,
        }
    }

    fn single(&self) -> Option<&Derived> {
        if self.ranges == 1 {
            self.derived.first()
        } else {
            None
        }
    }

    fn scope(&self, node: &Node) -> Option<&Derived> {
        if self.derived.is_empty() {
            return None;
        }
        let marker = Derived::marker(node)?;
        self.derived.iter().find(|d| {
            d.marker
                .as_ref()
                .is_some_and(|m| m.as_ptr() == std::sync::Arc::as_ptr(marker))
        })
    }

    fn relation(&self, id: &BindingId) -> Option<&Relation> {
        // A partition scan has its own handle, but inherits the original
        // range's aliases, slot ordering and permissions.
        let range = self
            .partitions
            .borrow()
            .iter()
            .find_map(|(leaf, parent)| (leaf == id).then_some(*parent))
            .unwrap_or(*id);
        let original = self
            .parents
            .borrow()
            .iter()
            .find_map(|(id, original)| (*id == range).then_some(*original))
            .unwrap_or(range);
        self.relations.iter().find(|r| r.id == original)
    }
}

impl crate::select::PlanOrigins<BindingId, catalog::Oid> for Origins {
    // Combining a full set of partitions creates a new storage handle.
    // Recover a range only when every member belongs to the same instance.
    fn complete_parent(&self, leaves: &[&BindingId], parent: &BindingId) {
        if let Some(first) = leaves.first().and_then(|leaf| self.relation(leaf)) {
            if leaves
                .iter()
                .all(|leaf| self.relation(leaf).is_some_and(|r| r.id == first.id))
            {
                self.parents.borrow_mut().push((*parent, first.id));
            }
        }
    }

    fn partition(&self, parent: &BindingId, leaf: &BindingId) {
        self.partitions.borrow_mut().push((*leaf, *parent));
    }

    fn work_table(
        &mut self,
        key: &std::sync::Arc<physical_expr::PhysicalExpr>,
        work: &optimizer::WorkTable<'_>,
        columns: &[query::TargetEntry<'_>],
    ) {
        if let Some(origin) = recursive::Origin::capture(key, work, columns) {
            self.work_tables.push(origin);
        }
    }

    fn function(
        &mut self,
        function: &std::sync::Arc<physical_expr::PhysicalExpr>,
        argument: &query::Expr,
        alias: &[u8],
        columns: &[Vec<u8>],
    ) {
        if let Some(origin) = function::Origin::capture(function, argument, alias, columns) {
            self.functions.push(origin);
        }
    }

    fn rebind_function(
        &mut self,
        old: &std::sync::Arc<physical_expr::PhysicalExpr>,
        new: &std::sync::Arc<physical_expr::PhysicalExpr>,
    ) {
        if let Some(origin) = self
            .functions
            .iter_mut()
            .find(|f| f.function.as_ptr() == std::sync::Arc::as_ptr(old))
        {
            origin.function = std::sync::Arc::downgrade(new);
        }
    }

    fn rejected(
        &mut self,
        gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        query: &query::Query<'_>,
        resolver: catalog::Resolver<'_, '_>,
    ) {
        use query::{ColumnRef, Expr, RangeTableEntry};
        let mut ranges = Vec::new();
        for entry in &query.relations {
            if let RangeTableEntry::Table(table) = entry {
                if let Some(names) =
                    catalog::SystemView::from_oid(table.id).and_then(|view| view.source_aliases())
                {
                    ranges.extend(names.into_iter().map(str::to_owned));
                    continue;
                }
            }
            let Ok(name) = std::str::from_utf8(entry.visible_name()) else {
                return;
            };
            ranges.push(name.to_owned());
        }
        let slots = query
            .projection
            .iter()
            .map(|target| {
                if let Expr::Column(ColumnRef::Column(col)) = &target.expression {
                    if let RangeTableEntry::Table(table) = query.relations.get(col.relation.0)? {
                        if let Some(source) = catalog::SystemView::from_oid(table.id)
                            .and_then(|view| view.source_expression(col.catalog_id()?.0))
                        {
                            return Some(Label::Plain(source));
                        }
                    }
                }
                resolver
                    .plan_term(None, query, &target.expression, true)
                    .ok()
                    .map(Label::Plain)
            })
            .collect();
        self.rejected = Some(Rejected {
            gate: std::sync::Arc::downgrade(gate),
            aggregate: !query.having.is_empty(),
            ranges,
            slots,
        });
    }

    fn empty_join(
        &mut self,
        gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        input: &Node,
        lateral: Option<&physical_plan::Projection>,
    ) {
        if let Some((names, slots)) = self.join_inputs(input) {
            if names.len() < 2 && lateral.is_none() {
                return;
            }
            self.empty_joins.push(Eliminated {
                gate: std::sync::Arc::downgrade(gate),
                names,
                slots,
                lateral: lateral.cloned(),
            });
        }
    }

    fn empty_group(&mut self, layout: &std::sync::Arc<sql_types::RowLayout>, input: &Node) {
        if let Some(group) = aggregate::EmptyGroup::capture(self, layout, input) {
            self.empty_groups.push(group);
        }
    }

    fn retained_definitions(&mut self, owner: &query::Query<'_>) {
        // The optimizer removes definitions by ordinal. Keep their bound
        // names before removal, without retaining any query expressions.
        self.retained = Some(
            owner
                .common_tables
                .iter()
                .map(|def| String::from_utf8_lossy(&def.name).into_owned())
                .collect(),
        );
    }

    fn target_observer(&self) -> optimizer::physical_planner::TargetObserver {
        self.targets.observer()
    }

    fn root(&mut self, replaced_aggregate: bool) {
        self.replaced_aggregate = replaced_aggregate;
    }

    fn expanded(
        &mut self,
        query: &query::Query<'_>,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<()> {
        use query::RangeTableEntry;
        use sql_types::postgres::identifier::quote;
        self.expanded = true;
        // Record only names at the authorized expansion. The actual
        // boundary comes from the lowered Inline input, after pushdown.
        let mut pending = vec![query];
        while let Some(block) = pending.pop() {
            for entry in &block.relations {
                match entry {
                    RangeTableEntry::Derived { query, .. } => pending.push(query),
                    RangeTableEntry::View { table, query } => {
                        pending.push(query);
                        if !resolver.security_barrier(table.id)? {
                            continue;
                        }
                        let alias = std::str::from_utf8(entry.visible_name())?.to_owned();
                        let columns = query
                            .projection
                            .iter()
                            .enumerate()
                            .map(|(i, target)| {
                                let label = table
                                    .column_labels
                                    .as_ref()
                                    .and_then(|labels| {
                                        labels
                                            .names
                                            .iter()
                                            .find(|(id, _)| *id == i as u64 + 1)
                                            .map(|(_, name)| *name)
                                    })
                                    .unwrap_or(&target.display_name);
                                Some(quote(std::str::from_utf8(label).ok()?.to_owned()))
                            })
                            .collect();
                        self.barriers.push(Barrier {
                            schema: table.schema.clone(),
                            name: table.name.clone(),
                            scope: Derived {
                                alias,
                                columns,
                                merged: false,
                                retained_output: None,
                                marker: None,
                                input: None,
                            },
                        });
                    }
                    _ => {}
                }
            }
        }

        // Capture the visible instance before view flattening. Only a
        // direct view without qualification barriers has one scan scope.
        let [view @ query::RangeTableEntry::View { query: child, .. }] = query.relations.as_slice()
        else {
            return Ok(());
        };
        let [query::RangeTableEntry::Table(base)] = child.relations.as_slice() else {
            return Ok(());
        };
        if query.filter.is_empty()
            && child.filter.is_empty()
            && child
                .projection
                .iter()
                .all(|p| matches!(p.expression, query::Expr::Column(_)))
        {
            self.view = std::str::from_utf8(view.visible_name())
                .ok()
                .map(|name| (base.id, name.to_owned()));
        }
        Ok(())
    }

    fn scan(
        &mut self,
        scan: &optimizer::physical_planner::ScanTable<BindingId>,
        labels: Option<&query::ColumnLabels<'_>>,
    ) {
        if self.relation(&scan.handle).is_none() {
            if let Some(mut relation) = Relation::capture(scan, labels) {
                if let Some((oid, alias)) = &self.view {
                    if *oid == scan.handle.version.oid {
                        relation.alias.clone_from(alias);
                    }
                }
                self.relations.push(relation);
            }
        }
    }

    fn inline(
        &mut self,
        origin: &optimizer::physical_planner::ColumnOrigin,
        input: &Inner<BindingId, catalog::Oid>,
        columns: &[query::TargetEntry<'_>],
        aliases: &[std::borrow::Cow<'_, [u8]>],
    ) {
        if let Inner::Query(plan) = input {
            // The outer side of a join drops its standalone output layout.
            // ValueRows owns a nonempty child buffer that moves intact into
            // the parent. Keep the exact types before projection can discard
            // fields or reorder them. The address is only an identity key.
            if let Node { kind: OperatorKind::ValueRows { children }, .. } = &plan.root {
                if !children.is_empty() {
                    self.value_rows
                        .push((children.as_ptr() as usize, plan.output.clone()));
                }
            }
            if let Some(key) = Derived::append_binding(&plan.root) {
                if columns.len() == plan.output.len()
                    && origin.schema.is_empty()
                    && !origin.alias.is_empty()
                {
                    use sql_types::postgres::identifier::quote;
                    let alias = quote(String::from_utf8_lossy(&origin.alias).into_owned());
                    let labels = columns
                        .iter()
                        .enumerate()
                        .map(|(i, target)| {
                            let name = aliases
                                .get(i)
                                .map_or(target.display_name.as_ref(), |n| n.as_ref());
                            let name = quote(std::str::from_utf8(name).ok()?.to_owned());
                            Some(Label::Plain(format!("{alias}.{name}")))
                        })
                        .collect();
                    self.set_outputs.push((key, labels));
                }
            }
        }
        let (Some(scope), Inner::Query(plan)) = (
            if origin.schema.is_empty() {
                self.derived
                    .iter_mut()
                    .find(|d| d.alias.as_bytes() == origin.alias)
            } else {
                self.barriers
                    .iter_mut()
                    .find(|v| {
                        v.schema == origin.schema
                            && v.name == origin.table
                            && v.scope.alias.as_bytes() == origin.alias
                    })
                    .map(|v| &mut v.scope)
            },
            input,
        ) else {
            return;
        };
        if scope.columns.len() >= plan.output.len() {
            // ordered_subquery may remove an unused suffix. Visible ordinals
            // of the remaining columns are unchanged.
            scope.columns.truncate(plan.output.len());
            scope.input = Derived::path(&plan.root);
            if self.retained.is_some() {
                scope.retained_output = Some(plan.output.clone());
            }
            scope.merged = matches!(plan.root, PhysicalOperator { kind: OperatorKind::MergeAppend { .. }, .. });
            // The plan may move. Record the bound projection or VALUES output
            // so EXPLAIN can identify it without retaining a discarded branch.
            scope.marker = Derived::marker(&plan.root).map(std::sync::Arc::downgrade);
        }
    }
}

#[derive(PartialEq)]
enum Algorithm {
    Merge(Vec<String>),
    Hash(Vec<String>),
    ParallelHash(Vec<String>),
    NestedLoop { ordered_lookup: Option<String> },
}

#[derive(PartialEq)]
enum Aggregation {
    Plain,
    Sorted,
    Hashed,
    Mixed,
}

#[derive(PartialEq)]
struct Grouping {
    hash: bool,
    keys: Vec<String>,
    sort: Vec<String>,
}

#[derive(PartialEq)]
struct SortRun {
    method: &'static str,
    space_kb: usize,
    spilled: bool,
}

impl From<executor::SortStats> for SortRun {
    fn from(stats: executor::SortStats) -> Self {
        Self {
            method: if stats.bounded {
                "top-N heapsort"
            } else {
                "heapsort"
            },
            space_kb: stats.bytes.div_ceil(1024),
            spilled: stats.spilled,
        }
    }
}

// A command is executed once per statement, outside recursive iterations.
// Identical target names do not identify the same write.
pub(super) struct Action {
    pub operation: &'static str,
    pub relation: String,
    pub schema: Option<String>,
    pub alias: Option<String>,
    pub targets: Vec<Leaf>,
    pub tuples: Option<[u64; 4]>,
    pub reads: Option<super::BufferReads>,
    pub details: Vec<ActionDetail>,
}

pub(super) struct Leaf {
    pub name: String,
    pub schema: Option<String>,
    pub alias: String,
}

pub(super) enum ActionDetail {
    Text(&'static str, String),
    Count(&'static str, u64),
    Removed(&'static str, u64),
    Arbiters(Vec<String>),
}

impl PartialEq for Action {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TablePath {
    Sequential,
    Lookup,
    Range,
}

impl TablePath {
    fn serial(selection: &PrimaryKeySelection) -> Self {
        match selection {
            PrimaryKeySelection::Full => Self::Sequential,
            PrimaryKeySelection::Point(_) => Self::Lookup,
            PrimaryKeySelection::Range { .. } => Self::Range,
        }
    }
}

#[derive(PartialEq)]
enum Operator {
    Modification(Box<Action>),
    Recursive(recursive::Union),
    WorkTable {
        name: String,
        alias: String,
    },
    Transition {
        name: String,
        alias: String,
    },
    Cte {
        name: String,
        alias: String,
    },
    BitmapCombine {
        intersection: bool,
    },
    BitmapIndex {
        name: String,
        condition: Option<String>,
    },
    Scan {
        path: TablePath,
        name: String,
        alias: String,
        schema: Option<String>,
        index: Option<Index>,
        parallel: bool,
        disabled: bool,
    },
    Gather {
        merge: bool,
        single: bool,
        planned: usize,
        launched: Option<usize>,
    },
    Function {
        name: Option<String>,
        schema: Option<String>,
        alias: String,
        call: Option<String>,
    },
    Values(String),
    SetOp {
        command: sql_types::query::SetOperator,
        hashed: bool,
    },
    Append {
        parallel: bool,
    },
    MergeAppend(Vec<String>),
    MergeOrder {
        keys: Vec<String>,
        runs: Option<(u64, u64)>,
    },
    Result,
    ProjectSet,
    Sample {
        method: &'static str,
        percent: String,
        seed: Option<String>,
    },
    Membership {
        restrictions: Vec<String>,
        prefilter: Option<Id>,
    },
    Window {
        storage: Option<executor::WindowStats>,
        definition: String,
        run: Vec<String>,
        pass: bool,
    },
    ReplacedAggregate(&'static str),
    Gate(String),
    Unique,
    EmptyAggregate,
    EmptyScan(String),
    EmptyJoin(String),
    Subquery(String),
    Sort {
        keys: Vec<String>,
        presorted: usize,
        stats: Option<SortRun>,
    },
    Limit(Vec<String>),
    LockRows {
        targets: Vec<String>,
        mode: &'static str,
        wait: &'static str,
        skipped: Option<f64>,
    },
    Group(Vec<String>),
    Aggregate {
        disabled: bool,
        phase: aggregate::Phase,
        strategy: Aggregation,
        groups: Vec<String>,
        sets: Vec<Grouping>,
    },
    Hash,
    ParallelHash,
    Materialize,
    Probe {
        kind: &'static str,
        strategy: &'static str,
        condition: String,
        cache: Option<executor::CacheStats>,
    },
    Memoize {
        keys: Vec<String>,
        mode: &'static str,
        cache: Option<executor::CacheStats>,
    },
    Join {
        disabled: bool,
        kind: &'static str,
        algorithm: Algorithm,
        residual: Vec<String>,
        prefilter: Option<Id>,
        unique: bool,
        rejected: Option<f64>,
    },
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Node(&'a Node),
    Recursive(&'a Node, recursive::Part),
    InnerBuild(&'a Node),
    FilteredBuild(&'a Node),
    Probes(&'a Node),
    MembershipRead(&'a Node),
    Hash(&'a Node),
    MergeInput(&'a Node, usize),
    ScanInput(&'a Node, usize),
    GuardedScan { scan: &'a Node, filter: &'a Node },
}

#[derive(Clone, Copy, PartialEq)]
struct Id(usize);

#[derive(Clone, Copy)]
pub(super) enum Runtime<T = u64> {
    NotRequested,
    Unavailable,
    NeverExecuted,
    Measured {
        rows: T,
        loops: u64,
        removed: Option<T>,
        // Accumulate nanoseconds, then expose per-loop milliseconds.
        timing: Option<[T; 2]>,
    },
}

impl Runtime {
    fn from_stats(stats: executor::NodeStats, removed: Option<u64>) -> Self {
        Self::observed(stats.loops, stats.rows, removed).with_time(stats.elapsed().map(Into::into))
    }

    pub(super) fn nanos([startup, total]: [std::time::Duration; 2]) -> Option<[u64; 2]> {
        Some([
            startup.as_nanos().try_into().ok()?,
            total.as_nanos().try_into().ok()?,
        ])
    }

    pub(super) fn observed(loops: u64, rows: u64, removed: Option<u64>) -> Self {
        if loops == 0 {
            Self::NeverExecuted
        } else {
            Self::measured(rows, loops, removed)
        }
    }

    fn measured(rows: u64, loops: u64, removed: Option<u64>) -> Self {
        if loops == 0 {
            return Self::Unavailable;
        }
        Self::Measured {
            rows,
            loops,
            removed,
            timing: None,
        }
    }

    fn with_time(mut self, elapsed: Option<[std::time::Duration; 2]>) -> Self {
        if let Self::Measured { timing, .. } = &mut self {
            *timing = elapsed.and_then(Self::nanos);
        }
        self
    }

    // Preserve integral counts across rescans, even when a recursive
    // statement creates a fresh physical plan for each iteration.
    fn per_loop(self) -> Runtime<f64> {
        match self {
            Self::NotRequested => Runtime::NotRequested,
            Self::Unavailable => Runtime::Unavailable,
            Self::NeverExecuted => Runtime::NeverExecuted,
            Self::Measured {
                rows,
                loops,
                removed,
                timing,
            } => {
                let average = |n: u64| n as f64 / loops as f64;
                Runtime::Measured {
                    rows: average(rows),
                    loops,
                    removed: removed.map(average),
                    timing: timing.map(|pair| pair.map(|ns| average(ns) / 1_000_000.0)),
                }
            }
        }
    }
}

#[derive(PartialEq)]
pub(super) enum Role {
    CycleValues,
    WriteInput,
    Definition(String),
    Attached(subplan::Name),
    Outer,
    Inner,
    Member,
}

#[derive(PartialEq)]
struct Edge {
    child: Id,
    role: Role,
}

// The plan only needs to live until its own execution has been measured.
// A materialized definition can release it before its consumers are planned.
struct Evidence<'a> {
    source: Source<'a>,
    filtered_by: Option<&'a Node>,
}

struct WorkerRun {
    number: usize,
    runtime: Runtime,
    sort: Option<SortRun>,
}

struct Step {
    op: Operator,
    children: Vec<Edge>,
    filter: Vec<String>,
    output: Vec<String>,
    estimate: Option<estimate::Estimate>,
    memory: PlanningMemory,
    workers: Vec<WorkerRun>,
    runtime: Runtime,
    fallbacks: u64,
}

pub(in crate::session) struct Plan {
    steps: Vec<Step>,
}

impl Description<'_> {
    pub(in crate::session) fn track_memory(&mut self, plan: &ReadPlan, enabled: bool) {
        if let Some(root) = self.steps.last_mut().filter(|_| enabled) {
            // Charge the compiled input once. It may supply many execution loops.
            root.memory += plan.planning_memory();
        }
    }

    // A session worker executes the whole scalar plan. The Gather owns
    // the delivery count even when worker launch falls back to the leader.
    pub(super) fn finish_read(
        self,
        mode: crate::session::parallel::Mode,
        delivery: Option<(usize, u64)>,
        skipped: bool,
    ) -> Plan {
        let mut plan = self.finish();
        if matches!(
            mode,
            crate::session::parallel::Mode::SingleCopy
        ) {
            let child = Id(plan.steps.len() - 1);
            let output = plan.steps[child.0]
                .output
                .iter()
                .map(|s| format!("({s})"))
                .collect();
            let runtime = match delivery {
                Some((_, rows)) => Runtime::measured(rows, 1, None),
                None if skipped => Runtime::NeverExecuted,
                None => Runtime::NotRequested,
            };
            plan.step(
                Operator::Gather {
                    merge: false,
                    single: true,
                    planned: 1,
                    launched: delivery.map(|d| d.0),
                },
                vec![Edge {
                    child,
                    role: Role::Outer,
                }],
                output,
                runtime,
            );
        }
        plan
    }

    pub(in crate::session) fn finish(self) -> Plan {
        Plan { steps: self.steps }
    }
}

impl Plan {
    pub(in crate::session) fn add_memory(&mut self, memory: PlanningMemory) {
        if let Some(root) = self.steps.last_mut() {
            root.memory += memory;
        }
    }

    pub(super) fn memory_kb(&self) -> (usize, usize) {
        let mut memory = PlanningMemory::default();
        for step in &self.steps {
            memory += step.memory;
        }
        // Some auxiliary commands build the operator tree directly, without
        // a CompiledQuery. Count its actual node and edge storage in that case.
        if memory.allocated_bytes == 0 {
            memory.used_bytes = std::mem::size_of_val(self.steps.as_slice());
            memory.allocated_bytes = self.steps.capacity() * std::mem::size_of::<Step>();
            for step in &self.steps {
                memory.used_bytes += std::mem::size_of_val(step.children.as_slice());
                memory.allocated_bytes += step.children.capacity() * std::mem::size_of::<Edge>();
            }
        }
        (memory.used_bytes.div_ceil(1024), memory.allocated_bytes.div_ceil(1024))
    }

    fn step(
        &mut self,
        op: Operator,
        children: Vec<Edge>,
        output: Vec<String>,
        runtime: Runtime,
    ) -> Id {
        let id = Id(self.steps.len());
        self.steps.push(Step {
            op,
            children,
            output,
            estimate: None,
            memory: Default::default(),
            workers: Vec::new(),
            runtime,
            filter: Vec::new(),
            fallbacks: 0,
        });
        id
    }

    // A definition owns its own slot namespace and measurements. Only
    // the postorder step IDs need relocating when joining the trees.
    fn append(mut self, steps: &mut Vec<Step>) -> Id {
        let base = steps.len();
        for step in &mut self.steps {
            for edge in &mut step.children {
                edge.child.0 += base;
            }
            if let Operator::Join {
                prefilter: Some(id),
                ..
            }
            | Operator::Membership {
                prefilter: Some(id),
                ..
            } = &mut step.op
            {
                id.0 += base;
            }
        }
        steps.append(&mut self.steps);
        Id(steps.len() - 1)
    }

    pub(super) fn write_action(
        action: Action,
        inputs: Vec<(Role, Plan)>,
        returning: Option<Plan>,
        mut output: Vec<String>,
        runtime: Runtime,
    ) -> Self {
        let mut plan = Self { steps: Vec::new() };
        let mut children: Vec<_> = inputs
            .into_iter()
            .map(|(role, input)| Edge {
                child: input.append(&mut plan.steps),
                role,
            })
            .collect();
        let mut projection_memory = PlanningMemory::default();
        if let Some(returning) = returning {
            returning.append(&mut plan.steps);
            let projection = plan.steps.pop().expect("RETURNING projection");
            projection_memory = projection.memory;
            output = projection.output;
            children.extend(projection.children);
        }
        plan.step(
            Operator::Modification(Box::new(action)),
            children,
            output,
            runtime,
        );
        plan.add_memory(projection_memory);
        plan
    }

    pub(in crate::session) fn with_definitions(self, definitions: Vec<(String, Self)>) -> Self {
        if definitions.is_empty() {
            return self;
        }
        let mut steps = Vec::new();
        let mut children = Vec::with_capacity(definitions.len());
        for (name, plan) in definitions {
            children.push(Edge {
                child: plan.append(&mut steps),
                role: Role::Definition(name),
            });
        }
        let root = self.append(&mut steps);
        children.append(&mut steps[root.0].children);
        steps[root.0].children = children;
        Self { steps }
    }
}

pub(in crate::session) struct Description<'a> {
    steps: Vec<Step>,
    evidence: Vec<Evidence<'a>>,
    pending: std::collections::HashMap<usize, Vec<Label>>,
    aliases: Aliases,
    subplans: usize,
    windows: usize,
    verbose: bool,
}

// A display step may absorb a forwarding projection or a scan filter.
// Keep the actual input width even when a hidden slot has no public name.
struct Input {
    id: Id,
    slots: Slots,
    proof: Option<join::Proof>,
}

// A forwarding projection can erase a literal's type. Only the exact
// output or input layout at that edge may restore the missing domain.
#[derive(Clone, Copy)]
enum OutputTypes<'a> {
    Layout(&'a sql_types::RowLayout),
    Element(sql_types::Oid),
    Row(&'a [sql_types::SqlType]),
    Columns(&'a [crate::SelectColumn]),
    Projection {
        items: &'a [physical_plan::ProjectionItem],
        prefix: usize,
        output: Option<&'a sql_types::RowLayout>,
    },
    JoinOuter(&'a physical_plan::JoinCondition<BindingId, catalog::Oid>),
}

impl OutputTypes<'_> {
    fn resolve(self, access: &Access<'_>, slots: &mut Slots) -> Option<()> {
        if !slots.iter().any(|v| matches!(v, Some(Label::Constant(_)))) {
            return Some(());
        }
        let mut bind = |index: usize, prefix: usize, ty: &sql_types::SqlType| {
            if let Some(Some(label @ Label::Constant(..))) =
                index.checked_sub(prefix).and_then(|i| slots.get_mut(i))
            {
                label.resolve_constant(access, ty)?;
            }
            Some(())
        };
        match self {
            Self::Projection {
                items,
                prefix,
                output,
            } => {
                use physical_plan::ProjectionItem;
                for (i, item) in items.iter().enumerate() {
                    match item {
                        ProjectionItem::Compute { expr, .. } => {
                            let mut status = Some(());
                            expr.visit_input_types(&mut |slot, ty| {
                                status = status.and_then(|()| bind(slot.0, prefix, ty));
                            });
                            status?;
                        }
                        ProjectionItem::Forward(slot) => {
                            if let Some(layout) = output {
                                bind(slot.0, prefix, &layout.column(i)?.sql_type)?;
                            }
                        }
                        ProjectionItem::Constant(..) => {}
                    }
                }
                return Some(());
            }
            Self::JoinOuter(condition) => {
                // ON sees a prefix of ancestors followed by the left and
                // right rows. Only the local outer range belongs to this arm.
                let mut status = Some(());
                for test in &condition.predicates {
                    test.visit_input_types(&mut |slot, ty| {
                        status = status.and_then(|()| bind(slot.0, condition.parent_width, ty));
                    });
                }
                return status;
            }
            _ => {}
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            if let Some(label @ Label::Constant(..)) = slot {
                let element;
                let ty = match self {
                    Self::Element(oid) => {
                        if i != 0 {
                            return None;
                        }
                        element = oid.sql_type();
                        &element
                    }
                    Self::Layout(layout) => &layout.column(i)?.sql_type,
                    Self::Row(types) => types.get(i)?,
                    Self::Columns(columns) => &columns.get(i)?.descriptor.sql_type,
                    Self::Projection { .. } | Self::JoinOuter(_) => unreachable!(),
                };
                label.resolve_constant(access, ty)?;
            }
        }
        Some(())
    }
}

enum Task<'a> {
    Visit(&'a Node),
    Apply(subplan::Application<'a>),
    Table(&'a BindingId, Source<'a>),
    Finish(&'a Node),
    ResolveOutput(OutputTypes<'a>),
    Definition(&'a str),
    SourceFlag(bool),
    EnterOuter(usize),
    EnterPair(usize),
    BoundOuter(Slots),
    LeaveOuter,
    BindOuter(usize),
}

impl<'a> Task<'a> {
    // Forwarding cursors leave the surviving slot ordinals unchanged.
    // Stop at the first real consumer, before projections remap them.
    fn consumer(todo: &[Self], columns: &'a [crate::SelectColumn]) -> Option<OutputTypes<'a>> {
        use physical_plan::Projection as Project;
        let mut prefix = 0;
        for (i, task) in todo.iter().enumerate().rev() {
            if let Self::BindOuter(width) = task {
                prefix += width;
                continue;
            }
            return match task {
                Self::Finish(
                    PhysicalOperator { kind: OperatorKind::Limit { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Filter { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Page { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::LockRows { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Projection {
                        expressions: Project::Prefix(_),
                        ..
                    }, .. },
                ) => continue,
                Self::Finish(PhysicalOperator { kind: OperatorKind::Projection {
                    expressions: Project::Expressions { items, .. },
                    ..
                }, .. }) => Some(OutputTypes::Projection {
                    items,
                    prefix,
                    output: todo[..i]
                        .last()
                        .and_then(Task::input_layout)
                        .map(|v| v.as_ref()),
                }),
                _ if prefix != 0 => None,
                Self::ResolveOutput(types) => Some(*types),
                _ => task
                    .input_layout()
                    .map(|layout| OutputTypes::Layout(layout)),
            };
        }
        (prefix == 0).then_some(OutputTypes::Columns(columns))
    }

    fn input_layout(&self) -> Option<&'a std::sync::Arc<sql_types::RowLayout>> {
        match self {
            Self::Finish(
                PhysicalOperator { kind: OperatorKind::WindowAggregates { input_layout, .. }, .. }
                | PhysicalOperator { kind: OperatorKind::WindowRows { input_layout, .. }, .. }
                | PhysicalOperator { kind: OperatorKind::Aggregate { input_layout, .. }, .. }
                | PhysicalOperator { kind: OperatorKind::Sort { input_layout, .. }, .. }
                | PhysicalOperator { kind: OperatorKind::Distinct { input_layout, .. }, .. }
                | PhysicalOperator { kind: OperatorKind::SetOp { input_layout, .. }, .. },
            ) => Some(input_layout),
            _ => None,
        }
    }
}

fn visit_inner<'a>(
    todo: &mut Vec<Task<'a>>,
    inner: &'a Inner<BindingId, catalog::Oid>,
    source: Source<'a>,
) {
    match inner {
        Inner::Table(id) => todo.push(Task::Table(id, source)),
        Inner::Query(query) => {
            // Resolve folded payloads before NULL extension or a later
            // index probe consumes the joined row.
            todo.push(Task::ResolveOutput(OutputTypes::Layout(&query.output)));
            todo.push(Task::Visit(&query.root));
        }
    }
}

fn append_members(node: &Node) -> Option<&[Node]> {
    match node {
        Node { kind: OperatorKind::Append { children }, .. } | Node { kind: OperatorKind::ValueRows { children }, .. } if !children.is_empty() => {
            Some(children)
        }
        Node { kind: OperatorKind::MergeAppend { children, .. }, .. } => Some(children.as_slice()),
        _ => None,
    }
}

fn untag(member: &Node) -> Option<(&Node, bool)> {
    use physical_plan::{Projection, ProjectionItem};
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = member
    else {
        return None;
    };
    let (ProjectionItem::Constant(flag, _), items) = items.split_last()? else {
        return None;
    };
    if items
        .iter()
        .enumerate()
        .any(|(i, item)| !matches!(item, ProjectionItem::Forward(slot) if slot.0==i))
    {
        return None;
    }
    Some((
        input,
        match flag.truth().ok()? {
            values::Truth::True => true,
            values::Truth::False => false,
            values::Truth::Unknown => return None,
        },
    ))
}

fn sort_keys(
    keys: &[physical_plan::SortKey],
    input_layout: &sql_types::RowLayout,
    slots: &Slots,
) -> Option<Vec<String>> {
    if input_layout.len() != slots.len() {
        return None;
    }
    keys.iter()
        .map(|k| {
            let label = slots
                .get(k.slot.0)?
                .as_ref()?
                .key(&input_layout.column(k.slot.0)?.sql_type)?;
            sort_key(k, label)
        })
        .collect()
}

fn sort_key(k: &physical_plan::SortKey, mut label: String) -> Option<String> {
    if k.comparison != sql_types::query::SortComparison::Default {
        return None;
    }
    if k.descending {
        label.push_str(" DESC");
    }
    if k.descending != k.nulls_first {
        label.push_str(if k.nulls_first {
            " NULLS FIRST"
        } else {
            " NULLS LAST"
        });
    }
    Some(label)
}

impl Evidence<'_> {
    fn workers(&self, metrics: &executor::PlanMetrics, step: &Step) -> Vec<WorkerRun> {
        let owner = match self.source {
            Source::Node(node) | Source::InnerBuild(node) | Source::FilteredBuild(node)
            | Source::Hash(node) | Source::Probes(node) => node,
            _ => return Vec::new(),
        };
        // A folded filter owns the output count.
        let output = self.filtered_by.unwrap_or(owner);
        let mut runs = Vec::new();
        for (number, stats) in metrics.workers(output) {
            let runtime = match self.source {
                Source::Node(_) if stats.loops > 0 => {
                    Runtime::from_stats(stats, stats.rows_removed.filter(|_| !step.filter.is_empty()))
                }
                Source::InnerBuild(_) | Source::FilteredBuild(_) | Source::Hash(_) => {
                    let Some(build) = stats.build.filter(|b| b.attempts > 0 && b.fallbacks == 0) else { continue };
                    let rows = if matches!(self.source, Source::InnerBuild(_)) {
                        build.build_rows
                    } else {
                        build.stored_rows
                    };
                    let removed = matches!(self.source, Source::FilteredBuild(_))
                        .then(|| build.build_rows - build.stored_rows);
                    Runtime::measured(rows, build.attempts, removed)
                }
                Source::Probes(_) => {
                    let Some(probes) = stats.probes.filter(|p| p.loops > 0) else { continue };
                    Runtime::measured(probes.rows, probes.loops, None)
                }
                _ => continue,
            };
            let sort = stats.sort.map(SortRun::from);
            runs.push(WorkerRun { number, runtime, sort });
        }
        runs
    }
}

impl<'a> Description<'a> {
    // Every supported explicit node is instrumented by instantiate.
    // Implicit operations must provide their own evidence of execution.
    pub fn attach(&mut self, metrics: &executor::PlanMetrics) {
        for index in 0..self.steps.len() {
            let (inputs, remaining) = self.steps.split_at_mut(index);
            let step = &mut remaining[0];
            let evidence = &self.evidence[index];
            if let (
                Operator::Memoize { cache, .. } | Operator::Probe { cache, .. },
                Source::Probes(owner),
            ) = (&mut step.op, evidence.source)
            {
                *cache = metrics.get(owner).and_then(|s| s.cache);
            }
            step.workers = evidence.workers(metrics, step);
            step.runtime = match evidence.source {
                // The initial comparison can reject an invocation before
                // it opens the scan. Count only tuples actually scanned.
                Source::GuardedScan { scan, filter } => match metrics.get(scan) {
                    Some(s) if s.loops > 0 => {
                        match metrics.get(filter).and_then(|f| f.rows_removed) {
                            Some(n) if n <= s.rows => {
                                Runtime::measured(s.rows - n, s.loops, Some(n))
                            }
                            _ => Runtime::Unavailable,
                        }
                    }
                    _ => Runtime::NeverExecuted,
                },
                Source::Recursive(owner, part) => part.runtime(owner, metrics, step),
                Source::ScanInput(owner, ordinal) => match metrics.scan_input(owner, ordinal) {
                    Some(s) if s.loops > 0 => Runtime::measured(s.rows, s.loops, None),
                    Some(_) => Runtime::NeverExecuted,
                    None if metrics.get(owner).is_some_and(|s| s.loops > 0) => Runtime::Unavailable,
                    None => Runtime::NeverExecuted,
                },
                Source::MergeInput(owner, side) => match metrics.merge_inputs(owner) {
                    Some(inputs) if inputs[side].loops > 0 => {
                        let s = inputs[side];
                        if let Operator::MergeOrder { runs, .. } = &mut step.op {
                            *runs = Some((s.sorts, s.loops - s.sorts));
                        }
                        Runtime::measured(s.rows, s.loops, None)
                    }
                    Some(_) => Runtime::NeverExecuted,
                    None if metrics.get(owner).is_none() => Runtime::NeverExecuted,
                    None => Runtime::Unavailable,
                },
                Source::MembershipRead(owner) => match metrics.get(owner) {
                    None => Runtime::NeverExecuted,
                    Some(s) => {
                        // After a failed build the same source is reopened.
                        // Include both the partial pass and every rescan.
                        let mut reads = s.probes.unwrap_or_default();
                        if let Some(build) = s.build {
                            reads.rows += build.build_rows;
                            reads.loops += build.attempts;
                        }
                        if reads.loops == 0 {
                            Runtime::NeverExecuted
                        } else {
                            Runtime::measured(reads.rows, reads.loops, None)
                        }
                    }
                },
                Source::Probes(owner) if matches!(step.op, Operator::Probe { .. }) => {
                    match metrics.get(owner).and_then(|s| s.probes) {
                        Some(p) if p.loops > 0 => Runtime::measured(p.rows, p.loops, None),
                        _ => Runtime::NeverExecuted,
                    }
                }
                Source::Probes(owner) => match metrics.get(owner) {
                    None => Runtime::NeverExecuted,
                    Some(s) if s.build.is_some_and(|b| b.fallbacks > 0) => {
                        if matches!(step.op, Operator::Materialize)
                            && matches!(owner, Node { kind: OperatorKind::Projection { .. }, .. })
                        {
                            step.fallbacks = s.build.map_or(0, |b| b.fallbacks);
                        }
                        Runtime::Unavailable
                    }
                    Some(s) => match s.probes {
                        Some(p) if p.loops > 0 => Runtime::measured(p.rows, p.loops, None),
                        Some(_) => Runtime::NeverExecuted,
                        None => Runtime::Unavailable,
                    },
                },
                Source::FilteredBuild(owner) | Source::InnerBuild(owner) | Source::Hash(owner) => {
                    match metrics.get(owner) {
                        None => Runtime::NeverExecuted,
                        Some(s) => match s.build {
                            Some(h) if h.fallbacks == 0 => {
                                let filtered = matches!(evidence.source, Source::FilteredBuild(_));
                                let rows = if filtered || matches!(evidence.source, Source::Hash(_))
                                {
                                    h.stored_rows
                                } else {
                                    h.build_rows
                                };
                                Runtime::measured(
                                    rows,
                                    h.attempts,
                                    filtered.then(|| h.build_rows - h.stored_rows),
                                )
                            }
                            None if (matches!(evidence.source, Source::FilteredBuild(_))
                                || matches!(owner, Node { kind: OperatorKind::Join { method: JoinMethod::ParameterizedHash { .. }, .. }, .. }))
                                && s.probes.is_some_and(|p| p.loops == 0) =>
                            {
                                Runtime::NeverExecuted
                            }
                            None if matches!(
                                owner,
                                Node { kind: OperatorKind::SubqueryFilter { .. }, .. } | Node { kind: OperatorKind::Scan { .. }, .. }
                            ) =>
                            {
                                Runtime::NeverExecuted
                            }
                            // Joins and membership filters report their own fallback.
                            // An integer probe builds directly on the scan or driver.
                            Some(h)
                                if matches!(evidence.source, Source::Hash(_))
                                    && (matches!(owner, Node { kind: OperatorKind::Scan { .. }, .. })
                                        || owner.scalar_application().is_some()) =>
                            {
                                step.fallbacks = h.fallbacks;
                                Runtime::Unavailable
                            }
                            // Partial build reads do not cover subsequent rescans.
                            _ => Runtime::Unavailable,
                        },
                    }
                }
                Source::Node(node) => {
                    if let Operator::Membership {
                        restrictions,
                        prefilter,
                    } = &mut step.op
                    {
                        step.fallbacks = metrics
                            .get(node)
                            .and_then(|s| s.build)
                            .map_or(0, |b| b.fallbacks);
                        if let Some(scan) = prefilter.filter(|_| step.fallbacks > 0) {
                            // The unbuffered probe must check even the local
                            // predicates evaluated during the partial fill.
                            restrictions.extend(inputs[scan.0].filter.iter().cloned());
                        }
                    }
                    if let Operator::Gather { launched, .. } = &mut step.op {
                        *launched = metrics.get(node).and_then(|m| m.workers_launched);
                    }
                    if let Operator::Join {
                        residual,
                        prefilter,
                        rejected,
                        ..
                    } = &mut step.op
                    {
                        if let Some(stats) = metrics.get(node) {
                            step.fallbacks = stats.build.map_or(0, |h| h.fallbacks);
                            // A failed prefilter build rechecks the predicates
                            // for every pair during the unbuffered rescans.
                            if let Some(id) = prefilter.filter(|_| step.fallbacks > 0) {
                                residual.clone_from(&inputs[id.0].filter);
                            }
                            // During a hash fallback qualify also checks the
                            // hash keys. No residual-only count is available.
                            if stats.loops > 0
                                && (step.fallbacks == 0 || prefilter.is_some())
                                && !residual.is_empty()
                                && !matches!(
                                    node,
                                    Node { kind: OperatorKind::Join {
                                        method: JoinMethod::ConstantFull { .. },
                                        ..
                                    }, .. }
                                )
                            {
                                *rejected =
                                    stats.rows_removed.map(|n| n as f64 / stats.loops as f64);
                            }
                        }
                    }
                    match metrics.get(evidence.filtered_by.unwrap_or(node)) {
                        Some(s) if s.loops > 0 => {
                            if let Operator::LockRows { skipped, .. } = &mut step.op {
                                *skipped = s.rows_removed.map(|n| n as f64 / s.loops as f64);
                            }
                            if let Operator::Window { storage, .. } = &mut step.op {
                                *storage = s.window;
                            }
                            if let Operator::Sort { stats, .. } = &mut step.op {
                                *stats = s.sort.map(SortRun::from);
                            }
                            let mut removed = s.rows_removed;
                            if let Operator::Scan {
                                index: Some(index), ..
                            } = &mut step.op
                            {
                                if index.bitmap && index.condition_slot.is_some() {
                                    index.recheck_removed =
                                        s.recheck_removed.map(|n| n as f64 / s.loops as f64);
                                    removed =
                                        removed.and_then(|n| n.checked_sub(s.recheck_removed?));
                                }
                            }
                            Runtime::from_stats(s, removed.filter(|_| !step.filter.is_empty()))
                        }
                        Some(_) => Runtime::NeverExecuted,
                        None => Runtime::NeverExecuted,
                    }
                }
            };
        }
    }

    fn push(&mut self, op: Operator, source: Source<'a>, children: Vec<Id>, slots: Slots) -> Input {
        Input {
            id: self.step(op, source, children),
            proof: None,
            slots,
        }
    }

    // A folded constant can cross a join before the first typed input
    // reference. Retain only these VERBOSE outputs until the consumer
    // has supplied the domain. The executable projection stays unchanged.
    fn describe_output(&mut self, id: Id, slots: &Slots) {
        if let Some(labels) = expressions::visible_output(slots) {
            self.pending.remove(&id.0);
            self.steps[id.0].output = labels;
        } else {
            self.steps[id.0].output.clear();
            self.pending
                .insert(id.0, expressions::visible(slots).cloned().collect());
        }
    }

    fn output_width(&self, id: Id) -> usize {
        self.pending
            .get(&id.0)
            .map_or(self.steps[id.0].output.len(), Vec::len)
    }

    fn forward_output(&mut self, id: Id, child: Id) {
        if let Some(labels) = self.pending.get(&child.0) {
            self.pending.insert(id.0, labels.clone());
        } else {
            self.steps[id.0].output = self.steps[child.0].output.clone();
        }
    }

    fn step(&mut self, op: Operator, source: Source<'a>, children: Vec<Id>) -> Id {
        let id = Id(self.steps.len());
        // Sort and Limit preserve the child layout, including permission
        // checks already applied to its visible output.
        let forward = match (&op, children.as_slice()) {
            (
                Operator::Sort { .. }
                | Operator::MergeOrder { .. }
                | Operator::Limit(_)
                | Operator::Sample { .. }
                | Operator::LockRows { .. }
                | Operator::Unique
                | Operator::Gather { .. },
                [child],
            ) if self.verbose => Some(*child),
            _ => None,
        };
        let children = children
            .into_iter()
            .enumerate()
            .map(|(position, child)| {
                let role = match op {
                    Operator::Append { .. }
                    | Operator::BitmapCombine { .. }
                    | Operator::MergeAppend(_)
                    | Operator::Values(_) => Role::Member,
                    Operator::Join { .. } | Operator::Recursive(_) if position == 1 => Role::Inner,
                    _ => Role::Outer,
                };
                Edge { child, role }
            })
            .collect();
        self.evidence.push(Evidence {
            source,
            filtered_by: None,
        });
        self.steps.push(Step {
            op,
            children,
            filter: Vec::new(),
            output: Vec::new(),
            estimate: None,
            memory: Default::default(),
            workers: Vec::new(),
            runtime: Runtime::NotRequested,
            fallbacks: 0,
        });
        if let Some(child) = forward {
            self.forward_output(id, child);
        }
        id
    }

    pub(super) fn build(
        base: &super::Access<'_>,
        plan: &'a ReadPlan,
        origins: &'a Origins,
        verbose: bool,
        parameters: Parameters<'_>,
    ) -> Option<Self> {
        let access = &Access { base, parameters };
        // View expansion and its privilege checks have already run in
        // plan_with_origins. Describe the resulting nodes directly. Each
        // scan separately checks grants before listing additional columns.
        let mut result = Self {
            steps: Vec::new(),
            evidence: Vec::new(),
            pending: Default::default(),
            aliases: Default::default(),
            subplans: 0,
            windows: 0,
            verbose,
        };
        for (_, name) in &origins.write_leaves {
            result.aliases.0.insert(name.clone(), 1);
        }
        let mut boundaries = origins
            .single()
            .into_iter()
            .chain(origins.barriers.iter().map(|v| &v.scope))
            .filter_map(|scope| Some((scope.boundary(plan.root())?, scope)))
            .collect::<Vec<_>>();
        let mut todo = vec![Task::Visit(plan.root())];
        let mut definitions = Vec::new();
        if let Some(retained) = &plan.retained_ctes {
            let names = origins.retained.as_ref()?;
            for (ordinal, definition) in retained.iter().rev() {
                todo.push(Task::Definition(names.get(*ordinal)?));
                todo.push(Task::ResolveOutput(OutputTypes::Layout(&definition.output)));
                todo.push(Task::Visit(&definition.root));
            }
        }
        let mut inputs: Vec<Input> = Vec::new();
        let mut scopes: Vec<Slots> = Vec::new();
        // Range workers share the plan but open a separate scan cursor.
        // A range worker can also probe shared hash keys above the scan.
        let mut range_worker = false;
        while let Some(task) = todo.pop() {
            if let Task::Visit(node) = task {
                if !range_worker {
                    if let Some(plan) = node.scalar_application() {
                        let images = if matches!(plan.outer, PhysicalOperator { kind: OperatorKind::Images { .. }, .. }) {
                            Some(origins.image_slots(&mut result.aliases)?)
                        } else {
                            None
                        };
                        subplan::Application::schedule(
                            node,
                            plan,
                            images,
                            &mut todo,
                            &mut result.subplans,
                        )?;
                        continue;
                    }
                }
            }
            match task {
                Task::Table(id, source) => inputs.push(result.scan(
                    access,
                    origins,
                    id,
                    source,
                    range_worker,
                    scopes.last(),
                    match todo.last() {
                        Some(Task::Finish(PhysicalOperator { kind: OperatorKind::Filter { predicates, .. }, .. })) => predicates,
                        _ => &[],
                    },
                )?),
                Task::Definition(name) => {
                    definitions.push(Edge {
                        child: inputs.pop()?.id,
                        role: Role::Definition(name.to_owned()),
                    });
                }
                Task::ResolveOutput(types) => {
                    types.resolve(access, &mut inputs.last_mut()?.slots)?;
                }
                Task::BoundOuter(slots) => scopes.push(slots),
                Task::EnterPair(parent_width) => {
                    let [.., left, right] = inputs.as_slice() else {
                        return None;
                    };
                    let mut pair = scopes
                        .last()
                        .map_or(&[][..], Vec::as_slice)
                        .get(..parent_width)?
                        .to_vec();
                    pair.extend_from_slice(&left.slots);
                    pair.extend_from_slice(&right.slots);
                    scopes.push(pair);
                }
                Task::EnterOuter(parent_width) => {
                    // Mirrors the eval.outer binding at a lateral join: a
                    // bounded ancestor prefix followed by the driving row.
                    let parent = scopes.last().map_or(&[][..], Vec::as_slice);
                    let mut slots = parent.get(..parent_width)?.to_vec();
                    slots.extend_from_slice(&inputs.last()?.slots);
                    scopes.push(slots);
                }
                Task::LeaveOuter => {
                    scopes.pop()?;
                }
                Task::BindOuter(_) => {
                    let input = inputs.last_mut()?;
                    let outer = scopes.last()?;
                    input.slots.splice(
                        ..0,
                        outer.iter().map(|slot| slot.as_ref().map(Label::parameter)),
                    );
                    if let Some(proof) = &mut input.proof {
                        proof.prepend(outer.len());
                    }
                }
                Task::SourceFlag(flag) => {
                    inputs.last_mut()?.slots.push(Some(Label::SourceFlag(flag)))
                }
                Task::Apply(application) => {
                    let mut input =
                        application.finish(&mut result, access, &mut inputs, scopes.last())?;
                    if let Some(types) = Task::consumer(&todo, plan.columns()) {
                        types.resolve(access, &mut input.slots)?;
                    }
                    inputs.push(input);
                }
                Task::Visit(node) => match node {
                    PhysicalOperator { kind: OperatorKind::Gather { input, mode, .. }, .. } if !range_worker => {
                        range_worker = matches!(mode, GatherMode::Ranges);
                        todo.push(Task::Finish(node));
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(_), .. } if range_worker => return None,
                    PhysicalOperator { kind: OperatorKind::BindOuter { input }, .. } => {
                        todo.push(Task::BindOuter(scopes.last()?.len()));
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::OneRow, .. } => inputs.push(result.push(
                        Operator::Result,
                        Source::Node(node),
                        vec![],
                        Vec::new(),
                    )),
                    PhysicalOperator { kind: OperatorKind::FunctionScan {
                        input: Some(input), ..
                    }, .. } if !range_worker => {
                        todo.push(Task::Finish(node));
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::FunctionScan { input: None, .. }, .. } if !range_worker => {
                        let adjacent = match todo
                            .iter()
                            .rev()
                            .find(|t| !matches!(t, Task::ResolveOutput(_) | Task::EnterPair(_)))
                        {
                            Some(Task::Finish(PhysicalOperator { kind: OperatorKind::Join {
                                inner: Inner::Query(query),
                                ..
                            }, .. })) if std::ptr::eq(&query.root, node) => Some(&inputs.last()?.slots),
                            _ => scopes.last(),
                        };
                        let scan = result.function(
                            access,
                            origins,
                            node,
                            function::Arguments::Direct {
                                adjacent,
                                outer: scopes.last(),
                            },
                        )?;
                        inputs.push(scan);
                    }
                    PhysicalOperator { kind: OperatorKind::Values { rows }, .. } if rows.is_empty() => {
                        let group = todo.last().and_then(Task::input_layout).and_then(|layout| {
                            origins.empty_groups.iter().find(|g| g.matches(layout))
                        });
                        // A pruned set keeps no row expressions. Only a
                        // forwarding path can use the final output names.
                        let (op, slots) = if let Some(group) = group {
                            group.describe(origins, access, verbose, scopes.last())?
                        } else if todo.iter().all(|task| {
                            matches!(
                                task,
                                Task::Finish(
                                    PhysicalOperator { kind: OperatorKind::Sort { .. }, .. } | PhysicalOperator { kind: OperatorKind::Limit { .. }, .. } | PhysicalOperator { kind: OperatorKind::Page { .. }, .. } | PhysicalOperator { kind: OperatorKind::LockRows { .. }, .. }
                                )
                            )
                        }) {
                            let slots = plan.columns()
                                .iter()
                                .map(|column| {
                                    let name = String::from_utf8(column.name.clone()).ok()?;
                                    Some(Label::Plain(sql_types::postgres::identifier::quote(name)))
                                })
                                .collect();
                            (Operator::Gate("false".into()), slots)
                        } else {
                            (Operator::Gate("false".into()), vec![])
                        };
                        let input = result.push(op, Source::Node(node), vec![], slots);
                        if verbose {
                            result.describe_output(input.id, &input.slots);
                        }
                        inputs.push(input);
                    }
                    PhysicalOperator { kind: OperatorKind::Values { rows }, .. } => {
                        let width = rows.first()?.len();
                        let scope = origins.single().and_then(|_| origins.scope(node));
                        inputs.push(result.values(node, width, Vec::new(), scope));
                    }
                    PhysicalOperator { kind: OperatorKind::ValueRows { .. }, .. } | PhysicalOperator { kind: OperatorKind::Append { .. }, .. } | PhysicalOperator { kind: OperatorKind::MergeAppend { .. }, .. }
                        if !range_worker || matches!(node, PhysicalOperator { kind: OperatorKind::Append { .. }, .. }) =>
                    {
                        let members = append_members(node)?;
                        let tagged = matches!(todo.last(), Some(Task::Finish(PhysicalOperator { kind: OperatorKind::SetOp { .. }, .. })));
                        todo.push(Task::Finish(node));
                        for member in members.iter().rev() {
                            if tagged {
                                // set_groups adds one private source bit to the
                                // forwarded tuple. Do not expose it in VERBOSE.
                                let (input, flag) = untag(member)?;
                                todo.push(Task::SourceFlag(flag));
                                todo.push(Task::Visit(input));
                            } else {
                                todo.push(Task::Visit(member));
                            }
                        }
                    }
                    PhysicalOperator { kind: OperatorKind::Recursive { input, joined, .. }, .. } => {
                        todo.push(Task::Finish(node));
                        if let Some((_, table)) = joined {
                            todo.push(Task::Table(
                                table,
                                Source::Recursive(node, recursive::Part::Base),
                            ));
                        }
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::Scan { table, .. }, .. } => todo.push(Task::Table(table, Source::Node(node))),
                    PhysicalOperator { kind: OperatorKind::ScalarSubquery {
                        input, result_type, ..
                    }, .. } => {
                        todo.push(Task::Finish(node));
                        todo.push(Task::ResolveOutput(OutputTypes::Row(std::slice::from_ref(
                            result_type,
                        ))));
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::Projection { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::ProjectSet { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Sample { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Filter { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Aggregate { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::SetOp { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Distinct { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Sort { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::WindowAggregates { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::WindowRows { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::LockRows { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Page { input, .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Limit { input, .. }, .. } => {
                        todo.push(Task::Finish(node));
                        todo.push(Task::Visit(input));
                    }
                    PhysicalOperator { kind: OperatorKind::SubqueryFilter { outer, inner, .. }, .. } if !range_worker => {
                        todo.push(Task::Finish(node));
                        if matches!(inner, Inner::Query(plan) if plan.root.parameterized_function().is_some())
                        {
                            return None;
                        }
                        visit_inner(&mut todo, inner, Source::MembershipRead(node));
                        todo.push(Task::Visit(outer));
                    }
                    PhysicalOperator { kind: OperatorKind::Join {
                        outer,
                        inner,
                        method,
                        condition,
                    }, .. } => {
                        // Range workers can probe a counted build below a
                        // partial aggregate, or a direct single-key semi join.
                        if range_worker && node.counted_scans().is_none() && !(matches!(todo.last(),
                            Some(Task::Finish(PhysicalOperator { kind: OperatorKind::Gather { keys, .. }, .. })) if keys.is_empty())
                            && matches!(inner, Inner::Table(_))
                            && matches!(method, JoinMethod::Hash { outer, .. } if outer.len() == 1)
                            && condition.output == JoinOutput::Semi
                            && condition.predicates.is_empty() && condition.on_probes.is_empty())
                        {
                            return None;
                        }
                        if let Inner::Query(query) = inner {
                            // A qualification above a lateral LIMIT still
                            // sees the derived row, including its aliases.
                            boundaries.extend(
                                origins.derived.iter().filter_map(|scope| {
                                    Some((scope.boundary(&query.root)?, scope))
                                }),
                            );
                        }
                        let source = match (method, condition.reuse) {
                            (
                                JoinMethod::NestedLoop { probe: None },
                                InnerReuse::Scan
                                | InnerReuse::Memoize { .. }
                                | InnerReuse::MemoizeBinary { .. }
                                | InnerReuse::MemoizePair { .. },
                            ) if condition.lateral
                                && condition.left_nulls.is_none()
                                && matches!(inner, Inner::Query(_)) =>
                            {
                                Source::Probes(node)
                            }
                            _ if condition.lateral => return None,
                            // prepare() already materializes a query. The reuse
                            // setting only starts another pass for table inputs.
                            (method, InnerReuse::Materialize)
                                if join::is_merge(method) && matches!(inner, Inner::Query(_)) =>
                            {
                                Source::Probes(node)
                            }
                            (method, InnerReuse::Scan) if join::is_merge(method) => {
                                Source::Probes(node)
                            }
                            (JoinMethod::Hash { .. }, InnerReuse::EagerAggregate) => Source::InnerBuild(node),
                            (JoinMethod::Hash { .. } | JoinMethod::ParameterizedHash { .. } | JoinMethod::RecordHash { .. }, InnerReuse::Scan) => Source::InnerBuild(node),
                            (JoinMethod::CountedHash { .. }, InnerReuse::Scan)
                                if matches!(inner, Inner::Query(_)) => Source::InnerBuild(node),
                            (
                                JoinMethod::HashPairs {
                                    build_left: true, ..
                                },
                                InnerReuse::Scan,
                            ) => Source::Probes(node),
                            (JoinMethod::HashPairs { build_left: false, .. }, InnerReuse::ScalarHash)
                                if matches!(inner, Inner::Query(_)) => Source::InnerBuild(node),
                            (
                                JoinMethod::HashPairs {
                                    build_left: false, ..
                                }
                                | JoinMethod::HashRightSemi { .. },
                                InnerReuse::Scan,
                            ) => Source::InnerBuild(node),
                            (JoinMethod::NestedLoop { probe: Some(_) }, InnerReuse::Scan)
                                if condition.left_nulls.is_none() && matches!(inner, Inner::Table(_)) =>
                            {
                                Source::Probes(node)
                            }
                            (JoinMethod::NestedLoop { probe: None }, InnerReuse::Scan)
                                if condition.left_nulls.is_some() =>
                            {
                                Source::InnerBuild(node)
                            }
                            (JoinMethod::NestedLoop { probe: None } | JoinMethod::PartitionLoop { .. }, reuse)
                                if condition.left_nulls.is_none() =>
                            {
                                match reuse {
                                    InnerReuse::Scan | InnerReuse::Rescan | InnerReuse::Empty => Source::Probes(node),
                                    InnerReuse::Materialize => Source::InnerBuild(node),
                                    InnerReuse::Filtered { .. }
                                        if matches!(inner, Inner::Table(_)) =>
                                    {
                                        Source::FilteredBuild(node)
                                    }
                                    _ => return None,
                                }
                            }
                            _ => return None,
                        };
                        todo.push(Task::Finish(node));
                        subplan::schedule_on(&mut todo, condition);
                        let scoped = condition.lateral || condition.reuse == InnerReuse::Empty;
                        if scoped {
                            todo.push(Task::LeaveOuter);
                        }
                        visit_inner(&mut todo, inner, source);
                        if scoped {
                            todo.push(Task::EnterOuter(condition.parent_width));
                        }
                        if !condition.predicates.is_empty() {
                            todo.push(Task::ResolveOutput(OutputTypes::JoinOuter(condition)));
                        }
                        todo.push(Task::Visit(outer));
                    }
                    PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(join), .. }
                        if !join.condition.lateral && join.condition.left_nulls.is_none() =>
                    {
                        todo.push(Task::Finish(node));
                        subplan::schedule_on(&mut todo, &join.condition);
                        todo.push(Task::Table(&join.inner.table, Source::Probes(node)));
                        todo.push(Task::Visit(&join.outer));
                    }
                    PhysicalOperator { kind: OperatorKind::Gather { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::FunctionScan { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::ValueRows { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Append { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::MergeAppend { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::Images { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::ScalarApply { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::SubqueryFilter { .. }, .. }
                    | PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(_), .. } => return None,
                },
                Task::Finish(node) => {
                    if matches!(node, PhysicalOperator { kind: OperatorKind::Gather { .. }, .. }) {
                        range_worker = false;
                    }
                    let columns = std::ptr::eq(plan.root(), node).then_some(plan.columns());
                    let consumer = todo.last().and_then(Task::input_layout);
                    let output = match node {
                        PhysicalOperator { kind: OperatorKind::Append { .. }, .. } | PhysicalOperator { kind: OperatorKind::ValueRows { .. }, .. } | PhysicalOperator { kind: OperatorKind::MergeAppend { .. }, .. } => {
                            // set_groups tags the first logical output side
                            // true except when hashing an intersection.
                            let output_flag = match todo.last() {
                                Some(Task::Finish(PhysicalOperator { kind: OperatorKind::SetOp {
                                    operator, hashed, ..
                                }, .. })) => {
                                    use sql_types::query::SetOperator::{Intersect, IntersectAll};
                                    Some(!(*hashed && matches!(operator, Intersect | IntersectAll)))
                                }
                                _ => None,
                            };
                            let types = match node {
                                PhysicalOperator { kind: OperatorKind::MergeAppend { input_layout, .. }, .. } => {
                                    Some(OutputTypes::Layout(input_layout))
                                }
                                _ => Task::consumer(&todo, plan.columns()),
                            };
                            result.append(access, node, &mut inputs, origins, output_flag, types)?
                        }
                        PhysicalOperator { kind: OperatorKind::Recursive { .. }, .. } => {
                            result.recursive(access, origins, node, &mut inputs, scopes.last())?
                        }
                        PhysicalOperator { kind: OperatorKind::FunctionScan { input: Some(_), .. }, .. } => {
                            // The executor pulls one argument tuple before
                            // opening the set-returning function.
                            let args = inputs.pop()?;
                            result.function(
                                access,
                                origins,
                                node,
                                function::Arguments::Projected(&args),
                            )?
                        }
                        PhysicalOperator { kind: OperatorKind::SubqueryFilter { .. }, .. } => {
                            let right = inputs.pop()?;
                            result.membership(access, node, inputs.pop()?, right, scopes.last())?
                        }
                        PhysicalOperator { kind: OperatorKind::Join { .. }, .. } | PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(_), .. } => result.join(
                            access,
                            origins,
                            node,
                            &mut inputs,
                            scopes.last(),
                            Task::consumer(&todo, plan.columns()),
                            range_worker,
                        )?,
                        _ => result.unary(
                            access,
                            node,
                            inputs.pop()?,
                            origins,
                            scopes.last(),
                            columns,
                            consumer,
                        )?,
                    };
                    if let Some((_, scope)) = boundaries
                        .iter()
                        .copied()
                        .find(|(root, _)| std::ptr::eq(*root, node))
                    {
                        if output.slots.len() != scope.columns.len() {
                            return None;
                        }
                        if let Some(layout) = &scope.retained_output {
                            let mut slots = output.slots;
                            OutputTypes::Layout(layout).resolve(access, &mut slots)?;
                            if verbose
                                && result.output_width(output.id)
                                    == expressions::visible(&slots).count()
                            {
                                result.describe_output(output.id, &slots);
                            }
                            result.steps[output.id.0]
                                .children
                                .splice(..0, definitions.drain(..));
                        }
                        let derived = result.push(
                            Operator::Subquery(scope.alias.clone()),
                            Source::Node(node),
                            vec![output.id],
                            scope.slots(&scope.alias),
                        );
                        if verbose && result.output_width(output.id) == derived.slots.len() {
                            result.describe_output(derived.id, &derived.slots);
                        }
                        inputs.push(derived);
                    } else {
                        inputs.push(output);
                    }
                }
            }
        }
        let [root] = inputs.as_mut_slice() else {
            return None;
        };
        if !definitions.is_empty() {
            result.steps[root.id.0].children.splice(..0, definitions);
        }
        for (step, labels) in result.pending.drain() {
            result.steps[step].output = labels
                .iter()
                .filter(|label| step == root.id.0 || !label.discarded())
                .map(|label| Some(label.text()?.to_owned()))
                .collect::<Option<_>>()?;
        }
        // A hidden row key can arrive as a presence marker. Resolve it
        // before rendering the other bound attributes, including tableoid
        // on a partitioned write. Other presence markers stay hidden.
        if let (true, Some(target), Some(slot)) =
            (verbose, &origins.heap_input, root.slots.first_mut())
        {
            let alias = match slot {
                Some(Label::Presence(alias)) => Some(alias.as_str()),
                // The family hides its per-table key from normal reads.
                // WriteInput explicitly selected this locator, paired with
                // tableoid, as the first field of the routed row.
                None => Some(target.as_str()),
                _ => None,
            };
            if let Some(alias) = alias {
                *slot = Some(Label::BoundOnly(format!("{alias}.{}", catalog::ROWID_NAME)));
            }
        }
        if verbose
            && root
                .slots
                .iter()
                .any(|s| matches!(s, Some(Label::BoundOnly(_))))
        {
            // The statement's explicit output passed binding, including
            // checks performed as the owner of an authorized view.
            result.steps[root.id.0].output = expressions::output(&root.slots)?;
        }
        // A final false gate has no tuple producer. The public plan
        // descriptor still records the original output range and fields.
        if root.slots.is_empty()
            && matches!(&result.steps[root.id.0].op, Operator::EmptyJoin(_))
            && plan.columns().iter().all(|column| !column.computed)
            && matches!(plan.root(), Node { kind: OperatorKind::Filter { input, .. }, .. } if matches!(**input, Node { kind: OperatorKind::OneRow, .. }))
        {
            if verbose {
                use sql_types::postgres::identifier::quote;
                result.steps[root.id.0].output = plan
                    .columns()
                    .iter()
                    .map(|column| {
                        let name = quote(String::from_utf8(column.name.clone()).ok()?);
                        Some(if column.table.is_empty() {
                            name
                        } else {
                            format!(
                                "{}.{name}",
                                quote(String::from_utf8(column.table.clone()).ok()?)
                            )
                        })
                    })
                    .collect::<Option<_>>()?;
            }
            return Some(result);
        }
        if root.slots.len() != plan.columns().len()
            || (verbose && root.slots.iter().any(Option::is_none))
        {
            return None;
        }
        Some(result)
    }

    fn scan(
        &mut self,
        access: &Access<'_>,
        origins: &'a Origins,
        id: &BindingId,
        source: Source<'a>,
        mut parallel: bool,
        outer: Option<&Slots>,
        tests: &[std::sync::Arc<physical_expr::PhysicalExpr>],
    ) -> Option<Input> {
        let relation = origins.relation(id)?;
        if let Some(slot) = id.common_slot() {
            let definition = access
                .common
                .iter()
                .chain(access.transition_tables)
                .nth(slot)?;
            if definition.name != relation.name.as_bytes() {
                return None;
            }
            let alias = self.aliases.allocate(&relation.alias, 0);
            let slots = relation.slots(
                &alias,
                self.verbose || origins.ranges > 1 || origins.relations.len() > 1,
            );
            let name = relation.name.clone();
            // A working table is scoped to one iteration of the actual
            // materializer, including when it has no generated columns.
            let op = if slot >= access.common.len() {
                Operator::Transition { name, alias }
            } else if definition.implicit_suffix.is_some() {
                Operator::WorkTable { name, alias }
            } else {
                Operator::Cte { name, alias }
            };
            let input = self.push(op, source, vec![], slots);
            if self.verbose {
                // Only the bound result columns of this definition are
                // visible to its consumers, regardless of the base layout.
                self.describe_output(input.id, &input.slots);
            }
            return Some(input);
        }
        let binding = access.binding(id).ok()?;
        let table = &binding.table;
        if table.has_row_security() || table.name != relation.name {
            return None;
        }
        let mut members = binding.leaves();
        let Some((slot, first)) = members.next() else {
            let alias = self.aliases.allocate(&relation.alias, 0);
            let slots = relation.slots(&alias, self.verbose || origins.ranges > 1);
            return Some(self.push(Operator::EmptyScan(alias), source, vec![], slots));
        };
        let multiple = members.next().is_some();
        let partition = origins
            .partitions
            .borrow()
            .iter()
            .any(|(leaf, _)| leaf == id)
            .then_some(slot);
        if partition.is_some() && (multiple || id.version != relation.id.version) {
            return None;
        }
        let alias =
            if let Some((_, alias)) = origins.write_leaves.iter().find(|(leaf, _)| leaf == id) {
                alias.clone()
            } else {
                self.aliases
                    .allocate(&relation.alias, partition.unwrap_or(0))
            };
        let slots = relation.slots(
            &alias,
            self.verbose
                || partition.is_some()
                || origins.ranges > 1
                || origins.relations.len() > 1
                || origins.single().is_some_and(|d| d.input.is_some()),
        );
        let family = table.is_partitioned() || table.has_descendants();
        // A single selected leaf opens its own index and returns the
        // parent layout. Multiple cursors require separate access steps.
        let leaf_index = !multiple
            && matches!(
                source,
                Source::Node(PhysicalOperator { kind: OperatorKind::Scan {
                    access: ScanAccess::Secondary { .. },
                    ..
                }, .. })
            );
        if family
            && partition.is_none()
            && !(leaf_index && !parallel)
            && (parallel
                || !matches!(
                    source,
                    Source::Node(PhysicalOperator { kind: OperatorKind::Scan {
                        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                        ..
                    }, .. }) | Source::Probes(PhysicalOperator { kind: OperatorKind::Join { .. }, .. })
                        | Source::InnerBuild(_)
                        | Source::FilteredBuild(_)
                        | Source::MembershipRead(_)
                ))
        {
            return None;
        }
        let mut children = Vec::new();
        let mut table_path = TablePath::Sequential;
        let index = match source {
            Source::Node(PhysicalOperator { kind: OperatorKind::Scan { access: path, .. }, .. }) => match path {
                ScanAccess::Table(PrimaryScan::Serial(selection)) => {
                    table_path = TablePath::serial(selection);
                    None
                }
                ScanAccess::Table(PrimaryScan::Point(_)) => {
                    table_path = TablePath::Lookup;
                    None
                }
                ScanAccess::Table(PrimaryScan::ParallelRanges(_)) => {
                    parallel = true;
                    None
                }
                ScanAccess::BitmapProbes { .. } | ScanAccess::BitmapOr(_) => {
                    let Source::Node(owner) = source else {
                        return None;
                    };
                    let labels = if self.verbose {
                        &slots
                    } else {
                        &relation.columns
                    };
                    let (mut index, child) =
                        self.bitmap(access, owner, first, relation, labels, outer)?;
                    if let Some(slot) = owner.bitmap_recheck() {
                        index.condition_slot = Some(slot);
                        index.condition = Some(expressions::term(access, tests.get(slot)?, labels, outer, 0)?);
                    }
                    children.push(child);
                    Some(index)
                }
                ScanAccess::Secondary { index, key } => Some(Index::scan(
                    access,
                    first,
                    relation,
                    if self.verbose {
                        &slots
                    } else {
                        &relation.columns
                    },
                    *index,
                    key,
                    outer,
                    tests,
                )?),
                _ => return None,
            },
            Source::GuardedScan { .. }
            | Source::Node(_)
            | Source::Hash(_)
            | Source::MergeInput(..)
            | Source::Recursive(_, recursive::Part::Work | recursive::Part::Step)
            | Source::ScanInput(..) => return None,
            Source::Recursive(_, recursive::Part::Base)
            | Source::InnerBuild(_)
            | Source::FilteredBuild(_)
            | Source::Probes(_)
            | Source::MembershipRead(_) => None,
        };
        if let Some(idx) = index
            .as_ref()
            .filter(|idx| idx.bitmap && children.is_empty())
        {
            let Source::Node(owner) = source else {
                return None;
            };
            children.push(
                self.step(
                    Operator::BitmapIndex {
                        name: idx.name.clone(),
                        condition: idx
                            .probe_condition
                            .clone()
                            .or_else(|| idx.condition.clone()),
                    },
                    Source::Probes(owner),
                    vec![],
                ),
            );
        }
        let mut slots = slots;
        // The shared hash builder requests only its key from the snapshot.
        // Retain the physical offset while hiding columns it never reads.
        if parallel {
            if let Source::InnerBuild(Node { kind: OperatorKind::Join { method: JoinMethod::Hash { inner, .. }, .. }, .. }) = source {
                for (index, slot) in slots.iter_mut().enumerate() {
                    if index != inner.0 { *slot = None; }
                }
            }
        }
        let endpoint = index.as_ref().and_then(|index| index.endpoint_slot);
        if let Some(position) = endpoint {
            // Retain table offsets for the column privilege check below.
            for (i, slot) in slots.iter_mut().enumerate() {
                if i != position {
                    *slot = None;
                }
            }
        } else if self.verbose && index.as_ref().is_some_and(|i| i.covering) {
            let Source::Node(PhysicalOperator { kind: OperatorKind::Scan {
                access: ScanAccess::Secondary { index, .. },
                ..
            }, .. }) = source
            else {
                return None;
            };
            index::mask_unread(first, *index, relation, &mut slots)?;
        }
        let verbose = self.verbose;
        let scan =
            |scanned: &catalog::Relation, alias, index: Option<Index>, parallel| Operator::Scan {
                path: table_path,
                name: scanned.name.clone(),
                alias,
                schema: verbose.then(|| {
                    if scanned.is_temporary() {
                        "pg_temp".to_owned()
                    } else {
                        scanned.schema_name.to_string()
                    }
                }),
                disabled: index::disabled(access, index.as_ref()),
                index,
                parallel,
            };
        let op = if multiple {
            let (Source::Node(owner)
            | Source::Probes(owner)
            | Source::InnerBuild(owner)
            | Source::FilteredBuild(owner)
            | Source::MembershipRead(owner)) = source
            else {
                return None;
            };
            // The reader concatenates these cursors in selected binding
            // order. The physical Scan owns the Append, each cursor owns
            // its own metrics, and a filter still belongs above the Append.
            for (ordinal, (slot, leaf)) in binding.leaves().enumerate() {
                let name = self.aliases.allocate(&alias, slot + 1);
                children.push(self.step(
                    scan(leaf, name, None, false),
                    Source::ScanInput(owner, ordinal),
                    vec![],
                ));
            }
            Operator::Append { parallel: false }
        } else {
            scan(first, alias, index, parallel)
        };
        let mut input = self.push(op, source, children, slots);
        if self.verbose {
            input.proof = Some(join::Proof::Base(
                *id,
                relation.ids.iter().copied().map(Some).collect(),
            ));
            let output = if origins.relations.len() == 1
                && origins.ranges == 1
                && origins.single().is_none()
                && !matches!(&self.steps[input.id.0].op,
                    Operator::Scan {index: Some(index),..} if index.covering)
            {
                &relation.columns
            } else {
                &input.slots
            };
            // A projection can be authorized for a subset of a table.
            // Do not expand it to all columns under VERBOSE.
            let columns = relation
                .ids
                .iter()
                .zip(output)
                .filter_map(|(&id, label)| label.as_ref()?.text().map(|_| id))
                .collect::<Vec<_>>();
            if access
                .resolver()
                .ok()?
                .can_read_columns(id.version.oid, &columns)
                .ok()?
            {
                self.steps[input.id.0].output = expressions::visible(output)
                    .filter_map(Label::text)
                    .map(str::to_owned)
                    .collect();
                if multiple {
                    let columns = expressions::visible(&relation.columns)
                        .filter_map(Label::text)
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    let (prior, current) = self.steps.split_at_mut(input.id.0);
                    for edge in &current[0].children {
                        prior[edge.child.0].output.clone_from(&columns);
                    }
                }
            } else {
                // A forwarding projection may carry storage-only slots as
                // well as columns outside the granted set. Mask them before
                // any ancestor can expand its VERBOSE output.
                let resolver = access.resolver().ok()?;
                for (column, slot) in relation.ids.iter().zip(&mut input.slots) {
                    if slot.is_some()
                        && !resolver.can_read_columns(id.version.oid, &[*column]).ok()?
                    {
                        // A checked view expression may use a column the
                        // caller cannot add to a scan's output list.
                        *slot = if origins.expanded {
                            slot.take()
                                .and_then(|label| Some(Label::BoundOnly(label.text()?.to_owned())))
                        } else {
                            None
                        };
                    }
                }
            }
        }
        if let Some(position) = endpoint {
            input.slots = vec![input.slots.get_mut(position)?.take()];
            input.proof = None;
        }
        Some(input)
    }

    fn values(
        &mut self,
        node: &'a Node,
        width: usize,
        children: Vec<Id>,
        scope: Option<&Derived>,
    ) -> Input {
        let n = self
            .steps
            .iter()
            .filter(|step| matches!(step.op, Operator::Values(_)))
            .count();
        let alias = if let Some(scope) = scope {
            scope.alias.clone()
        } else if n == 0 {
            "*VALUES*".to_owned()
        } else {
            format!("*VALUES*_{n}")
        };
        let qualified = sql_types::postgres::identifier::quote(alias.clone());
        let slots = (0..width)
            .map(|i| {
                let column = match scope {
                    Some(d) => d.columns.get(i)?.clone()?,
                    None => format!("column{}", i + 1),
                };
                let name = format!("{qualified}.{column}");
                Some(match node {
                    Node { kind: OperatorKind::Values { rows }, .. } => {
                        Label::Value(name, rows.first()?.get(i)?.result_type().oid())
                    }
                    _ => Label::Plain(name),
                })
            })
            .collect();
        let input = self.push(Operator::Values(alias), Source::Node(node), children, slots);
        if self.verbose {
            self.steps[input.id.0].output = expressions::visible(&input.slots)
                .filter_map(Label::text)
                .map(str::to_owned)
                .collect();
        }
        input
    }

    fn append(
        &mut self,
        access: &Access<'_>,
        node: &'a Node,
        inputs: &mut Vec<Input>,
        origins: &Origins,
        output_flag: Option<bool>,
        types: Option<OutputTypes<'_>>,
    ) -> Option<Input> {
        let nodes = append_members(node)?;
        let types = if matches!(node, PhysicalOperator { kind: OperatorKind::ValueRows { .. }, .. }) {
            origins
                .value_rows
                .iter()
                .find(|(key, _)| *key == nodes.as_ptr() as usize)
                .map(|(_, layout)| OutputTypes::Layout(layout))
                .or(types)
        } else {
            types
        };
        let start = inputs.len().checked_sub(nodes.len())?;
        // An eliminated branch can remain as an empty Values cursor with
        // no expressions. Keep its execution evidence and take the tuple
        // shape from a member that still has a layout.
        let empty = |node: &Node| {
            let input = if output_flag.is_some() {
                untag(node).map_or(node, |(input, _)| input)
            } else {
                node
            };
            matches!(input, PhysicalOperator { kind: OperatorKind::Values { rows }, .. } if rows.is_empty())
        };
        let first = nodes.iter().position(|node| !empty(node))?;
        let width = inputs.get(start + first)?.slots.len();
        let mut slots = None;
        let mut children = Vec::with_capacity(nodes.len());
        for (i, (mut member, child)) in inputs.drain(start..).zip(nodes).enumerate() {
            if empty(child) {
                children.push(member.id);
                continue;
            }
            if member.slots.len() != width {
                return None;
            }
            if let Some(types) = types {
                types.resolve(access, &mut member.slots)?;
            }
            // A physical prefix projection on a merge member drops local
            // ordering columns after deduplication.
            if let (
                PhysicalOperator { kind: OperatorKind::MergeAppend { .. }, .. },
                Some(scope),
                PhysicalOperator { kind: OperatorKind::Projection {
                    expressions: physical_plan::Projection::Prefix(n),
                    ..
                }, .. },
            ) = (node, origins.single().filter(|d| d.merged), child)
            {
                if *n != scope.columns.len() {
                    return None;
                }
                let alias = if i == 0 {
                    "unnamed_subquery".to_owned()
                } else {
                    format!("unnamed_subquery_{i}")
                };
                member.slots = scope.slots(&alias);
                member.id = self.step(
                    Operator::Subquery(alias),
                    Source::Node(child),
                    vec![member.id],
                );
            }
            let output = match output_flag {
                Some(flag) => {
                    matches!(member.slots.last()?, Some(Label::SourceFlag(value)) if *value == flag)
                }
                None => i == first,
            };
            if output && slots.replace(member.slots).is_some() {
                return None;
            }
            children.push(member.id);
        }
        let slots = slots?;
        let op = match node {
            PhysicalOperator { kind: OperatorKind::ValueRows { .. }, .. } => return Some(self.values(node, width, children, None)),
            PhysicalOperator { kind: OperatorKind::Append { .. }, .. } => Operator::Append { parallel: false },
            PhysicalOperator { kind: OperatorKind::MergeAppend {
                keys, input_layout, ..
            }, .. } => {
                // set_groups appends a private boolean to order source sides.
                // It is not a user column or a constant shared by both arms.
                let visible = if output_flag.is_some() {
                    let (flag, visible) = keys.split_last()?;
                    if flag.slot.0 + 1 != width {
                        return None;
                    }
                    visible
                } else {
                    keys
                };
                Operator::MergeAppend(sort_keys(visible, input_layout, &slots)?)
            }
            _ => return None,
        };
        // A derived set exposes its own row type. A constant belonging
        // to the first branch cannot stand for the other members.
        let scope = origins.scope(node).filter(|d| d.columns.len() == width);
        let binding = Derived::append_binding(node);
        let exposed = binding.and_then(|key| {
            origins
                .set_outputs
                .iter()
                .find(|(binding, labels)| *binding == key && labels.len() == width)
        });
        let slots = if let Some(scope) = scope {
            scope.slots(&scope.alias)
        } else if let Some((_, labels)) = exposed {
            labels.clone()
        } else if let Some(key) =
            binding.filter(|id| origins.write_leaves.iter().any(|(leaf, _)| leaf == id))
        {
            // Above the Append the locator identifies a row in the target
            // range. Use the parent layout and retain the scan's grant mask.
            let range = origins.relation(&key)?;
            let mut parent = range.slots(&range.alias, true);
            if parent.len() != slots.len() {
                return None;
            }
            for (label, member) in parent.iter_mut().zip(slots) {
                if member.is_none() {
                    *label = None;
                }
            }
            parent
        } else {
            slots
        };
        let input = self.push(op, Source::Node(node), children, slots);
        if self.verbose && (scope.is_some() || exposed.is_some()) {
            self.steps[input.id.0].output = expressions::output(&input.slots)?;
        }
        Some(input)
    }

    fn unary(
        &mut self,
        access: &Access<'_>,
        node: &'a Node,
        mut input: Input,
        origins: &'a Origins,
        outer: Option<&Slots>,
        columns: Option<&[crate::SelectColumn]>,
        consumer_layout: Option<&std::sync::Arc<sql_types::RowLayout>>,
    ) -> Option<Input> {
        let verbose = self.verbose;
        Some(match node {
            PhysicalOperator { kind: OperatorKind::WindowAggregates { .. }, .. } | PhysicalOperator { kind: OperatorKind::WindowRows { .. }, .. } => {
                self.window(access, node, input, &origins.targets, outer)?
            }
            PhysicalOperator { kind: OperatorKind::ProjectSet { targets, .. }, .. } => {
                // All targets read the same input. Nested set expansions
                // already have their own ProjectSet layers in the plan.
                let slots = targets
                    .iter()
                    .map(|expr| {
                        if let Some(slot) = expr.input_slot() {
                            return input.slots.get(slot.0).cloned();
                        }
                        let term = expressions::term(access, expr, &input.slots, outer, 0)?;
                        Some(Some(if expr.returns_set() {
                            Label::Call(term)
                        } else {
                            Label::Plain(term)
                        }))
                    })
                    .collect::<Option<_>>()?;
                let result = self.push(
                    Operator::ProjectSet,
                    Source::Node(node),
                    vec![input.id],
                    slots,
                );
                if verbose {
                    self.steps[result.id.0].output = expressions::output(&result.slots)?;
                }
                result
            }
            PhysicalOperator { kind: OperatorKind::Sample {
                block,
                percent,
                seed,
                ..
            }, .. } => {
                // Sampling is a separate cursor. At zero percent it never
                // opens the underlying scan, even for a nonempty table.
                let empty = Slots::new();
                let parameter = |expr: &physical_expr::PhysicalExpr| {
                    expressions::term(access, expr, outer.unwrap_or(&empty), outer, 0)
                };
                let op = Operator::Sample {
                    method: if *block { "system" } else { "bernoulli" },
                    percent: parameter(percent)?,
                    seed: match seed {
                        Some(seed) => Some(parameter(seed)?),
                        None => None,
                    },
                };
                input.id = self.step(op, Source::Node(node), vec![input.id]);
                input
            }
            PhysicalOperator { kind: OperatorKind::ScalarSubquery {
                replaces_minmax, ..
            }, .. } => self.scalar_result(node, input.id, *replaces_minmax),
            PhysicalOperator { kind: OperatorKind::Projection {
                expressions,
                input: child,
            }, .. } => {
                let scope = if child.scalar_application().is_some() {
                    origins
                        .scope(child)
                        .filter(|d| d.columns.len() == input.slots.len())
                } else {
                    None
                };
                let (slots, computed) =
                    if !verbose && columns.is_some() && consumer_layout.is_none() {
                        // A terminal projection has no parent consuming its labels.
                        // Its width and computed expressions still determine the
                        // output contract and whether a Result executes.
                        expressions::terminal_projection(expressions, input.slots)?
                    } else {
                        let slots = scope.map_or(input.slots, |d| d.slots(&d.alias));
                        expressions::project(access, expressions, slots, outer)?
                    };
                let mut out = Input {
                    id: input.id,
                    slots,
                    proof: input.proof.and_then(|p| p.project(expressions)),
                };
                if let Some(layout) = consumer_layout {
                    origins.targets.prepare(access, layout, &mut out.slots)?;
                }
                if let Some(columns) = columns {
                    OutputTypes::Columns(columns).resolve(access, &mut out.slots)?;
                }
                if matches!(child.as_ref(), PhysicalOperator { kind: OperatorKind::OneRow, .. })
                    || matches!(child.as_ref(), PhysicalOperator { kind: OperatorKind::BindOuter { input }, .. } if matches!(**input, PhysicalOperator { kind: OperatorKind::OneRow, .. }))
                {
                    // OneRow supplies an empty tuple. Its projection is the
                    // only output of the Result, including constant casts.
                    let result = &mut self.steps[out.id.0];
                    self.evidence[out.id.0].source = Source::Node(node);
                    if origins.replaced_aggregate {
                        result.op = Operator::ReplacedAggregate("Aggregate");
                    }
                } else if matches!(self.steps[out.id.0].op, Operator::EmptyScan(_)) {
                    self.evidence[out.id.0].source = Source::Node(node);
                } else if let Some(scope) = scope {
                    // The parent projection executes separately and may
                    // reference the same volatile result more than once.
                    out.id = self.step(
                        Operator::Subquery(scope.alias.clone()),
                        Source::Node(node),
                        vec![out.id],
                    );
                } else if computed {
                    out.id = self.step(Operator::Result, Source::Node(node), vec![out.id]);
                }
                if verbose && !out.slots.is_empty() {
                    self.describe_output(out.id, &out.slots);
                }
                out
            }
            PhysicalOperator { kind: OperatorKind::Filter {
                predicates,
                input: child,
            }, .. } => {
                // The executor tests bound columns before opening a scan.
                // Only the remaining predicates are evaluated per tuple.
                let bound = outer.map_or(0, Vec::len);
                let guarded = node
                    .comparison_slot()
                    .or_else(|| node.outer_null_test().map(|(slot, _)| slot))
                    .or_else(|| node.parameter_comparison())
                    .is_some_and(|slot| slot.0 < bound);
                if guarded {
                    let (test, residual) = predicates.split_first()?;
                    let condition = expressions::term(access, test, &input.slots, outer, 0)?;
                    if !residual.is_empty() {
                        let scan = &mut self.steps[input.id.0];
                        scan.filter =
                            expressions::predicates(access, residual, &input.slots, outer)?;
                        let Source::Node(source) = self.evidence[input.id.0].source else {
                            return None;
                        };
                        self.evidence[input.id.0].source = Source::GuardedScan {
                            scan: source,
                            filter: node,
                        };
                    }
                    return Some(self.push(
                        Operator::Gate(condition),
                        Source::Node(node),
                        vec![input.id],
                        input.slots,
                    ));
                }
                if matches!(child.as_ref(), PhysicalOperator { kind: OperatorKind::OneRow, .. })
                    || matches!(child.as_ref(),PhysicalOperator { kind: OperatorKind::BindOuter { input }, .. } if matches!(**input, PhysicalOperator { kind: OperatorKind::OneRow, .. }))
                {
                    let step = &mut self.steps[input.id.0];
                    self.evidence[input.id.0].source = Source::Node(node);
                    if let [test] = predicates.as_slice() {
                        let id = std::sync::Arc::as_ptr(test);
                        let replaced = origins
                            .empty_joins
                            .iter()
                            .find(|origin| origin.gate.as_ptr() == id);
                        if let Some(root) =
                            origins.rejected.as_ref().filter(|r| r.gate.as_ptr() == id)
                        {
                            input.slots.clone_from(&root.slots);
                            if verbose {
                                step.output = expressions::output(&input.slots)?;
                            }
                            step.op = if root.aggregate {
                                Operator::EmptyAggregate
                            } else {
                                Operator::replacement(
                                    replaced.map_or(&root.ranges, |origin| &origin.names),
                                )
                            };
                            return Some(input);
                        }
                        if let Some(origin) = replaced {
                            // discard_empty_join may preserve Truth(false)
                            // itself as the gate. Its parent still addresses
                            // the slots of the discarded inputs.
                            step.op = Operator::replacement(&origin.names);
                            if origin.lateral.is_none() && columns.is_none() {
                                input.slots.clone_from(&origin.slots);
                            }
                            return Some(input);
                        }
                        if let physical_expr::PhysicalExprKind::Constant(v) = test.kind() {
                            if v.truth().ok()? != values::Truth::True {
                                step.op = Operator::Gate("false".into());
                                return Some(input);
                            }
                        }
                    }
                    step.filter = expressions::predicates(access, predicates, &input.slots, outer)?;
                    return Some(input);
                }
                if let (PhysicalOperator { kind: OperatorKind::Join { .. }, .. }, [test]) = (child.as_ref(), predicates.as_slice()) {
                    if physical_expr::startup_test(test) {
                        let condition =
                            expressions::predicates(access, predicates, &input.slots, outer)?
                                .pop()?;
                        return Some(self.push(
                            Operator::Gate(condition),
                            Source::Node(node),
                            vec![input.id],
                            input.slots,
                        ));
                    }
                }
                let step = &mut self.steps[input.id.0];
                // The executor answers a constant rejection before opening
                // the scan. Its filter owns the loop, not the skipped child.
                if let (
                    Operator::Scan { alias, .. }
                    | Operator::Transition { alias, .. }
                    | Operator::Cte { alias, .. }
                    | Operator::WorkTable { alias, .. },
                    [test],
                ) = (&step.op, predicates.as_slice())
                {
                    if let physical_expr::PhysicalExprKind::Constant(value) = test.kind() {
                        if value.truth().ok()? != values::Truth::True {
                            step.op = Operator::EmptyScan(alias.clone());
                        }
                    }
                }
                if matches!(step.op, Operator::EmptyScan(_)) {
                    self.evidence[input.id.0].source = Source::Node(node);
                    self.evidence[input.id.0].filtered_by = None;
                    step.filter.clear();
                    return Some(input);
                }
                let can_attach = matches!(
                    step.op,
                    Operator::Scan { .. }
                        | Operator::Transition { .. }
                        | Operator::Cte { .. }
                        | Operator::WorkTable { .. }
                        | Operator::Subquery(_)
                        | Operator::Sample { .. }
                        | Operator::ProjectSet
                        | Operator::Window { .. }
                        | Operator::Function { .. }
                        | Operator::Values(_)
                        | Operator::Join { .. }
                        | Operator::Aggregate { .. }
                        | Operator::Group(_)
                );
                if !step.filter.is_empty() || !can_attach {
                    // Keep the measured Filter above operators that cannot
                    // own a qualification or already have one of their own.
                    let filter = expressions::predicates(access, predicates, &input.slots, outer)?;
                    input.id = self.step(Operator::Result, Source::Node(node), vec![input.id]);
                    self.steps[input.id.0].filter = filter;
                    return Some(input);
                }
                let slots = match (&step.op, child.as_ref()) {
                    (Operator::Function { .. }, PhysicalOperator { kind: OperatorKind::FunctionScan { functions, .. }, .. }) if !verbose => {
                        &origins
                            .function_origin(&functions.first()?.expression)?
                            .columns
                    }
                    (
                        Operator::Scan { .. }
                        | Operator::Transition { .. }
                        | Operator::Cte { .. }
                        | Operator::WorkTable { .. },
                        PhysicalOperator { kind: OperatorKind::Scan { table, .. }, .. },
                    ) if !verbose => &origins.relation(table)?.columns,
                    _ => &input.slots,
                };
                step.filter = match (&step.op, child.as_ref()) {
                    (
                        Operator::Scan {
                            index: Some(idx), ..
                        },
                        PhysicalOperator { kind: OperatorKind::Scan { .. }, .. },
                    ) => idx.residual(access, predicates, slots, outer)?,
                    _ => expressions::predicates(access, predicates, slots, outer)?,
                };
                self.evidence[input.id.0].filtered_by = Some(node);
                input
            }
            PhysicalOperator { kind: OperatorKind::Gather {
                mode, splits, keys, ..
            }, .. } => {
                let (single, planned) = match mode {
                    GatherMode::SingleCopy => (true, 1),
                    GatherMode::Ranges => (false, splits.len() + 1),
                    GatherMode::Partitions { workers, owners } => {
                        // The first Append consumes the worker assignment.
                        // Nested Appends inside owned branches run serially.
                        if owners.len() > 1 {
                            let mut id = input.id;
                            loop {
                                let step = &mut self.steps[id.0];
                                if let Operator::Append { parallel } = &mut step.op {
                                    if step.children.len() != owners.len() {
                                        return None;
                                    }
                                    *parallel = true;
                                    break;
                                }
                                let [edge] = step.children.as_slice() else {
                                    return None;
                                };
                                id = edge.child;
                            }
                        }
                        (false, *workers)
                    }
                };
                self.push(
                    Operator::Gather {
                        merge: !keys.is_empty(),
                        single,
                        planned,
                        launched: None,
                    },
                    Source::Node(node),
                    vec![input.id],
                    input.slots,
                )
            }
            PhysicalOperator { kind: OperatorKind::SetOp {
                input_layout,
                keys,
                operator,
                hashed,
                ..
            }, .. } => {
                let mut slots = input.slots;
                let flag = slots.len().checked_sub(1)?;
                if input_layout.len() != slots.len()
                    || input_layout.column(flag)?.sql_type.oid() != sql_types::Oid::BOOL
                    || keys.iter().any(|k| k.slot.0 >= flag)
                {
                    return None;
                }
                // Both set algorithms consume the source flag before emitting.
                slots.pop();
                let out = self.push(
                    Operator::SetOp {
                        command: *operator,
                        hashed: *hashed,
                    },
                    Source::Node(node),
                    vec![input.id],
                    slots,
                );
                if verbose {
                    self.steps[out.id.0].output = expressions::output(&out.slots)?;
                }
                out
            }
            PhysicalOperator { kind: OperatorKind::Distinct {
                input_layout, keys, ..
            }, .. } => {
                if input_layout.len() != input.slots.len()
                    || keys.iter().any(|key| key.slot.0 >= input.slots.len())
                {
                    return None;
                }
                let mut out = input;
                out.id = self.step(Operator::Unique, Source::Node(node), vec![out.id]);
                if verbose && !keys.is_empty() {
                    out.proof = Some(join::Proof::Unique(keys.iter().map(|k| k.slot.0).collect()));
                }
                out
            }
            PhysicalOperator { kind: OperatorKind::Sort {
                keys,
                presorted,
                input_layout,
                ..
            }, .. } => {
                if *presorted > keys.len() {
                    return None;
                }
                let keys = sort_keys(keys, input_layout, &input.slots)?;
                let mut out = input;
                out.id = self.step(
                    Operator::Sort {
                        keys,
                        presorted: *presorted,
                        stats: None,
                    },
                    Source::Node(node),
                    vec![out.id],
                );
                out
            }
            PhysicalOperator { kind: OperatorKind::LockRows {
                input: child,
                marks,
                policy,
            }, .. } => {
                use physical_plan::LockPolicy::*;
                let mode = match policy {
                    KeyShare | KeyShareNoWait | KeyShareSkipLocked => "Key Share",
                    Share | ShareNoWait | ShareSkipLocked => "Share",
                    NoKeyUpdate | NoKeyUpdateNoWait | NoKeyUpdateSkipLocked => "No Key Update",
                    Wait | NoWait | SkipLocked => "Update",
                };
                let wait = match policy {
                    KeyShare | Share | NoKeyUpdate | Wait => "Wait",
                    KeyShareNoWait | ShareNoWait | NoKeyUpdateNoWait | NoWait => "No Wait",
                    KeyShareSkipLocked | ShareSkipLocked | NoKeyUpdateSkipLocked | SkipLocked => {
                        "Skip Locked"
                    }
                };
                let targets = marks
                    .iter()
                    .map(|mark| {
                        // A physical row identifier is an internal input. Never
                        // expose it as a projected column under VERBOSE.
                        input.slots.get(mark.slots.clone())?;
                        let binding = child.locking_table(mark.source)?;
                        Some(origins.relation(binding)?.alias.clone())
                    })
                    .collect::<Option<_>>()?;
                input.id = self.step(
                    Operator::LockRows {
                        targets,
                        mode,
                        wait,
                        skipped: None,
                    },
                    Source::Node(node),
                    vec![input.id],
                );
                input
            }
            PhysicalOperator { kind: OperatorKind::Page { .. }, .. } | PhysicalOperator { kind: OperatorKind::Limit { .. }, .. } => {
                let mut out = input;
                let ties = match node {
                    PhysicalOperator { kind: OperatorKind::Page {
                        ties: Some((layout, keys)),
                        ..
                    }, .. } => sort_keys(keys, layout, &out.slots)?,
                    _ => vec![],
                };
                out.id = self.step(Operator::Limit(ties), Source::Node(node), vec![out.id]);
                // A parameter forwarded through the page boundary belongs
                // to the caller, even when its text matches a local field.
                let output = &mut self.steps[out.id.0].output;
                if verbose && output.len() == expressions::visible(&out.slots).count() {
                    for (name, slot) in output.iter_mut().zip(expressions::visible(&out.slots)) {
                        if let Label::Parameter(value) = slot {
                            *name = format!("({value})");
                        }
                    }
                }
                out
            }
            PhysicalOperator { kind: OperatorKind::Aggregate {
                keys,
                sets,
                expressions,
                hashed,
                input_layout,
                ..
            }, .. } => {
                let slot = |i: physical_expr::InputSlot| input.slots.get(i.0)?.as_ref();
                let labels = |keys: &[physical_plan::SortKey]| {
                    keys.iter()
                        .map(|key| slot(key.slot)?.key(&input_layout.column(key.slot.0)?.sql_type))
                        .collect::<Option<Vec<_>>>()
                };
                let groups = if sets.len() > 1 {
                    vec![]
                } else {
                    labels(keys)?
                };
                let hash_sets = (*hashed && !sets.is_empty())
                    || physical_plan::hash_group_keys(sets, input_layout, expressions);
                let mut grouping = Vec::new();
                if sets.len() > 1 || (!sets.is_empty() && !hash_sets) {
                    for set in sets {
                        grouping.push(Grouping {
                            hash: hash_sets && set.key_count != 0,
                            keys: labels(set.order.get(..set.key_count)?)?,
                            sort: if hash_sets {
                                vec![]
                            } else {
                                sort_keys(&set.order, input_layout, &input.slots)?
                            },
                        });
                    }
                }
                let slots = origins.targets.aggregate_outputs(
                    access,
                    input_layout,
                    &input.slots,
                    expressions,
                    outer,
                )?;
                let hashed = *hashed || hash_sets;
                let op = if !hashed
                    && grouping.is_empty()
                    && !keys.is_empty()
                    && expressions.iter().all(|e| {
                        matches!(e, AggregateExpr::GroupKey(_) | AggregateExpr::Dependent(_))
                    }) {
                    Operator::Group(groups)
                } else {
                    let strategy = if hash_sets && sets.iter().any(|s| s.key_count == 0) {
                        Aggregation::Mixed
                    } else if hashed {
                        Aggregation::Hashed
                    } else if groups.is_empty() && grouping.is_empty() {
                        Aggregation::Plain
                    } else {
                        Aggregation::Sorted
                    };
                    Operator::Aggregate {
                        phase: aggregate::Phase::of(expressions)?,
                        strategy,
                        groups,
                        sets: grouping,
                        disabled: hashed
                            && access
                                .settings
                                .is_some_and(|(_, s)| !s.boolean(variables::Key::EnableHashagg)),
                    }
                };
                let mut out = self.push(op, Source::Node(node), vec![input.id], slots);
                if verbose && !out.slots.is_empty() {
                    let group_keys = sets
                        .first()
                        .map_or(keys.as_slice(), |set| set.order.as_slice());
                    if sets.len() <= 1 && !group_keys.is_empty() {
                        out.proof = group_keys
                            .iter()
                            .map(|key| {
                                expressions.iter().position(
                                    |e| matches!(e, AggregateExpr::GroupKey(s) if *s == key.slot),
                                )
                            })
                            .collect::<Option<_>>()
                            .map(join::Proof::Unique);
                    }
                    self.steps[out.id.0].output = expressions::output(&out.slots)?;
                }
                out
            }
            _ => return None,
        })
    }
}

impl Plan {
    pub(in crate::session::explain) fn write_values(
        multiple: bool,
        output: Vec<String>,
        stats: Option<crate::write::InsertStats>,
    ) -> Self {
        let mut plan = Self { steps: vec![] };
        let op = if multiple {
            Operator::Values("*VALUES*".into())
        } else {
            Operator::Result
        };
        let runtime = stats.map_or(Runtime::NotRequested, |s| {
            Runtime::observed(s.batches, s.inputs, None)
        });
        plan.step(op, vec![], output, runtime);
        plan
    }
}

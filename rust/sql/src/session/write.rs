// Copyright (c) 2025 OceanBase.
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

use error::transaction::Failure as TxFailure;

use values::ScalarValue;
use std::time::{Duration, Instant};

use executor::{ExecContext, WriteBatch};
use variables::{Key, Value as Setting};

use super::{compile_write, explain::Summary, Reply, Session};
use crate::rows::{Access, Writer};

use super::trigger::{AfterQueue, StatementEvents, Target};
use crate::write::{ModifyTarget, WriteInput};

mod rule;
mod products;
pub(super) use products::{CommandPlan, Replacement};
pub(crate) use products::StatementProducts;
pub(crate) use rule::BoundRules;
use rule::RuleScope;
mod view;
pub(super) use view::ViewRows;
pub(crate) use view::JoinMetrics as ViewJoinMetrics;
mod conflict;
pub(super) mod partition_exists;
pub(super) mod exists;
pub(super) mod cte;
pub(super) mod commands;
mod merge;
pub(super) use merge::{PairJoin, SourceInput};
use merge::{ActionRows, MergeRows};
use conflict::Conflict;
pub(super) use conflict::ConflictProjection;

/// When a query feeds a write it owns the user parameters. Projected rows
/// feed separate internal slots of the target's assignment plan.
pub(super) struct ConflictTerms<'a> {
    pub exists: Option<&'a exists::Exists>,
    pub guard_query: Option<&'a ConflictProjection>,
    pub assignment_query: Option<&'a ConflictProjection>,
    pub indexes: &'a [engine::TabletId],
    pub action: &'static str,
    pub guard: &'a [std::sync::Arc<scalar::PhysicalExpr>],
    pub expression_keys: usize,
    pub image: Option<parser::ConflictImage>,
}

pub(super) struct WritePlan {
    pub(super) redirect_insert: bool,
    default_input: bool,
    replaces_delete: bool,
    pub(super) merging: bool,
    startup: Vec<std::sync::Arc<scalar::PhysicalExpr>>,
    pub(super) target: crate::CompiledWrite<crate::rows::BindingId>,
    pub(super) source: Option<super::ReadPlan>,
    actions: Vec<WritePlan>,
    matched: Option<Box<merge::MatchedJoin>>,
    pub(super) pair: Option<Box<merge::PairJoin>>,
    key_width: usize,
    conflict: Option<Conflict>,
    returning: Option<Returning>,
    pub(super) children: Vec<crate::CompiledWrite<crate::rows::BindingId>>,
}

/// Only reinterpret an unresolved column qualifier at the actual error
/// location. Subqueries and RETURNING aliases may shadow hidden ranges.
fn hidden_reference<'a>(
    error: error::Error, node: &parser::Node, names: impl Iterator<Item = &'a [u8]>,
) -> error::Error {
    use sql_error::{Diagnostic, LocatedDiagnostic, SqlState};
    let Some(report) = error.downcast_ref::<LocatedDiagnostic>() else { return error };
    if report.diagnostic.state != SqlState::UNDEFINED_TABLE { return error; }
    for name in names {
        if node.find_column_reference(|parts| matches!(parts, [row, _]
            if row.as_text() == name && row.span().start == report.offset)).is_some()
        {
            let name = String::from_utf8_lossy(name);
            let mut invalid = Diagnostic::error(SqlState::UNDEFINED_TABLE,
                format!(r#"invalid reference to FROM-clause entry for table "{name}""#));
            invalid.detail = Some(format!(r#"There is an entry for table "{name}", but it cannot be referenced from this part of the query."#));
            return invalid.at_offset(report.offset).into();
        }
    }
    error
}

/// Bound outer parameters are also used by RETURNING. A row from an
/// INSERT SELECT supplies separate internal assignment parameters.
#[derive(Clone, Copy, Default)]
struct MutationInput<'a> {
    parameters: &'a [ScalarValue],
    batch: WriteBatch<'a>,
    source: Option<&'a [ScalarValue]>,
    demand: Option<&'a commands::Request<'a>>,
}


struct Returning {
    observation: Option<Box<super::WriteSourcePlan>>,
    output: Vec<String>,
    needs_xmin: bool,
    needs_xmax: bool,
    needs_tid: bool,
    versions: Vec<RowVersion>,
    source_width: usize,
    // For scalar subplans, map source scan slots to captured input fields.
    // Unreferenced fields and an absent source have no capture.
    query_source: Option<Vec<Option<usize>>>,
    columns: Vec<crate::SelectColumn>,
    projection: ReturningProjection,
}

#[derive(Clone, Copy)]
enum RowVersion { Old, New }

enum ReturningProjection {
    Row {
        expressions: Vec<std::sync::Arc<scalar::PhysicalExpr>>,
        parameters: std::collections::BTreeMap<usize, sql_types::SqlType>,
    },
    Query(Box<super::ReadPlan>),
}

struct WriteResult {
    reply: Reply,
    settings: Option<Box<variables::SessionSettings>>,
    returned: Option<super::QueryRows>,
}

// Sending rows before commit would expose failed retries. Resolve symbolic
// OIDs while the final statement still holds its relation locks.
pub(super) fn returning_labels(
    access: &Access<'_>,
    returned: Option<&super::QueryRows>,
) -> error::Result<super::SavedLabels> {
    use sql_types::Oid;
    let mut labels = super::SavedLabels::default();
    let Some((columns, rows)) = returned else { return Ok(labels) };
    let mut save = |kind, id| -> error::Result<()> {
        if let std::collections::btree_map::Entry::Vacant(entry) = labels.objects.entry((kind, id)) {
            entry.insert(access.resolver()?.object_name(kind, catalog::Oid(id))?);
        }
        Ok(())
    };
    for (slot, column) in columns.iter().enumerate() {
        let ty = column.descriptor.sql_type.base_type();
        if let Some(record) = ty.record_element().or_else(|| ty.is_composite().then_some(ty.oid())) {
            if let std::collections::btree_map::Entry::Vacant(entry) = labels.records.entry(record) {
                entry.insert(super::record_output_types(access, record)?);
            }
        }
        let Some(kind) = column.descriptor.sql_type.builtin() else { continue };
        match kind {
            Oid::REGCLASS | Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC
            | Oid::REGPROCEDURE | Oid::REGOPERATOR => {
                for row in rows {
                    if let Some(id) = row[slot].as_i64().map_err(scalar::Error::from)? {
                        save(kind, id.try_into().map_err(|_| sql_error::invalid_row())?)?;
                    }
                }
            }
            Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY => {
                for row in rows {
                    if let Some(bytes) = row[slot].as_bytes().map_err(scalar::Error::from)? {
                        let array = sql_types::postgres::Array::parse(std::str::from_utf8(bytes)?, kind)
                            .ok_or_else(sql_error::invalid_row)?;
                        for id in array.elements.iter().flatten() {
                            save(kind.array_element().ok_or_else(sql_error::invalid_row)?, id.parse().map_err(|_| sql_error::invalid_row())?)?;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(labels)
}

fn image_flag(slot: usize) -> query::Expr {
    let flag = query::Var {
        relation: query::RelationIndex(0),
        identity: query::ColumnIdentity::Output(query::OutputOrdinal(slot)),
        column_type: sql_types::ColumnDesc { sql_type: sql_types::Oid::INT4.sql_type(), nullable: true },
        generated: false, width: catalog_types::ColumnWidth::Default,
    };
    query::Expr::Column(query::ColumnRef::Column(flag))
}

fn guard_image(expr: query::Expr, slot: usize, return_type: sql_types::SqlType) -> query::Expr {
    query::Expr::Call {
        // The projected view column has already resolved an untyped
        // literal to its exposed SQL type. Preserve that contract here.
        function: query::Function::NullExtend, sql: None, return_type,
        operands: Box::new([image_flag(slot), expr]), nullable: true,
    }
}

// A row constructor with NULL fields is still a non-NULL composite.
// Guard the whole version at its point of use, before casts or predicates.
fn guard_records(
    expr: &mut query::Expr, depth: usize,
    presence: &impl Fn(query::RelationIndex) -> Option<query::Expr>,
) {
    use query::{Expr, Function};
    if let Expr::Call { function: Function::WholeRow(relation, levels), .. } = expr {
        if *levels == depth {
            if let Some(flag) = presence(*relation) {
                let row = std::mem::replace(expr, Expr::Null);
                *expr = Expr::Call {
                    function: Function::NullExtend, sql: None, return_type: row.return_type().clone(),
                    operands: Box::new([flag, row]), nullable: true,
                };
            }
        }
    } else {
        expr.for_each_child_mut(|child| guard_records(child, depth, presence));
    }
}

fn guard_query_records(query: &mut query::Query<'_>, depth: usize, versions: &[usize]) {
    let guard = |expr: &mut query::Expr| guard_records(expr, depth, &|relation| {
        if !versions.contains(&relation.0) { return None; }
        let value = query::ColumnRef::Column(query::Var {
            relation, identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(catalog::TABLE_OID_COLUMN)),
            column_type: sql_types::ColumnDesc::new(sql_types::Oid::OID.sql_type(), true),
            generated: false, width: catalog_types::ColumnWidth::Default,
        });
        Some(if depth == 0 { query::Expr::Column(value) }
            else { query::Expr::OuterColumn { levels: depth, value } })
    });
    for item in &mut query.projection { guard(&mut item.expression); }
    for key in &mut query.order { guard(&mut key.expression); }
    for test in query.filter.iter_mut().chain(&mut query.having) {
        test.for_each_child_mut(guard);
    }
    for child in &mut query.subqueries { guard_query_records(child, depth + 1, versions); }
}

/// Translate output fields of nested views to the final base-row image.
/// The write already applied the view filters. Reapplying them here would
/// hide rows that were just updated out of the view.
fn returned_field(
    source: &query::RangeTableEntry<'_>, var: query::Var, stop: Option<catalog::Oid>,
    rule: Option<&crate::write::RuleImage>, views: &[crate::write::WriteView],
) -> Option<query::Expr> {
    use query::{ColumnRef, Expr, RangeTableEntry};
    let RangeTableEntry::View { query, table } = source else {
        return Some(Expr::Column(ColumnRef::Column(var)));
    };
    if stop == Some(table.id) {
        return Some(Expr::Column(ColumnRef::Column(var)));
    }
    let [base] = query.relations.as_slice() else { return None };
    let id = var.catalog_id()?.0;
    if let Some(catalog::RuleOutput::Columns(ids)) = views.iter()
        .find(|view| view.oid == table.id).and_then(|view| view.rule.as_ref()).map(|rule| &rule.output)
    {
        let mut child = var;
        let dest = *ids.get(usize::try_from(id).ok()?.checked_sub(1)?)?;
        child.identity = query::ColumnIdentity::Catalog(query::CatalogColumnId(dest));
        return returned_field(base, child, stop, rule, views);
    }
    // The right side of each SET reads OLD, never another SET expression.
    let assignment = rule.filter(|r| r.view == table.id)
        .and_then(|r| r.assignments.iter().find(|(column, _)| *column == id));
    let (mut field, input, remaining) = if let Some((_, expr)) = assignment {
        (expr.clone(), source, None)
    } else {
        let index = usize::try_from(id).ok()?.checked_sub(1)?;
        (query.scalar_projection(index)?, base, rule)
    };
    let mut invalid = false;
    field.substitute_columns(&mut |mut child, level| {
        let result = if level == 0 && child.relation.0 == 0 {
            child.relation = var.relation;
            returned_field(input, child, stop, remaining, views)
        } else { None };
        invalid |= result.is_none();
        result
    });
    (!invalid).then_some(field)
}

/// Project a referenced column once from the original join. The consumer
/// addresses that value by ordinal after its own fixed input fields.
fn capture_column(
    mut var: query::Var, captured: &mut Vec<query::Var>,
    inputs: &mut Vec<query::TargetEntry<'_>>, base: usize,
) -> query::Expr {
    let slot = captured.iter().position(|v| v == &var).unwrap_or_else(|| {
        let slot = captured.len();
        captured.push(var.clone());
        inputs.push(query::TargetEntry {
            sql_type: Some(var.column_type.sql_type.clone()),
            expression: query::Expr::Column(query::ColumnRef::Column(var.clone())),
            source_name: Default::default(), original_name: None, display_name: Default::default(),
            from_star: false, explicit_alias: false, parameter_template: None,
        });
        slot
    });
    var.relation = query::RelationIndex(0);
    var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(base + slot));
    query::Expr::Column(query::ColumnRef::Column(var))
}

// Estimate tuples per heap page before ANALYZE supplies a measured row count.
fn heap_density(table: &catalog::Relation) -> f64 {
    let width = table.codec().columns()
        .iter()
        .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
        .map(|c| match c.column_type.sql_type.oid().len_bytes() {
            n if n > 0 => i32::from(n),
            _ => 32,
        })
        .sum::<i32>();
    f64::from((8168 / (28 + width)).max(1))
}

impl Returning {
    fn bind(
        access: &Access<'_>, query: crate::QuerySource<'_>, types: binding::state::Parameters<'_>,
        target: &crate::CompiledWrite<crate::rows::BindingId>, inputs: &mut Vec<query::TargetEntry<'_>>,
        missing_source: bool, ranges: &[String],
    ) -> error::Result<Self> {
        let kind = &target.kind;
        if let Some(view) = target.views.iter().rev().find(|view| view.rule.as_ref()
            .is_some_and(|rule| rule.instead && rule.output == catalog::RuleOutput::None))
        {
            let event = match kind {
                crate::WriteKind::Insert => "INSERT",
                crate::WriteKind::Update => "UPDATE",
                crate::WriteKind::Delete => "DELETE",
            };
            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"cannot perform {event} RETURNING on relation "{}""#, view.name));
            report.hint = Some(format!("You need an unconditional ON {event} DO INSTEAD rule with a RETURNING clause."));
            return Err(report.into());
        }
        let (mut slots, stop): (Vec<_>, _) = match &target.table {
            ModifyTarget::Table(id) => (access.resolve(id)?.codec().columns().iter().map(|c| c.id).collect(), None),
            ModifyTarget::View(view) => (view.metadata.columns.iter().map(|c| c.id).collect(), Some(view.metadata.id)),
        };
        let image_width = slots.len();
        slots.push(catalog::XMAX_COLUMN);
        let purpose = crate::select::SelectPurpose::Returning {
            parameters: types,
            insert: matches!(kind, crate::WriteKind::Insert),
        };
        let images = query.node.as_query().into_iter().flat_map(|q| q.sources())
            .filter_map(|table| table.returning_image()).collect::<Vec<_>>();
        let version = |alias: &[u8]| images.iter().find(|(name, _)| *name == alias).map(|(_, new)| usize::from(*new));
        let mut analyzed = crate::select::analyze_select(access.resolver()?, b"", query, purpose, || Ok(access))?;
        if analyzed.query.projection.is_empty() {
            let start = query.node.as_query().and_then(|q| q.projections().next())
                .map(|p| p.expression().as_node().span().start).ok_or_else(sql_error::syntax)?;
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "RETURNING must have at least one column").at_offset(start).into());
        }
        if let Some(index) = analyzed.query.projection.iter().position(|p| p.expression.contains_aggregate()) {
            let error = sql_error::Diagnostic::error(sql_error::SqlState::GROUPING_ERROR,
                "aggregate functions are not allowed in RETURNING");
            return Err(match query.node.as_query().and_then(|q| q.projections().nth(index)) {
                Some(target) => error.at_offset(target.expression().as_node().span().start).into(),
                None => error.into(),
            });
        }
        if let Some(index) = analyzed.query.projection.iter().position(|p| p.expression.contains_window()) {
            let error = sql_error::Diagnostic::error(sql_error::SqlState::WINDOWING_ERROR,
                "window functions are not allowed in RETURNING");
            return Err(match query.node.as_query().and_then(|q| q.projections().nth(index)) {
                Some(target) => error.at_offset(target.expression().as_node().span().start).into(),
                None => error.into(),
            });
        }
        // RETURNING expressions run on captured row images. Lift singleton
        // subqueries before planning so the scan planner never has to reopen
        // an outer image inside a nested VALUES relation.
        if !images.is_empty() && !analyzed.query.subqueries.is_empty() {
            let lifted = (0..analyzed.query.projection.len())
                .map(|slot| analyzed.query.scalar_projection(slot)).collect::<Option<Vec<_>>>();
            if let Some(lifted) = lifted {
                for (target, expr) in analyzed.query.projection.iter_mut().zip(lifted) {
                    target.expression = expr;
                }
                analyzed.query.subqueries.clear();
            } else {
                let versions = analyzed.query.relations.iter().enumerate().filter_map(|(i, source)|
                    version(source.visible_name()).map(|_| i)).collect::<Vec<_>>();
                guard_query_records(&mut analyzed.query, 0, &versions);
            }
        }
        slots.extend([catalog::XMIN_COLUMN, catalog::TABLE_OID_COLUMN]);
        let needs_tid = analyzed.query.visit_returning_columns(|_, _, id| id == Some(crate::rows::CTID_COLUMN));
        let tid_start = slots.len();
        if needs_tid {
            // Current, OLD and NEW physical addresses precede the user images.
            slots.extend([crate::rows::CTID_COLUMN, 0, 0]);
        }
        let image_start = slots.len();
        if !images.is_empty() {
            // The final two slots distinguish an absent image from a row
            // whose user columns all happen to be NULL.
            // The row images already include the hidden key when present.
            // Keep a tableoid per image because UPDATE may move partitions.
            slots.resize(image_start + image_width * 2 + 4, 0);
        }
        let target_width = slots.len();
        let mut needs_xmin = false;
        let mut needs_xmax = false;
        let mut captured = Vec::new();
        let mut expressions = Vec::new();
        let explain = query.settings.explain_write.is_some();
        let mut output = Vec::new();
        // Star expansion may yield multiple bound slots. Associate each
        // non-expanded slot with its original projection in binding order.
        let mut explicit = query.node.as_query().into_iter().flat_map(|q| q.projections())
            .map(|p| p.expression().as_node())
            .filter(|node| node.wildcard_path().is_none() && node.record_star().is_none());
        let mut needs_query = false;
        let source_slots = (!analyzed.query.subqueries.is_empty() && analyzed.query.relations.len() > 1 + images.len())
            .then(|| analyzed.range_slots(1).map(<[u64]>::to_vec)).flatten();
        let mut query_source = None;
        let mut origins = query.settings.explain_write.filter(|_| !analyzed.query.subqueries.is_empty())
            .map(|_| Box::new(super::explain::Origins::new(&analyzed.query)));
        let mut read = crate::select::plan_with_origins(access.resolver()?, analyzed, crate::select::ScanParameters::Execute(&[]),
            origins.as_deref_mut().map(|observer| observer as &mut dyn crate::select::PlanOrigins<_, _>), |query| {
            if query.grouping.is_some() || query.relations.is_empty() {
                return Err(sql_error::unsupported());
            }
            needs_query = !query.subqueries.is_empty() &&
                (0..query.projection.len()).any(|i| query.scalar_projection(i).is_none());
            if needs_query && query.relations.len() != 1 + images.len() {
                if query.relations.len() != 2 + images.len() { return Err(sql_error::unsupported()); }
                let layout = source_slots.as_ref().ok_or_else(sql_error::unsupported)?;
                let mut source = vec![None; layout.len()];
                let mut unknown = false;
                if !missing_source {
                    query.visit_range_columns(query::RelationIndex(1), |var| {
                        let Some(slot) = var.catalog_id().and_then(|id| layout.iter().position(|&i| i == id.0))
                            else { unknown = true; return };
                        if source[slot].is_some() { return; }
                        let mut var = var.clone();
                        if matches!(kind, crate::WriteKind::Insert) { var.relation.0 -= 1; }
                        source[slot] = Some(captured.len());
                        capture_column(var, &mut captured, inputs, target_width);
                    });
                }
                if unknown { return Err(sql_error::unsupported()); }
                query_source = Some(source);
            }
            if needs_query {
                needs_xmin = query.visit_returning_columns(|_, _, id| id == Some(catalog::XMIN_COLUMN));
                needs_xmax = query.visit_returning_columns(|_, _, id| id == Some(catalog::XMAX_COLUMN));
                return Ok(());
            }
            for index in 0..query.projection.len() {
                let mut expression = query.scalar_projection(index).ok_or_else(sql_error::unsupported)?;
                // A simple view's output belongs to the rewritten target.
                // Keep the original scope for expressions that also name a
                // source or an OLD/NEW image.
                let mut base_scope = None;
                if explain && stop.is_none() && !target.views.is_empty() {
                    let mut target_only = true;
                    expression.substitute_columns(&mut |var, level| {
                        target_only &= level == 0 && var.relation.0 == 0;
                        None
                    });
                    if target_only {
                        let mut scope = query;
                        while let Some(query::RangeTableEntry::View { query: inner, .. }) = scope.relations.first() {
                            scope = inner;
                        }
                        base_scope = Some(scope);
                    }
                }
                if explain && base_scope.is_none() {
                    // Deparse while OLD, NEW and the target still have their
                    // range identities. Lowering replaces them with row slots.
                    let qualified = matches!(kind, crate::WriteKind::Insert)
                        || query.relations.len() > images.len() + 1
                        || match &target.table {
                            ModifyTarget::Table(id) => access.resolve(id)?.has_descendants(),
                            ModifyTarget::View(_) => true,
                        };
                    let member = target.delete_join.as_ref().map(|join| sql_types::postgres::identifier::quote(join.target.clone()))
                        .or_else(|| target.terms.as_ref().and_then(|terms| terms.inheritance_range.as_ref())
                            .map(|name| sql_types::postgres::identifier::quote(format!("{name}_1"))));
                    let join = match &target.table {
                        ModifyTarget::View(v) => v.join.as_deref().filter(|j| j.action.is_some()),
                        _ => None,
                    };
                    let action = !query.projection[index].from_star
                        && explicit.next().is_some_and(parser::Node::is_merge_action_value);
                    output.push(if action {
                        "MERGE_ACTION()".to_owned()
                    } else if let Some(join) = join {
                        super::explain::mutation::view::returning_term(access.resolver()?, query, &expression, join)?
                    } else {
                        access.resolver()?.returning_term(query, &expression, qualified, member.as_deref())?
                    });
                }
                let presence = |relation: query::RelationIndex| {
                    let alias = query.relations.get(relation.0)?.visible_name();
                    version(alias).map(|i| target_width - 2 + i)
                };
                let whole = match &expression {
                    query::Expr::Call { function: query::Function::WholeRow(r, _), .. } => presence(*r),
                    _ => None,
                };
                let mut invalid = false;
                expression.substitute_columns(&mut |var, level| {
                    let source = query.relations.get(var.relation.0)?;
                    if level != 0 || (var.relation.0 != 0 && version(source.visible_name()).is_none()) {
                        return None;
                    }
                    let flag = presence(var.relation).map(|slot| (slot, var.column_type.sql_type.clone()));
                    let result = returned_field(source, var, stop, target.rule_image.as_deref(), &target.views);
                    invalid |= result.is_none();
                    match flag {
                        Some((slot, ty)) if whole.is_none() => Some(guard_image(result?, slot, ty)),
                        _ => result,
                    }
                });
                if invalid { return Err(sql_error::unsupported()); }
                if let Some(scope) = base_scope {
                    output.push(access.resolver()?.returning_term(scope, &expression, true, None)?);
                }
                expression.substitute_columns(&mut |mut var, level| {
                    if level != 0 { return None; }
                    if var.relation.0 == 0 {
                        needs_xmax |= var.catalog_id().is_some_and(|id| id.0 == catalog::XMAX_COLUMN);
                        needs_xmin |= var.catalog_id().is_some_and(|id| id.0 == catalog::XMIN_COLUMN);
                        return None;
                    }
                    if let Some(source) = query.relations.get(var.relation.0) {
                        let alias = source.visible_name();
                        if let Some(version) = version(alias) {
                            let id = var.catalog_id()?.0;
                            let slot = match id {
                                catalog::TABLE_OID_COLUMN => target_width - 4 + version,
                                crate::rows::CTID_COLUMN => tid_start + 1 + version,
                                _ => image_start + version * image_width + slots[..image_width].iter().position(|slot| *slot == id)?,
                            };
                            var.relation = query::RelationIndex(0);
                            var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(slot));
                            return Some(query::Expr::Column(query::ColumnRef::Column(var)));
                        }
                    }
                    if missing_source { return Some(query::Expr::Null); }
                    // NOT MATCHED INSERT reads the source as the left
                    // side of its anti join, while RETURNING names it second.
                    if matches!(kind, crate::WriteKind::Insert) { var.relation.0 -= 1; }
                    // Keep just the referenced source values from the exact
                    // join row chosen for this mutation. Target variables
                    // still read the final image after BEFORE triggers.
                    Some(capture_column(var, &mut captured, inputs, target_width))
                });
                slots.resize(target_width + captured.len(), 0);
                if !images.is_empty() {
                    guard_records(&mut expression, 0, &|relation| Some(image_flag(presence(relation)?)));
                }
                expressions.push(codegen::session_expression(&expression, &slots)?);
            }
            Ok(())
        })?;
        let columns = read.columns().to_vec();
        let mut observation = None;
        let projection = if needs_query {
            if let (Some(mut origins), Some(options)) = (origins, query.settings.explain_write) {
                origins.returning_images(&read, ranges).ok_or_else(sql_error::unsupported)?;
                observation = Some(Box::new(super::WriteSourcePlan::new(origins, options, access, &[], false)?));
            }
            read.returning_input(images.len() + usize::from(query_source.is_some()))?;
            ReturningProjection::Query(Box::new(read))
        } else {
            ReturningProjection::Row { expressions, parameters: read.into_parameter_types() }
        };
        let versions = images.iter().map(|(_, new)| if *new { RowVersion::New } else { RowVersion::Old }).collect();
        Ok(Self { observation, output, columns, projection, needs_xmin, needs_xmax, needs_tid, versions, query_source, source_width: captured.len() })
    }
}

impl ModifyTarget<crate::rows::BindingId> {
    fn destination<'a>(&'a self, relation: Option<&'a catalog::Relation>) -> error::Result<Target<'a>> {
        match self {
            ModifyTarget::Table(_) => Ok(Target::Table(relation.ok_or_else(sql_error::invalid_row)?)),
            ModifyTarget::View(view) => Ok(Target::View(view)),
        }
    }

}

impl WritePlan {
    fn events(&self, target: Target<'_>) -> StatementEvents {
        let mut events = StatementEvents::default();
        if !target.triggers().is_empty() {
            for plan in std::iter::once(self).chain(&self.actions) {
                events.include(target, &plan.target.operation);
                if let Some(conflict) = &plan.conflict {
                    if let Some(update) = conflict.update.as_ref().filter(|_| conflict.select_lock.is_none()) {
                        events.include(target, &update.operation);
                    }
                }
            }
        }
        events
    }

    pub(super) fn columns(&self) -> &[crate::SelectColumn] {
        self.returning.as_ref().map_or(&[], |output| &output.columns)
    }

    pub(super) fn write_leaves(&self) -> &[(crate::rows::BindingId, String)] {
        self.target.terms.as_ref().and_then(|terms| terms.source.as_ref())
            .map_or(&[], |source| source.write_leaves())
    }

    pub(super) fn merge_actions(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(&self.actions)
    }

    pub(super) fn merge_inputs(&self) -> impl Iterator<Item = (&Self, &super::ReadPlan)> {
        self.merge_actions().enumerate().filter_map(|(branch, plan)| {
            merge::input(self.matched.as_deref(), branch, plan).map(|(source, _)| (plan, source))
        })
    }

    fn statement_products(&self) -> Option<&StatementProducts> {
        self.target.terms.as_ref()?.statement.as_deref()
    }

    pub(super) fn independent_merge(&self) -> bool {
        self.pair.is_none() && self.merge_actions().all(|arm| {
            let target = &arm.target;
            arm.source.is_some() && target.also.is_empty() && target.update_actions.is_empty()
                && target.delete_join.is_none() && target.views.iter().all(|v|
                    v.also.is_none() && v.rule.as_ref().is_none_or(|rule| rule.instead))
        })
    }

    pub(super) fn reads_images(&self) -> bool {
        self.returning.as_ref().is_some_and(|output| matches!(output.projection, ReturningProjection::Query(_)))
    }

    pub(super) fn returning_plan(&self, access: &Access<'_>, values: &[ScalarValue]) -> error::Result<Option<super::explain::Plan>> {
        let Some(Returning { observation: Some(observation), projection: ReturningProjection::Query(read), .. }) = &self.returning else {
            return Ok(None);
        };
        observation.describe(access, read, values)
    }

    pub(super) fn measured_returning(&self) -> error::Result<Option<super::explain::Plan>> {
        self.returning.as_ref().and_then(|r| r.observation.as_ref()).map(|o| o.take()).transpose()
    }

    pub(super) fn output(&self) -> &[String] {
        self.returning.as_ref().map_or(&[], |r| &r.output)
    }

    pub(super) fn conflict_terms(&self) -> Option<ConflictTerms<'_>> {
        let conflict = self.conflict.as_ref()?;
        use parser::query::ConflictSelect::*;
        let action = match conflict.select_lock {
            Some(Unlocked) => "SELECT",
            Some(Update) => "SELECT FOR UPDATE",
            Some(NoKeyUpdate) => "SELECT FOR NO KEY UPDATE",
            Some(Share) => "SELECT FOR SHARE",
            Some(KeyShare) => "SELECT FOR KEY SHARE",
            None if conflict.update.is_some() => "UPDATE",
            None => "NOTHING",
        };
        Some(ConflictTerms {
            exists: conflict.exists.as_deref(),
            guard_query: conflict.guard_query.as_deref(),
            assignment_query: conflict.assignment_query.as_deref(),
            indexes: &conflict.arbiters, action, guard: &conflict.guard,
            expression_keys: conflict.expressions.len(), image: conflict.guard_image,
        })
    }

    pub(super) fn compile(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
    ) -> error::Result<Self> {
        Self::compile_scoped(access, write, types, &[])
    }

    pub(super) fn compile_scoped(
        access: &Access<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        ranges: &[String],
    ) -> error::Result<Self> {
        if let Some((first, rest)) = write.node.merge_actions() {
            let mut plan = Self::compile_merge(access, write, types, first, rest).map_err(|error|
                hidden_reference(error, write.node, write.node.merge_names().iter().map(parser::Node::as_text)))?;
            plan.merging = true;
            return Ok(plan);
        }
        let start = write.settings.explain_write.filter(|o| o.summary).map(|_| Instant::now());
        let mut plan = Self::compile_action(access, write, types, None, ranges)?;
        if let (Some(options), ModifyTarget::View(view), None) =
            (write.settings.explain_write, &plan.target.table, &plan.source)
        {
            if view.join.is_some() && options.analyze {
                let terms = plan.target.terms.as_mut().ok_or_else(sql_error::invalid_row)?;
                terms.view_join = Some(Default::default());
            } else if view.join.is_none() && !matches!(plan.target.kind, crate::WriteKind::Insert) {
                let terms = plan.target.terms.as_mut().ok_or_else(sql_error::invalid_row)?;
                terms.view_input = Some(Box::new(super::ViewInput::bind(access, view.metadata.id, options.analyze)?));
            }
        }
        if let (Some(options), ModifyTarget::Table(id)) = (write.settings.explain_write, &plan.target.table) {
            let base = access.resolve(id)?;
            if !plan.target.views.is_empty() && plan.target.terms.as_ref().is_some_and(|t|t.view_filters.is_none()) {
                let filters = super::ViewFilters::bind(access, &plan.target, &base, options.analyze)?;
                plan.target.terms.as_mut().ok_or_else(sql_error::invalid_row)?.view_filters = filters;
            }
            let event = plan.event();
            if base.has_rules {
                let terms = plan.target.terms.as_mut().ok_or_else(sql_error::invalid_row)?;
                if terms.rules.is_none() {
                    terms.statement = StatementProducts::bind(access,&base,event,write.settings)?;
                    let mut durations = Vec::new();
                    let rules = BoundRules::bind(access, &base, event, plan.returning.is_some(),
                        options.summary.then_some(&mut durations))?;
                    if let Some(times) = &mut terms.rule_time {
                        durations.append(&mut times.products);
                        times.products = durations;
                    }
                    if options.analyze {
                        if rules.key_update.is_some() && event == catalog::TriggerEvent::Insert {
                            terms.insert_rule = Some(Default::default());
                        } else if plan.target.delete_join.is_some() {
                            terms.rule_metrics = Some(Default::default());
                        }
                    }
                    terms.rules = Some(Box::new(rules));
                }
                if plan.returning.is_some() && terms.rules.as_ref().and_then(|r|r.key_update.as_ref()).is_some_and(|r| !r.returns_row) {
                    return Err(sql_error::unsupported());
                }
            }
        }
        if let (Some(start), Some(times)) = (start, plan.target.terms.as_mut().and_then(|t| t.rule_time.as_mut())) {
            // Product binding is nested in compile_action. Charge shared
            // setup only once and exclude each independently timed interval.
            times.planning = start.elapsed().checked_sub(times.products.iter().sum());
        }
        // Each product reopens the same bound input. Only the immutable
        // plan and origins are shared, never an execution's counters.
        if write.settings.explain_write.is_some_and(|o| o.analyze) {
            if let Some(terms) = &mut plan.target.terms {
                let count = terms.rules.as_ref().map_or(0, |r| r.actions.len())
                    + plan.target.update_actions.len() + plan.target.also.len();
                terms.row_metrics.resize_with(count, || {
                    let mut sample = crate::rows::RuleStats::default();
                    sample.input.view_input = terms.view_input.as_ref().map(|v| Box::new(v.for_product()));
                    sample.input.source = terms.source.as_ref().map(|s| Box::new(s.for_product()));
                    sample
                });
            }
        }
        Ok(plan)
    }

    fn compile_action(
        access: &Access<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        capture: Option<&mut merge::Capture>, ranges: &[String],
    ) -> error::Result<Self> {
        if let Some((mutation, projection)) = write.node.returning_projection() {
            let mut aliases = [None, None];
            for (new, name, offset) in write.node.returning_aliases() {
                use sql_error::{Diagnostic, SqlState};
                let version = usize::from(new);
                if aliases[version].is_some() {
                    let label = if new { "NEW" } else { "OLD" };
                    return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                        format!("{label} cannot be specified multiple times")).at_offset(offset).into());
                }
                let duplicate = projection.as_query().into_iter().flat_map(|q| q.sources())
                    .filter(|node| node.returning_image().is_none()).filter_map(|node| node.as_named_table())
                    .any(|table| table.alias.unwrap_or(table.name).as_text() == name);
                if duplicate || aliases.contains(&Some(name)) {
                    return Err(Diagnostic::error(SqlState::DUPLICATE_ALIAS,
                        format!(r#"table name "{}" specified more than once"#, std::str::from_utf8(name)?))
                        .at_offset(offset).into());
                }
                aliases[version] = Some(name);
            }
            let mutation = crate::WriteSource { node: &mutation, ..write };
            let query = crate::QuerySource { node: &projection, source: write.source, settings: write.settings };
            if let Some(target) = mutation.node.joined_write_target() {
                return Self::joined(access, mutation, types, target, Some(query), capture);
            }
            if mutation.node.insert_select().is_some() && mutation.node.is_merge_action() {
                return Self::insert_query(access, mutation, types, Some(query), capture);
            }
            let mut plan = Self::compile(access, mutation, types)?;
            plan.returning = Some(Returning::bind(access, query, types, &plan.target, &mut Vec::new(), false, ranges)
                .map_err(|error| {
                    // Let RETURNING bind first so a real relation or image
                    // alias named excluded can shadow the action namespace.
                    if mutation.node.conflict_update() || mutation.node.conflict_select() {
                        return hidden_reference(error, &projection, std::iter::once(&b"excluded"[..]));
                    }
                    error
                })?);
            return Ok(plan);
        }
        if let Some((keys, insert)) = write.node.conflict_target() {
            let mut plan = Self::compile(access, crate::WriteSource { node: &insert, ..write }, types)?;
            let table = access.resolve(plan.target.table.stored()?)?;
            plan.conflict = Some(Conflict::compile(access, write, &table, keys, &plan, types)?);
            return Ok(plan);
        }
        if let Some(target) = write.node.joined_write_target() {
            return Self::joined(access, write, types, target, None, capture);
        }
        if write.node.insert_select().is_none() {
            if write.node.kind() == parser::NodeKind::Update {
                validate_assignment_sources(write.node)?;
            }
            let target = binding::write_target(write.node).ok_or_else(sql_error::unsupported)?;
            let mut family = Vec::new();
            let mut projections = Vec::new();
            let planning = write.settings.explain_write.filter(|o| o.summary).map(|_| &mut projections);
            let table = access.planned_target((&target.source).into(), &target.kind,
                crate::write::ViewCommand::Ordinary, &mut family, planning)
                .map_err(|err| crate::write::locate_target(target.source, err))?;
            if table.views.iter().any(|v| v.rule.as_ref().is_some_and(|r| !r.new_keys.is_empty())) {
                return Self::joined(access,write,types,target.source,None,capture);
            }
            if target.source.only && table.views.is_empty() { family.clear(); }
            let resolver = access.resolver()?;
            let bound = crate::write::bind_action(resolver, write, types, &target, &table)?;
            if let query::BoundWrite::Insert { rows, .. } = &bound {
                if rows.iter().flatten().any(|a| a.value.expressions().into_iter()
                    .any(query::Expr::contains_set_returning_call))
                {
                    let node = write.node.project_insert_row().ok_or_else(sql_error::unsupported)?;
                    return Self::insert_query(access, crate::WriteSource { node: &node, ..write }, types, None, None);
                }
            }
            let mut root = crate::write::lower_action(resolver, write, target.kind, table, bound, false)?;
            if let Some(times) = root.terms.as_mut().and_then(|t| t.rule_time.as_mut()) {
                times.products.splice(..0, projections);
            }
            // WriteTerms are only captured by EXPLAIN. Choose the same rule
            // path for execution from the lowered, unrestricted DELETE scan.
            let loop_only = root.views.is_empty()
                && matches!(&root.operation, executor::plan::write::WriteOperation::Delete(input)
                    if matches!(input.selection, executor::plan::PrimaryKeySelection::Full)
                        && input.condition.is_empty())
                && access.settings.is_some_and(|(_, settings)| {
                    !settings.boolean(variables::Key::EnableHashjoin) && !settings.boolean(variables::Key::EnableMergejoin)
                });
            if let (true, ModifyTarget::Table(id)) = (root.delete_key.is_some() || loop_only, &root.table) {
                let base = access.resolve(id)?;
                let alias = if root.views.is_empty() {
                    target.source.alias.unwrap_or(target.source.name).as_text()
                } else {
                    base.name.as_bytes()
                };
                root.delete_join = crate::write::DeleteRuleJoin::bind(resolver, &base, root.delete_key, alias, target.source.only)?;
            }
            if let Some(terms) = &mut root.terms {
                if !matches!(root.kind, crate::WriteKind::Insert) {
                    terms.alias = target.source.alias.map(|name| std::str::from_utf8(name.as_text()))
                        .transpose()?.map(str::to_owned);
                }
                if root.views.is_empty() && !target.source.only && !matches!(root.kind, crate::WriteKind::Insert) {
                    if let ModifyTarget::Table(id) = &root.table {
                        let relation = access.resolve(id)?;
                        let name = catalog::TableName { schema: &relation.schema_name, table: &relation.name };
                        if resolver.relation(name)?.is_some_and(|r| r.inheritance_target()) {
                            let alias = target.source.alias.unwrap_or(target.source.name).as_text();
                            terms.inheritance_range = Some(std::str::from_utf8(alias)?.to_owned());
                        }
                    }
                }
            }
            // Bind against each physical layout before writing anything. Child
            // columns need not share the parent's IDs, order, or primary key.
            let children = Self::compile_children(access, &root, family, write, types, false)?;
            return Ok(Self { default_input: false, replaces_delete: false, merging: false, redirect_insert: false, startup: Vec::new(), target: root, conflict: None, returning: None, actions: Vec::new(), matched: None, pair: None, key_width: 0, source: None, children });
        }
        Self::insert_query(access, write, types, None, capture)
    }

    fn compile_children(
        access: &Access<'_>, root: &crate::CompiledWrite<crate::rows::BindingId>,
        family: Vec<catalog::Relation>, write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>, locator: bool,
    ) -> error::Result<Vec<crate::CompiledWrite<crate::rows::BindingId>>> {
        if family.is_empty() { return Ok(Vec::new()); }
        let parent = access.resolve(root.table.stored()?)?;
        family.into_iter().map(|member| {
            let name = crate::TableReference {
                schema: Some(member.schema_name.as_bytes()), name: member.name.as_bytes(),
            };
            let mut table = access.inherited_write(name)?;
            if table.handle.stored()?.version != member.version() {
                return Err(engine::TransactionError::Outcome(TxFailure::StaleSchema).into());
            }
            table.catalog.schema = parent.schema_name.as_bytes().to_vec();
            if locator {
                table.bind_heap_locator(crate::rows::heap_locator(&member).ok_or_else(sql_error::unsupported)?);
            }
            table.views = root.views.clone();
            if let Some(first) = table.views.first_mut() {
                first.retarget(&member)?;
                table.via_view = true;
            }
            crate::prepare_write(access.resolver()?, write, types, |_, _| Ok(table))
        }).collect()
    }

    fn insert_query(
        access: &Access<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        returning: Option<crate::QuerySource<'_>>,
        capture: Option<&mut merge::Capture>,
    ) -> error::Result<Self> {
        let query = write.node.insert_select().ok_or_else(sql_error::unsupported)?;
        let input = crate::QuerySource { node: query, source: write.source, settings: write.settings };
        Self::projected(access, input, types, 0, None, returning, false, capture, |inputs| {
            let node = write.node.insert_parameter_row(inputs.len()).ok_or_else(sql_error::unsupported)?;
            let row = crate::WriteSource { node: &node, ..write };
            let params = binding::state::Parameters::Prepared(inputs);
            if write.node.is_merge_action() {
                crate::prepare_write(access.resolver()?, row, params, |table, kind|
                    access.action_target(table, kind, crate::write::ViewCommand::Merge))
            } else {
                compile_write(access, row, params)
            }
        })
    }

    fn joined(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
        target: parser::query::NamedTable<'_>,
        returning: Option<crate::QuerySource<'_>>,
        capture: Option<&mut merge::Capture>,
    ) -> error::Result<Self> {
        let kind = match write.node.kind() {
            parser::NodeKind::Delete => crate::WriteKind::Delete,
            parser::NodeKind::Update => crate::WriteKind::Update,
            _ => return Err(sql_error::unsupported()),
        };
        validate_assignment_sources(write.node)?;
        let command = if write.node.is_merge_action() { crate::write::ViewCommand::Merge }
            else { crate::write::ViewCommand::Joined };
        let mut family = Vec::new();
        let mut projections = Vec::new();
        let planning = write.settings.explain_write.filter(|o| o.summary).map(|_| &mut projections);
        let mut table = access.planned_target((&target).into(), &kind, command, &mut family, planning)
            .map_err(|err| crate::write::locate_target(target, err))?;
        if target.only && table.views.is_empty() { family.clear(); }
        for (column, value) in write.node.update_assignments() {
            // The generated single-row mutation below uses a private name
            // for the target key. Diagnose user assignments before renaming it.
            if !table.via_view && matches!(column.column_path(), Some([name])
                if name.as_text() == catalog_types::ROWID_NAME.as_bytes()
                    && table.catalog.columns.iter().any(|c|
                        c.id == catalog_types::ROWID_COLUMN && c.name == name.as_text()
                            && c.visibility == catalog_types::ColumnVisibility::Hidden))
            {
                return Err(crate::write::read_only_rowid());
            }
            if value.wildcard_path().is_some() {
                let Some([name]) = column.column_path() else { continue };
                let Some(field) = table.catalog.columns.iter().find(|c| c.name == name.as_text()) else { continue };
                let ty = field.column_type.sql_type.base_type();
                if !ty.is_composite() {
                    let label = access.resolver()?.format_type(ty.oid(), None)?;
                    let mut error = sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                        format!(r#"column "{}" is of type {label} but expression is of type record"#,
                            String::from_utf8_lossy(name.as_text())));
                    error.hint = Some("You will need to rewrite or cast the expression.".into());
                    return Err(error.at_offset(value.span().start).into());
                }
            }
        }
        if let Some(view) = table.views.iter().find(|v| v.rule.as_ref().is_some_and(|r| !r.new_keys.is_empty())) {
            if table.views.len()!=1 || !family.is_empty() || returning.is_some() || capture.is_some()
                || access.resolve(table.handle.stored()?)?.is_partitioned() {
                return Err(sql_error::unsupported());
            }
            let (select, mutation, width) = view.new_image_plans(write.node)?;
            let input = crate::QuerySource {node:&select, source:write.source, settings:write.settings};
            return Self::projected(access,input,types,width,None,None,false,None,|inputs|{
                let source = crate::WriteSource {node:&mutation,..write};
                let mut root = crate::prepare_write(access.resolver()?,source,binding::state::Parameters::Prepared(inputs),|_,_|Ok(table))?;
                if let Some(times) = root.terms.as_mut().and_then(|t| t.rule_time.as_mut()) {
                    times.products.splice(..0, projections);
                }
                Ok(root)
            });
        }
        let relation;
        let mut partitioned = false;
        let private_names;
        let (key, nulls_not_distinct, locator) = match &table.handle {
            ModifyTarget::View(_) => (vec![], false, None),
            ModifyTarget::Table(id) => {
                relation = access.resolve(id)?;
                partitioned = relation.is_partitioned();
                if let Some(column) = crate::rows::heap_locator(&relation) {
                    table.bind_heap_locator(column.clone());
                    let mut field = column.clone();
                    for layer in &mut table.views { field = layer.add_locator(field); }
                    (vec![crate::rows::HEAP_LOCATOR], false, Some(vec![column]))
                } else if !table.views.is_empty() && relation.primary_name.is_some() {
                    // The view may rename or omit the primary key. Carry it
                    // through private target projections at every view layer.
                    let codec = relation.codec();
                    let columns = codec.primary_slots().iter()
                        .map(|&slot| codec.columns()[slot].clone()).collect::<Vec<_>>();
                    private_names = columns.iter().map(|column| {
                        let name = format!("\0row_key_{}", column.id);
                        let mut field = column.clone();
                        field.name = name.as_bytes().to_vec();
                        field.visibility = catalog_types::ColumnVisibility::Hidden;
                        for layer in &mut table.views { field = layer.add_locator(field); }
                        name
                    }).collect::<Vec<_>>();
                    (private_names.iter().map(String::as_str).collect(), false, Some(columns))
                } else if partitioned {
                    // Parent keys include the partition columns. A virtual
                    // locator would compare equal for all clustered leaves.
                    let fields = relation.codec().columns();
                    let available = fields.iter().filter(|field| field.not_null_for_read)
                        .map(|field| field.id).collect::<Vec<_>>();
                    let ids = access.resolver()?.grouping_key(relation.oid(), false, &available)?
                        .ok_or_else(sql_error::unsupported)?;
                    let columns = ids.iter().map(|id| fields.iter().find(|field| field.id == *id)
                        .cloned().ok_or_else(sql_error::invalid_row)).collect::<error::Result<Vec<_>>>()?;
                    private_names = columns.iter().map(|column| String::from_utf8(column.name.clone()))
                        .collect::<Result<Vec<_>, _>>()?;
                    (private_names.iter().map(String::as_str).collect(), false, Some(columns))
                } else {
                    let (key, nulls) = write_key(&relation)?;
                    (key, nulls, None)
                }
            }
        };
        let (select, mutation) = write.node.joined_write_plans(&key, nulls_not_distinct, locator.is_some()).ok_or_else(sql_error::unsupported)?;
        let input = crate::QuerySource { node: &select, source: write.source, settings: write.settings };
        let inherited = !family.is_empty();
        if inherited && locator.is_none() { return Err(sql_error::unsupported()); }
        let mut children = Vec::new();
        let mut plan = Self::projected(access, input, types, key.len(), locator.map(|c| (c, inherited || partitioned)), returning, write.node.missing_merge_source(), capture, |inputs| {
            let source = crate::WriteSource { node: &mutation, ..write };
            let types = binding::state::Parameters::Prepared(inputs);
            let root = crate::prepare_write(access.resolver()?, source, types, |_, _| Ok(table))?;
            children = Self::compile_children(access, &root, family, source, types, true)?;
            Ok(root)
        })?;
        plan.children = children;
        if let Some(terms) = &mut plan.target.terms {
            if let Some(times) = &mut terms.rule_time {
                times.products.splice(..0, projections);
            }
            terms.alias = target.alias.map(|alias| std::str::from_utf8(alias.as_text()))
                .transpose()?.map(str::to_owned);
        }
        Ok(plan)
    }

    // Assignment columns determine the types of unknown parameters, strings
    // and NULLs before a standalone SELECT would default them to text.
    fn projected(
        access: &Access<'_>,
        input: crate::QuerySource<'_>,
        types: binding::state::Parameters<'_>,
        key_width: usize,
        locator: Option<(Vec<catalog_types::Column>, bool)>,
        returning: Option<crate::QuerySource<'_>>,
        missing_source: bool,
        capture: Option<&mut merge::Capture>,
        target: impl FnOnce(&[Option<sql_types::SqlType>]) -> error::Result<crate::CompiledWrite<crate::rows::BindingId>>,
    ) -> error::Result<Self> {
        let resolver = access.resolver()?;
        let purpose = || if locator.is_some() {
            crate::select::SelectPurpose::JoinedWrite(types)
        } else {
            crate::select::SelectPurpose::WriteSource(types)
        };
        let mut analyzed = crate::select::analyze_select(resolver, b"", input, purpose(), || Ok(access))?;
        // Validate the original scope first. Rebinding the pulled-up form
        // gives each occurrence its own subplan and correlation depth.
        let expanded = (capture.as_ref().is_some_and(|c| c.single) && locator.is_some()
            && returning.is_none() && !missing_source && merge::can_inline_scalar(&analyzed.query))
            .then(|| input.node.inline_source_scalar()).flatten();
        if let Some(node) = &expanded {
            let source = crate::QuerySource { node, ..input };
            if let Ok(next) = crate::select::analyze_select(resolver, b"", source,
                purpose(), || Ok(access)) {
                analyzed = next;
            }
        }
        if let Some((columns, _)) = &locator {
            for (projection, column) in analyzed.query.projection.iter_mut().zip(columns) {
                projection.sql_type = Some(column.column_type.sql_type.clone());
            }
        }
        analyzed.write_input = locator.map(|(columns, inherited)| WriteInput::Key { columns, inherited });
        let output = &mut analyzed.query.projection;
        let projected = output.iter().map(|column| match &column.expression {
            query::Expr::Null => None,
            query::Expr::Literal(lit) if lit.form == query::LiteralForm::Text => None,
            query::Expr::Parameter(query::BoundParameter::Prepare { sql_type, .. }) => sql_type.clone(),
            _ => column.sql_type.clone(),
        }).collect::<Vec<_>>();
        let mut target = target(&projected)?;
        if let ModifyTarget::View(view) = &target.table {
            if !matches!(target.kind, crate::WriteKind::Insert) {
                analyzed.write_input = Some(WriteInput::View(view.metadata.clone()));
            }
        }
        let lookup = binding::state::Binder::new(resolver, types);
        for ((column, known), assigned) in output.iter_mut().zip(&projected).zip(target.parameter_types(projected.len())) {
            if known.is_none() {
                let ty = assigned.ok_or_else(sql_error::unsupported)?;
                column.expression = binding::assignment_expression(&lookup, column.expression.clone(), ty.clone())?;
                column.sql_type = Some(ty);
            }
        }
        let returning = if let Some(query) = returning {
            Some(Returning::bind(access, query, types, &target, output, missing_source, &[])?)
        } else {
            None
        };
        if let Some(capture) = capture {
            // Heap locators and logical OLD images come from WriteInput.
            capture.fields.extend(output.iter().skip(key_width).map(|entry| entry.expression.clone()));
            if capture.pair {
                capture.arm = merge::Arm::bind(access, &analyzed.query, &target, missing_source, key_width, capture.joined.take(), &mut capture.aliases);
            }
        }
        if matches!(target.kind, crate::WriteKind::Update) && !analyzed.query.common_tables.is_empty() {
            pull_read_source(&mut analyzed.query);
        }
        let action_filter = matches!(target.kind, crate::WriteKind::Insert)
            && target.views.is_empty() && merge::inline_values(&mut analyzed.query).is_some();
        // Stable conjuncts independent of the joined row guard the whole
        // source. A false or unknown result must not open its subplans.
        let mut startup = Vec::new();
        if key_width > 0 {
            analyzed.query.filter.retain(|predicate| {
                let expr = query::Expr::Predicate(Box::new(predicate.clone()));
                if expr.depends_on_row() || expr.references_outer() || expr.uses_parameter()
                    || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable) {
                    return true;
                }
                let Ok(test) = codegen::row_expression(&expr, &[]) else { return true };
                startup.push(test);
                false
            });
        }
        let partition_probe = if key_width > 0 && matches!(target.kind, crate::WriteKind::Delete)
            && target.views.is_empty() && input.settings.joins.nested_loop {
            partition_exists::Request::choose(&analyzed.query, analyzed.range_slots(0))
        } else { None };
        let describe = input.settings.explain_write;
        let (mut source, mut origins) = super::explain::Origins::nested(resolver, analyzed, describe.is_some())?;
        if let Some(probe) = partition_probe {
            probe.apply(access, source.root_mut(), origins.as_deref_mut())?;
        }
        if let (Some(options), Some(origins)) = (describe, origins) {
            let terms = target.terms.as_mut().ok_or_else(sql_error::invalid_row)?;
            terms.source = Some(Box::new(super::WriteSourcePlan::new(origins, options, access, &startup, action_filter)?));
        }
        Ok(Self {default_input: false, replaces_delete: false, merging: false, redirect_insert: false, startup, target, conflict: None, returning, actions: Vec::new(), matched: None, pair: None, key_width, source: Some(source), children: Vec::new()})
    }

    pub(super) fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        let mut types = match &self.source {
            Some(source) => source.parameter_types(count),
            None => self.target.parameter_types(count),
        };
        if let Some(returning) = &self.returning {
            for (index, slot) in types.iter_mut().enumerate().filter(|(_, slot)| slot.is_none()) {
                *slot = match &returning.projection {
                    ReturningProjection::Row { parameters, .. } => parameters.get(&index),
                    ReturningProjection::Query(read) => read.parameter_type(index),
                }.cloned();
            }
        }
        if let Some(conflict) = &self.conflict {
            for (slot, inferred) in types.iter_mut().zip(&conflict.parameters) {
                if slot.is_none() { slot.clone_from(inferred); }
            }
        }
        for action in &self.actions {
            for (slot, inferred) in types.iter_mut().zip(action.parameter_types(count)) {
                if slot.is_none() { *slot = inferred; }
            }
        }
        types
    }

    fn route_inherited_rows(
        &self, access: &Access<'_>, parameters: &[ScalarValue], eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>, merging: bool,
    ) -> error::Result<std::collections::BTreeMap<catalog::Oid, Vec<Vec<ScalarValue>>>> {
        let source = self.source.as_ref().ok_or_else(sql_error::invalid_row)?;
        let mut routed = std::collections::BTreeMap::<catalog::Oid, Vec<Vec<ScalarValue>>>::new();
        let observation = self.target.terms.as_ref().and_then(|terms| terms.source.as_ref());
        if !self.opens_source(parameters, eval)? {
            if let Some(input) = observation { input.skipped(access, source, parameters)?; }
            return Ok(routed);
        }
        let mut seen = std::collections::HashSet::new();
        // Drain the join against its statement snapshot before
        // modifying any family member, including self joins.
        let mut execute = |context: ExecContext<'_>| source.execute(parameters, access, context, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                if let Some(input) = observation { input.admit(batch.len()); }
                for row in batch {
                    let (oid, fields) = crate::write::split_routed_input(&row)?;
                    if merging || seen.insert((oid, row_store::not_distinct_key(&fields[..self.key_width])?)) {
                        routed.entry(oid).or_default().push(fields.to_vec());
                    }
                }
            }
            Ok(())
        });
        if let Some(input) = observation {
            input.execute(access, source, parameters, control, execute)?;
        } else {
            execute(control)?;
        }
        Ok(routed)
    }

    fn execute(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        target: Target<'_>,
        input: MutationInput<'_>,
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        merge: Option<&mut MergeRows>,
        pending: &mut crate::rows::DeferredChecks,
        after: &mut AfterQueue,
    ) -> error::Result<u64> {
        let external = input.parameters;
        let terms = self.target.terms.as_deref();
        self.for_inputs(access, target, input, eval, control, merge, terms, |parameters| {
            let table = match target {
                Target::View(view) => {
                    return self.apply_view(access, writer, view, parameters, eval, control, input.batch, terms, None);
                }
                Target::Table(table) => table,
            };
            if let Some(conflict) = &self.conflict {
                let executor::plan::write::WriteOperation::Insert { rows, .. } = &self.target.operation else {
                    return Err(sql_error::unsupported());
                };
                return executor::execute_insert(rows, parameters, &mut self.target.statement_rows(writer, eval, control), table, eval, control,
                    |writer, row| conflict.apply(access, writer, table, row, external, eval, control,
                        |phase| input.demand.map(|f| f(phase, pending, after)).transpose()));
            }
            let width = self.returning.as_ref().map_or(0, |output| output.source_width);
            if width == 0 && !(self.key_width > 0 && table.is_partitioned()) {
                return self.target.execute_batch(writer, table, parameters, eval, control, input.batch);
            }
            self.target.execute_joined(writer, table, parameters, width, eval, control)
        })
    }

    fn opens_source(&self, params: &[ScalarValue], eval: scalar::EvalContext<'_>) -> error::Result<bool> {
        Ok(self.startup.is_empty() || scalar::matches_filter(
            &self.startup, &values::Row::from_values(Vec::new()), params, eval,
        )?)
    }

    /// A rule action uses the original query inputs, including joins.
    /// Keep source iteration and duplicate-target handling in one place.
    fn for_inputs(
        &self,
        access: &Access<'_>,
        target: Target<'_>,
        input: MutationInput<'_>,
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        mut merge: Option<&mut MergeRows>,
        terms: Option<&crate::write::WriteTerms>,
        mut apply: impl FnMut(&[ScalarValue]) -> error::Result<(u64, u64)>,
    ) -> error::Result<u64> {
        let parameters = input.parameters;
        if matches!(input.batch, WriteBatch::Empty) { return Ok(0); }
        if let Some(row) = input.source {
            return apply(row).map(|counts| self.target.affected(counts));
        }
        let Some(source) = &self.source else {
            return apply(parameters).map(|counts| self.target.affected(counts));
        };
        let observation = terms.and_then(|terms| terms.source.as_ref());
        if !self.opens_source(parameters, eval)? {
            if let Some(input) = observation {
                input.skipped(access, source, parameters)?;
            }
            return Ok(0);
        }
        // A join can emit the same target more than once. Finish the scan
        // before changing its inputs, including for self joins.
        let mut seen = std::collections::HashSet::new();
        let mut pending = Vec::new();
        let mut changed = 0;
        let source_oid = |row: &[ScalarValue]| {
            if self.key_width > 0 && matches!(target, Target::Table(table) if table.is_partitioned()) {
                Ok(crate::write::split_routed_input(row)?.0)
            } else {
                Ok::<_, error::Error>(target.oid())
            }
        };
        let mut read = |control: ExecContext<'_>| source.execute(parameters, access, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                if let Some(input) = observation { input.admit(batch.len()); }
                for row in batch {
                    if self.key_width > 0 {
                        if merge.is_some() || seen.insert((source_oid(&row)?, row_store::not_distinct_key(&row[..self.key_width])?)) {
                            pending.push(row);
                        }
                        continue;
                    }
                    if matches!(target, Target::View(_)) && !matches!(self.target.kind, crate::WriteKind::Insert) {
                        // Two matches with equal view attributes represent two
                        // calls. There is no physical row identity to deduplicate.
                        pending.push(row);
                        continue;
                    }
                    changed += self.target.affected(apply(&row)?);
                }
            }
            Ok(())
        });
        if let Some(input) = observation {
            input.execute(access, source, parameters, control, read)?;
        } else {
            read(control)?;
        }
        for row in pending {
            changed += MergeRows::apply(merge.as_deref_mut(), source_oid(&row)?, &row[..self.key_width], || {
                Ok(self.target.affected(apply(&row)?))
            })?;
        }
        Ok(changed)
    }
}

fn validate_assignment_sources(node: &parser::Node) -> error::Result<()> {
    use sql_error::{Diagnostic, SqlState};
    for (target, value) in node.update_assignments() {
        let Some(fields) = target.row_expression() else { continue };
        let width = if let Some(query) = value.as_query() {
            query.projections().len()
        } else if let Some(items) = value.row_expression() {
            if items.iter().any(|v| v.wildcard_path().is_some()) { continue; }
            items.len()
        } else {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression")
                .at_offset(value.span().start).into());
        };
        if fields.len() != width {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "number of columns does not match number of values").at_offset(value.span().start).into());
        }
    }
    Ok(())
}

fn duplicate_merge_target() -> error::Error {
    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::CARDINALITY_VIOLATION,
        "MERGE command cannot affect row a second time");
    report.hint = Some("Ensure that not more than one source row matches any one target row.".into());
    report.into()
}

fn write_key(table: &catalog::Relation) -> error::Result<(Vec<&str>, bool)> {
    if table.has_descendants() || table.is_partitioned() {
        return Err(sql_error::unsupported());
    }
    let leaf = table.leaf()?;
    // Nullable components identify one row only when the index enforces
    // NULLS NOT DISTINCT and the write uses the same equality semantics.
    let keys = std::iter::once((leaf.codec.primary_slots().to_vec(), false)).chain(leaf.indexes.iter()
        .filter(|index| index.unique && index.predicate.is_none())
        .filter_map(|index| Some((table.unique_key(index.tablet)?.1?, index.nulls_not_distinct))));
    for (key, nulls_not_distinct) in keys {
        let columns = key.iter().map(|&slot| &leaf.codec.columns()[slot]);
        if !key.is_empty() && columns.clone().all(|c| {
            c.visibility == catalog_types::ColumnVisibility::Visible && (nulls_not_distinct || c.not_null_for_read)
        }) {
            let names = columns.map(|c| std::str::from_utf8(&c.name).map_err(|_| sql_error::invalid_row()))
                .collect::<error::Result<_>>()?;
            return Ok((names, nulls_not_distinct));
        }
    }
    Err(sql_error::unsupported())
}

#[derive(Clone, Copy)]
enum WriteTimeout {
    Transaction,
    Statement,
    Lock,
}

impl WriteTimeout {
    fn error(self) -> error::Error {
        match self {
            Self::Transaction => TxFailure::TimedOut.into(),
            Self::Statement => executor::ReadInterruption::TimedOut.into(),
            Self::Lock => TxFailure::Conflict.into(),
        }
    }
}

struct WriteDeadlines {
    transaction: Option<Instant>,
    statement: Option<Instant>,
    lock: Option<Instant>,
}

impl WriteDeadlines {
    fn earliest(&self) -> Option<(Instant, WriteTimeout)> {
        [
            (self.transaction, WriteTimeout::Transaction),
            (self.statement, WriteTimeout::Statement),
            (self.lock, WriteTimeout::Lock),
        ]
        .into_iter()
        .filter_map(|(deadline, reason)| deadline.map(|deadline| (deadline, reason)))
        .min_by_key(|(deadline, _)| *deadline)
    }
}

// A catalog rebind may retry the statement. Charge the selected plan only
// after validating the actual output of the outer command.
pub(super) struct NamedWrite<'a> {
    pub(super) metadata: &'a super::PreparedMetadata,
    pub(super) display: &'a [ScalarValue],
    generic: bool,
    charged: std::cell::Cell<bool>,
}

impl NamedWrite<'_> {
    fn selected(&self, columns: &[crate::SelectColumn]) -> error::Result<()> {
        self.metadata.validate_result(columns)?;
        if !self.charged.replace(true) {
            self.metadata.usage.record(self.generic);
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn write(
        &mut self,
        write: crate::WriteSource<'_>,
        prepared: Option<(&super::PreparedMetadata, &[ScalarValue])>,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, super::ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<(Reply, usize)> {
        let implicit = self.autocommit() && self.active.is_none();
        let (result, labels, notices) = self.with_statement(implicit, |session, access, writer, control, pending| {
            let (result, notices) = session.execute_write(access, writer, control, pending, write, super::execution_parameters(prepared))?;
            if let Some((metadata, _)) = prepared {
                metadata.validate_result(result.returned.as_ref().map_or(&[], |(columns, _)| columns))?;
            }
            let labels = returning_labels(access, result.returned.as_ref())?;
            Ok((result, labels, notices))
        })?;
        self.publish_settings(result.settings);
        if let Some((columns, rows)) = result.returned {
            emit(&columns, rows, super::ObjectNames(Some(super::Labels::Saved(&labels))))?;
        }
        Ok((result.reply, notices))
    }

    fn write_deadlines(tx: &engine::Transaction) -> WriteDeadlines {
        WriteDeadlines {
            transaction: tx.deadline(),
            statement: tx.statement_deadline(),
            lock: None,
        }
    }

    pub(crate) fn nested_control<'a>(
        &self, tx: &engine::Transaction, probe: &'a (dyn Fn(Instant) -> bool + Sync),
    ) -> error::Result<ExecContext<'a>> {
        self.write_control(&Self::write_deadlines(tx), probe)
    }

    fn write_control<'a>(
        &self, deadlines: &WriteDeadlines, probe: &'a (dyn Fn(Instant) -> bool + Sync),
    ) -> error::Result<ExecContext<'a>> {
        Ok(match self.check_write(deadlines)? {
            Some((deadline, WriteTimeout::Transaction)) => ExecContext::transaction_deadline(deadline, None),
            Some((deadline, _)) => ExecContext::new(deadline, None),
            None => ExecContext::default(),
        }.with_cancellation_probe(probe).with_sort_target(self.sort_target()))
    }

    pub(super) fn nested_write(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        params: (binding::state::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<(u64, Option<super::QueryRows>)> {
        let (result, _) = self.execute_write(access, writer, control, pending, write, params)?;
        let WriteResult { reply: Reply::Command(_, Some(changed)), settings: None, returned } = result else {
            return Err(sql_error::unsupported());
        };
        Ok((changed, returned))
    }

    pub(super) fn statement_writer<'a>(
        &'a self,
        access: &'a Access<'_>,
        notice: &'a dyn Fn(String),
        can_rebind: bool,
    ) -> error::Result<Writer<'a>> {
        let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
        let statement = access.statement.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        Ok(Writer {
            can_rebind,
            nested_command: self.nested_command.get(),
            with_start: None,
            details: Default::default(),
            session: self,
            trigger_checks: Default::default(),
            date_style: sql_types::postgres::DateStyle::parse(self.date_style()),
            sequences: &self.sequences,
            notice,
            references: Default::default(),
            update_rule: None,
            statement_filter: None,
            suppress: Vec::new(),
            after_rows: Vec::new(),
            merge: false,
            returned: None,
            return_old_xmin: false,
            return_xids: false,
            return_images: false,
            transitions: Default::default(),
            statement,
            rows: row_store::RowWriter::new(engine.statement_writes(tx, statement))
                .as_role(self.execution_settings().current_user()),
            engine,
            tx,
            snapshot: &access.snapshot,
            resolver: access.resolver()?,
            authorized_functions: Default::default(),
        })
    }

    fn execute_write(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        params: (binding::state::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<(WriteResult, usize)> {
        let mut after = AfterQueue::default();
        if write.settings.explain_write.is_some_and(|o| o.analyze) {
            return self.analyze_write(access, writer, control, pending, write, params, None);
        }
        let result = self.execute_mutation(access, writer, control, pending, &mut after, write, params, RuleScope::Statement)?;
        // COPY streams RETURNING rows between the two sets of trigger notices.
        let notices = self.notices.borrow().len();
        after.finish(access, writer, pending)?;
        Ok((result, notices))
    }

    fn run_merge_read(
        &self, access: &Access<'_>, control: ExecContext<'_>,
        plan: &super::ReadPlan, parameters: &[ScalarValue],
    ) -> error::Result<WriteResult> {
        let functions = super::functions::Calls::new(self, access);
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                while batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())?.is_some() {}
                Ok(())
            })
        })?;
        Ok(WriteResult { reply: Reply::Command("MERGE", Some(0)), returned: None, settings: functions.changes() })
    }

    fn analyze_write(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, write: crate::WriteSource<'_>,
        (types, parameters): (binding::state::Parameters<'_>, &[ScalarValue]),
        named: Option<&NamedWrite<'_>>,
    ) -> error::Result<(WriteResult, usize)> {
        let options = write.settings.explain_write.ok_or_else(sql_error::invalid_row)?;
        let materialized = write.node.requires_cte_materialization();
        let mut after = AfterQueue::default();
        if materialized && commands::has_commands(write.into()) {
            let (commands::Output::Write(mut result), Some(mut group)) = self.command_group(
                access, writer, control, pending, &mut after, write.into(), (types, parameters), named,
            )? else {
                return Err(sql_error::invalid_row());
            };
            let notices = self.notices.borrow().len();
            let execution = Summary::start(&group.summary);
            after.finish(access, writer, pending)?;
            Summary::executed(&mut group.summary, execution);
            result.returned = Some(group.plan.rows(options.json, group.reads, group.summary.as_ref())?);
            return Ok((result, notices));
        }
        if !materialized {
            if let Some(node) = write.node.merge_read() {
                let query = crate::QuerySource { node, source: write.source, settings: write.settings };
                let result = self.execute_merge_source(access, control, query, (types, parameters), named)?;
                return Ok((result, self.notices.borrow().len()));
            }
        }
        let display = named.map_or(&[][..], |n| n.display);
        let mut run = super::explain::Analysis::new(self, control, pending, parameters, options);
        let body;
        let common;
        let scope_access;
        let statement_access = access;
        let (access, write, scope, definitions) = if materialized {
            let definitions;
            (common, definitions) = super::explain::definitions(access, write.into(), types, options.verbose,
                display, Some(&mut run), Some(cte::Writes { writer, after: &mut after }))?;
            body = write.node.without_with_clause();
            scope_access = access.with_common(&common);
            (&scope_access, crate::WriteSource { node: &body, ..write }, RuleScope::Statement.with_clause(), definitions)
        } else {
            (access, write, RuleScope::Statement, Vec::new())
        };
        let planning = Summary::start(&run.summary);
        let mut plan = self.bind_mutation(access, writer, write, types, scope, &[])?;
        if let Some(named) = named {
            named.selected(plan.columns())?;
        }
        let parameters = crate::relation_names::bind(access, types, parameters)?;
        Summary::planned(&mut run.summary, planning);
        let (mut result, action) = self.run_action(access, writer, control, run.pending, &mut after,
            write, &mut plan, &parameters, display, run.reads, run.summary.as_mut())?;
        let notices = self.notices.borrow().len();
        let execution = Summary::start(&run.summary);
        after.finish(statement_access, writer, run.pending)?;
        Summary::executed(&mut run.summary, execution);
        result.returned = Some(action.plans(definitions).rows(options.json, run.summary.as_ref())?);
        Ok((result, notices))
    }

    fn execute_merge_source(
        &self, access: &Access<'_>, control: ExecContext<'_>, query: crate::QuerySource<'_>,
        (types, parameters): (binding::state::Parameters<'_>, &[ScalarValue]),
        named: Option<&NamedWrite<'_>>,
    ) -> error::Result<WriteResult> {
        let options = query.settings.explain_write;
        let mut summary = options.filter(|o| o.summary).map(|_| Summary::default());
        let planning = Summary::start(&summary);
        let display = named.map_or(&[][..], |n| n.display);
        let resolver = access.resolver()?;
        let bound = crate::select::analyze_select(resolver, b"", query,
            crate::select::SelectPurpose::Execute(types), || Ok(access))?;
        if let Some(mut pair) = PairJoin::read_only(access, &bound.query) {
            if let Some(named) = named { named.selected(&[])?; }
            let functions = super::functions::Calls::new(self, access);
            let parameters = crate::relation_names::bind(access, types, parameters)?;
            let measure = options.filter(|o| o.analyze);
            let start = measure.is_some_and(|o| o.buffers).then(engine::thread_block_reads);
            if let Some(options) = measure { pair.observe(options.timing); }
            Summary::planned(&mut summary, planning);
            let timing = measure.is_some_and(|o| o.timing);
            let execution = (timing || summary.is_some()).then(Instant::now);
            functions.evaluate(|eval| pair.candidates(access, control, &parameters, eval))?;
            let elapsed = Summary::action(summary.as_mut(), execution, timing);
            let returned = measure.map(|options| {
                let reads = start.map(|n| engine::thread_block_reads().wrapping_sub(n));
                super::explain::mutation::Modification::merge(access, &pair, &[], options.verbose, display, reads)?
                    .completed(elapsed).plans(Vec::new()).rows(options.json, summary.as_ref())
            }).transpose()?;
            return Ok(WriteResult { reply: Reply::Command("MERGE", Some(0)), returned, settings: functions.changes() });
        }
        if let Some(options) = options.filter(|o| o.analyze) {
            let (action, read, origins) = super::explain::mutation::Modification::read_merge(
                access, bound, options.verbose,
            )?;
            let mut source = origins.bound(access, &read, options.verbose, display).ok_or_else(sql_error::unsupported)?;
            if let Some(named) = named { named.selected(&[])?; }
            let metrics = executor::PlanMetrics::with_timing(options.timing);
            Summary::planned(&mut summary, planning);
            let execution = (options.timing || summary.is_some()).then(Instant::now);
            let start = options.buffers.then(engine::thread_block_reads);
            let mut result = self.run_merge_read(access, control.with_metrics(&metrics), &read, parameters)?;
            let reads = start.map(|n| engine::thread_block_reads().wrapping_sub(n));
            let elapsed = Summary::action(summary.as_mut(), execution, options.timing);
            source.attach(&metrics);
            let skipped = metrics.get(read.root()).map(|stats| stats.rows);
            let action = action.read_result(source.finish(), Some((skipped, reads)));
            result.returned = Some(action.completed(elapsed).plans(Vec::new()).rows(options.json, summary.as_ref())?);
            return Ok(result);
        }
        self.run_merge_read(access, control, &bound.plan(resolver)?, parameters)
    }

    fn execute_mutation(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue,
        write: crate::WriteSource<'_>,
        (types, parameters): (binding::state::Parameters<'_>, &[ScalarValue]),
        scope: RuleScope,
    ) -> error::Result<WriteResult> {
        if let Some(node) = write.node.merge_read() {
            let query = crate::QuerySource { node, source: write.source, settings: write.settings };
            return self.execute_merge_source(access, control, query, (types, parameters), None);
        }
        if write.node.requires_cte_materialization() {
            let params = (types, parameters);
            if commands::has_commands(write.into()) {
                let (result, _) = self.command_group(access, writer, control, pending, after, write.into(), params, None)?;
                let commands::Output::Write(result) = result else { return Err(sql_error::invalid_row()) };
                return Ok(result);
            }
            let common = self.execute_definitions(access, writer, control, pending, after, write.into(), params)?;
            let body = write.node.without_with_clause();
            return self.execute_mutation(&access.with_common(&common), writer, control, pending, after,
                crate::WriteSource { node: &body, ..write }, params, scope.with_clause());
        }
        let mut plan = self.bind_mutation(access, writer, write, types, scope, &[])?;
        let parameters = crate::relation_names::bind(access, types, parameters)?;
        self.run_mutation(access, writer, control, pending, after, &mut plan,
            MutationInput { parameters: &parameters, ..Default::default() })
    }

    pub(super) fn explain_named_write(
        &mut self, mut write: crate::WriteSource<'_>, metadata: &super::PreparedMetadata,
        values: &[ScalarValue], options: parser::query::PgExplainOptions,
    ) -> error::Result<super::QueryRows> {
        if !options.analyze && options.timing {
            return Err(sql_error::unsupported());
        }
        write.settings.explain_write = Some(options);
        let types = binding::state::Parameters::Prepared(&metadata.parameters);
        let generic = values.is_empty() || self.force_generic_plan();
        let display = if generic { &[][..] } else { values };
        let named = NamedWrite { metadata, display, generic, charged: Default::default() };
        if !options.analyze {
            return self.with_read_access(
                |access, _| super::explain::mutation::describe(access, write, types, options, Some(&named)),
                |_, _, rows| {
                    metadata.usage.record(generic);
                    Ok(rows)
                },
            );
        }
        self.mode_fixed = true;
        let implicit = self.autocommit() && self.active.is_none();
        let result = self.with_statement(implicit, |session, access, writer, control, pending| {
            let (result, _) = session.analyze_write(access, writer, control, pending, write, (types, values), Some(&named))?;
            Ok(result)
        })?;
        self.publish_settings(result.settings);
        result.returned.ok_or_else(sql_error::invalid_row)
    }

    // A CTE needs the real RETURNING rows and the action description at the
    // same time. Only the outermost statement replaces its rows with EXPLAIN.
    fn run_action(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue,
        write: crate::WriteSource<'_>, plan: &mut WritePlan,
        parameters: &[ScalarValue], display: &[ScalarValue], prior_reads: u64,
        summary: Option<&mut Summary>,
    ) -> error::Result<(WriteResult, super::explain::mutation::Modification)> {
        use super::explain::mutation::Modification;
        let options = write.settings.explain_write.ok_or_else(sql_error::invalid_row)?;
        let action = if let Some(pair) = &mut plan.pair {
            pair.observe(options.timing);
            None
        } else {
            Some(Modification::direct(access, plan, options.verbose, display)?)
        };
        let start = options.buffers.then(engine::thread_block_reads);
        let execution = (options.timing || summary.is_some()).then(Instant::now);
        let result = self.run_mutation(access, writer, control, pending, after, plan,
            MutationInput { parameters, ..Default::default() })?;
        let elapsed = Summary::action(summary, execution, options.timing);
        let reads = start.map(|n| prior_reads + engine::thread_block_reads().wrapping_sub(n));
        let action = if let Some(action) = action {
            let returned = result.returned.as_ref().map_or(0, |(_, rows)| rows.len());
            action.measured(access, plan, options.verbose, display, returned, reads)?
        } else {
            let pair = plan.pair.as_deref().ok_or_else(sql_error::invalid_row)?;
            Modification::merge(access, pair, plan.output(), options.verbose, display, reads)?
        };
        Ok((result, action.completed(elapsed)))
    }

    fn bind_mutation(
        &self, access: &Access<'_>, writer: &Writer<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        scope: RuleScope, ranges: &[String],
    ) -> error::Result<WritePlan> {
        let plan = WritePlan::compile_scoped(access, write, types, ranges);
        // Binding can wait on a DDL lock. Recheck the snapshot before running any functions.
        if writer.can_rebind && access.needs_rebind(&plan)? {
            return Err(TxFailure::StaleWrite.into());
        }
        let plan = plan?.resolve_rules(access, write, types, scope)?;
        if writer.tx.is_read_only() {
            let relation = match &plan.target.table {
                ModifyTarget::Table(id) => Some(access.resolve(id)?),
                ModifyTarget::View(_) => None,
            };
            let Some(target) = relation.filter(|table| table.is_temporary()
                && table.leaves().iter().all(|leaf| leaf.is_temporary())) else {
                return Err(crate::diagnostic::read_only(match plan.target.kind {
                    crate::WriteKind::Insert => "INSERT",
                    crate::WriteKind::Delete => "DELETE",
                    crate::WriteKind::Update => "UPDATE",
                }));
            };
            for table in target.leaves() {
                let leaf = table.leaf()?;
                writer.statement.register_temporary(std::iter::once(leaf.base.tablet)
                    .chain(leaf.indexes.iter().map(|index| index.tablet)));
            }
        }
        Ok(plan)
    }

    fn run_mutation(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue, plan: &mut WritePlan,
        input: MutationInput<'_>,
    ) -> error::Result<WriteResult> {
        let merging = plan.merging;
        let relation = match &plan.target.table {
            ModifyTarget::Table(id) => Some(access.resolve(id)?),
            ModifyTarget::View(_) => None,
        };
        let target = plan.target.table.destination(relation.as_ref())?;
        let source_oid = target.oid();
        let _active = self.use_relation(source_oid);
        let mut statement = None;
        if let Target::Table(table) = target {
            if table.has_rules {
                let event = plan.event();
                statement = if let Some(terms) = plan.target.terms.as_mut() {
                    terms.statement.as_mut().and_then(|s| s.rule.take())
                } else {
                    access.resolver()?.statement_rule(table.oid(), event)?
                };
                if let Some(rule) = &statement {
                    if self.rewriting.borrow().contains(&(table.oid(), event)) {
                        return Err(products::recursion(&table.name));
                    }
                    plan.validate_statement_rule(rule)?;
                    if let [catalog::StatementAction::InsertDefaults { definitions, target, output }] = rule.actions.as_slice() {
                        let sql = access.resolver()?.rule_defaults_sql(definitions, *target, *output)?;
                        return self.default_rule_action(writer, control, pending, source_oid, &sql, plan);
                    }
                    // An independent UPDATE joins the source qualification.
                    // Zero source rows suppress it; multiple matches must
                    // still modify each destination tuple only once.
                    if products::reads_input(rule) {
                        let filter = match plan.target.terms.as_mut().and_then(|terms| terms.statement.as_mut()) {
                            Some(trace) => trace.filter.take().ok_or_else(sql_error::invalid_row)?,
                            None => products::bind_filter(access, table, rule)?,
                        };
                        writer.statement_filter = Some(filter);
                    } else {
                        self.run_statement_actions(access, writer, control, pending, table.oid(), rule, 1, plan.statement_products())?;
                        if rule.instead {
                            let tag = match plan.target.kind {
                                crate::WriteKind::Insert => "INSERT",
                                crate::WriteKind::Update => "UPDATE",
                                crate::WriteKind::Delete => "DELETE",
                            };
                            return Ok(WriteResult { reply: Reply::Command(tag, Some(0)), returned: None, settings: None });
                        }
                        statement = None;
                    }
                }
            }
        }
        writer.transitions = Default::default();
        let insert = matches!(plan.target.kind, crate::WriteKind::Insert);
        let mut rules = if let Target::Table(table) = target {
            let action = plan.target.terms.as_mut().and_then(|t| t.rules.take()).map(|a| *a);
            self.prepare_row_actions(access, writer, table, plan.event(), plan.returning.is_some(), action)?
        } else {
            Vec::new()
        };
        rules.extend(std::mem::take(&mut plan.target.update_actions).into_iter().map(|action| crate::rows::RowAction {
            target: action.target.clone(), input: crate::rows::RowInput::Projection(action),
        }));
        if plan.redirect_insert {
            let count = plan.run_rules(access, writer, target, control, pending, input, &mut rules)?;
            return Ok(WriteResult { reply: Reply::Command("INSERT", Some(count)), returned: None, settings: None });
        }
        if !insert && !rules.is_empty() {
            plan.run_rules(access, writer, target, control, pending, input, &mut rules)?;
        }
        let original = plan.target.terms.as_ref().and_then(|t| t.rule_time.as_ref()).map(|_| Instant::now());
        let replaced = statement.as_ref().is_some_and(|rule| rule.instead && rule.condition.is_none());
        let joined = match target {
            Target::View(view) => view.join.as_ref().and_then(|join| join.action.as_ref().map(|action| {
                let updated: Vec<u64> = action.assignments.iter().map(|(i, _)| join.left.codec().columns()[*i].id).collect();
                (join.left.clone(), updated)
            })),
            Target::Table(_) => None,
        };
        let events = if let Some((table, updated)) = &joined {
            writer.prepare_references(self.instance.catalog()?, table)?;
            writer.transitions.bind(table, table, catalog::TriggerEvent::Update)?;
            StatementEvents::update_columns(updated.clone())
        } else {
            match (&writer.update_rule, plan.event()) {
                (Some(rule), catalog::TriggerEvent::Delete) => StatementEvents::rule_update(target, rule),
                _ => plan.events(target),
            }
        };
        if !replaced {
            after.begin(writer, joined.as_ref().map_or(target, |(table, _)| Target::Table(table)), &events, pending)?;
        }
        writer.merge = merging;
        let mut result = if merging {
            self.execute_merge(access, writer, control, pending, after, plan, relation.as_ref(), input, &events)?
        } else {
            self.execute_action(access, writer, control, pending, after, plan, relation.as_ref(), input, ActionRows::Write)?
        };
        if !replaced {
            let target = plan.target.table.destination(relation.as_ref())?;
            if joined.is_some() { after.collect(writer, pending); }
            after.submit(writer, joined.as_ref().map_or(target, |(table, _)| Target::Table(table)), &events, pending)?;
        }
        if let (Some(start), Some(times)) = (original, plan.target.terms.as_mut().and_then(|t| t.rule_time.as_mut())) {
            times.execution = Some(start.elapsed());
        }
        if insert && (!rules.is_empty() || !plan.target.also.is_empty()) {
            // Each product query owns its statement triggers. INSERT's
            // original query runs first; UPDATE and DELETE run last.
            std::mem::take(after).finish(access, writer, pending)?;
            plan.run_rules(access, writer, plan.target.table.destination(relation.as_ref())?, control, pending, input, &mut rules)?;
        }
        if let Some(rule) = statement {
            let matches = writer.statement_filter.take().map_or(1, |filter| filter.matched);
            if let Some(trace) = plan.statement_products() {
                trace.matched.set(matches as u64);
            }
            std::mem::take(after).finish(access, writer, pending)?;
            let count = if let [catalog::StatementAction::SelectColumn(id, num, label)] = rule.actions.as_slice() {
                result.returned = Some(self.rule_select(access, writer, control, *id, *num, label, matches, plan.statement_products())?);
                0
            } else {
                self.run_statement_actions(access, writer, control, pending, source_oid, &rule, matches, plan.statement_products())?
            };
            if replaced && insert { result.reply = Reply::Command("INSERT", Some(count)); }
        }
        if plan.replaces_delete { result.reply = Reply::Command("DELETE", Some(0)); }
        Ok(result)
    }

    /// CHECK subqueries use the statement snapshot and the caller's
    /// privileges. Only the candidate row is supplied by the writer.
    pub(crate) fn policy_check(
        &self, writer: &Writer<'_>, target: &catalog::Relation, row: &[ScalarValue], definition: &str,
    ) -> error::Result<bool> {
        let access = self.access_for(Some(writer.tx), Some(writer.statement))?;
        let resolver = access.resolver()?;
        let (query, args) = resolver.policy_predicate(target, row, definition)?;
        let plan = crate::select::plan_policy(resolver, &access, query)?;
        let probe = self.cancellation_probe();
        let functions = super::functions::Calls::new(self, &access);
        let mut allowed = false;
        functions.evaluate(|eval| plan.execute(&args, &access, self.read_control(&probe), eval, |mut batches| {
            allowed = batches.next_batch(std::num::NonZeroUsize::MIN)?.is_some();
            Ok(())
        }))?;
        Ok(allowed)
    }

    fn execute_action(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue, plan: &mut WritePlan, relation: Option<&catalog::Relation>, input: MutationInput<'_>,
        rows: ActionRows<'_>,
    ) -> error::Result<WriteResult> {
        let parameters = input.parameters;
        let checks = std::cell::RefCell::new(crate::rows::DeferredChecks::default());
        let functions = super::functions::Calls::new(self, access).with_checks(&checks);
        if let Some(filters) = plan.target.terms.as_ref().and_then(|t| t.view_filters.as_ref()) {
            functions.observe_views(filters);
        }
        writer.returned = plan.returning.as_ref().map(|_| Vec::new());
        writer.return_images = plan.returning.as_ref().is_some_and(|output| !output.versions.is_empty() || plan.target.rule_image.is_some());
        writer.return_xids = plan.returning.as_ref().is_some_and(|r| r.needs_xmin || r.needs_xmax);
        writer.return_old_xmin = plan.returning.as_ref().is_some_and(|output| output.needs_xmin);
        let destination = plan.target.table.destination(relation)?;
        let width = destination.columns().len();
        writer.details = plan.target.details.clone();
        let event = plan.event();
        let tag = match plan.target.kind {
            crate::WriteKind::Insert => "INSERT",
            crate::WriteKind::Delete => "DELETE",
            crate::WriteKind::Update => "UPDATE",
        };
        let mut changed = 0;
        if let ActionRows::Matched(rows, modified) = rows {
            changed = functions.evaluate(|eval| {
                rows.iter().try_fold(0, |count, row| {
                    control.check()?;
                    let key = &row.fields[..plan.key_width];
                    let oid = match destination {
                        Target::Table(table) if plan.key_width > 0 && table.is_partitioned() =>
                            crate::write::split_routed_input(&row.fields)?.0,
                        _ => destination.oid(),
                    };
                    let changed = MergeRows::apply(Some(modified), oid, key, || {
                        let input = MutationInput { source: Some(&row.fields), ..input };
                        plan.execute(access, writer, destination, input, eval, control, None, pending, after).map_err(|err| {
                            match destination {
                                Target::Table(table) => crate::diagnostic::with_assignment_target(err, table),
                                Target::View(_) => err,
                            }
                        })
                    })?;
                    Ok(count + changed)
                })
            })?;
        } else if let Target::Table(table) = destination {
            let mut merge = if let ActionRows::Scan(seen) = rows { Some(seen) } else { None };
            let catalog = self.instance.catalog()?;
            let mut routed = std::collections::BTreeMap::<catalog::Oid, Vec<Vec<ScalarValue>>>::new();
            let inherited_join = !plan.children.is_empty() && plan.source.is_some();
            for (index, target) in std::iter::once(&plan.target).chain(&plan.children).enumerate() {
                let child;
                let relation = if index == 0 {
                    table
                } else {
                    child = access.resolve(target.table.stored()?)?;
                    &child
                };
                let _active_child = (index != 0).then(|| self.use_relation(relation.oid()));
                let first = writer.returned.as_ref().map_or(0, Vec::len);
                writer.transitions.bind(table, relation, event)?;
                if plan.conflict.as_ref().is_some_and(|c| c.update.is_some() && c.select_lock.is_none()) {
                    writer.transitions.bind(table, relation, catalog::TriggerEvent::Update)?;
                }
                writer.prepare_references(catalog, relation)?;
                changed += functions.evaluate(|eval| {
                    let result = if inherited_join {
                        if index == 0 {
                            routed = plan.route_inherited_rows(access, parameters, eval, control, merge.is_some())?;
                        }
                        let mut count = 0;
                        let captured = plan.returning.as_ref().map_or(0, |output| output.source_width);
                        for row in routed.remove(&relation.oid()).unwrap_or_default() {
                            count += MergeRows::apply(merge.as_deref_mut(), relation.oid(), &row[..plan.key_width], || {
                                Ok(target.affected(target.execute_joined(writer, relation, &row, captured, eval, control)?))
                            })?;
                        }
                        Ok(count)
                    } else if index == 0 {
                        plan.execute(access, writer, destination, input, eval, control, merge.as_deref_mut(), pending, after)
                    } else {
                        target.execute(writer, relation, parameters, eval, control)
                            .map(|counts| target.affected(counts))
                    };
                    result.map_err(|error| crate::diagnostic::with_assignment_target(error, relation))
                })?;
                if index != 0 {
                    writer.project_inherited_images(table, relation, first)?;
                }
                after.collect(writer, pending);
            }
            if !routed.is_empty() { return Err(TxFailure::StaleSchema.into()); }
        } else {
            changed = functions.evaluate(|eval| plan.execute(access, writer, destination, input, eval, control, None, pending, after))?;
            pending.append(std::mem::take(&mut writer.trigger_checks));
        }
        let returned = if let Some(output) = plan.returning.as_mut() {
            let images = writer.returned.take().ok_or_else(sql_error::invalid_row)?;
            let project = |image: crate::rows::write::ReturnedRow, system: bool| -> error::Result<values::Row> {
                control.check()?;
                let crate::rows::write::ReturnedRow { row: image, event: action, old_heap, old_xmin, table: leaf, old_table } = image;
                let insert = matches!(plan.target.kind, crate::WriteKind::Insert);
                let mut values = image.into_values();
                if plan.target.rule_image.is_some() {
                    // RETURNING OLD/NEW on a rule projects the original update
                    // over OLD. Keep captured join columns after the images.
                    for i in 0..width {
                        values[i] = values[width + i].clone();
                        values[2 * width + i] = values[i].clone();
                    }
                    if output.versions.is_empty() {
                        values.drain(width..3 * width);
                    }
                }
                let xmin = if output.needs_xmin {
                    let xid = match action {
                        catalog::TriggerEvent::Delete => old_xmin.ok_or_else(sql_error::invalid_row)?,
                        _ => writer.tx.exposed_id() as u32,
                    };
                    ScalarValue::bigint(i64::from(xid))
                } else {
                    ScalarValue::NULL
                };
                let xmax = match action {
                    catalog::TriggerEvent::Delete => writer.tx.exposed_id() as u32,
                    catalog::TriggerEvent::Update if insert => writer.tx.id() as u32,
                    _ => 0,
                };
                let xmax = ScalarValue::bigint(i64::from(xmax));
                if system {
                    let Target::Table(table) = destination else { return Err(sql_error::unsupported()) };
                    let mut combined = Vec::new();
                    let append = |combined: &mut Vec<ScalarValue>, offset: usize, relation: catalog::Oid, present: bool| -> error::Result<()> {
                        if !present {
                            // An absent version has the exact same slot layout
                            // as the target including the system attributes.
                            let extra = 3 * usize::from(table.is_temporary() && crate::rows::has_heap_locator(table));
                            combined.resize(combined.len() + width + 3 + extra, ScalarValue::NULL);
                            return Ok(());
                        }
                        let mut row = values.get(offset..offset + width).ok_or_else(sql_error::invalid_row)?.to_vec();
                        row.push(ScalarValue::bigint(relation.into()));
                        row.push(xmin.clone());
                        if table.is_temporary() && crate::rows::has_heap_locator(table) {
                            let (tid, word) = match old_heap {
                                Some(previous) if offset == width => previous,
                                _ => crate::rows::command_word(access.commands, table, &row)?,
                            };
                            row.push(ScalarValue::bigint(tid));
                            row.extend([ScalarValue::bigint(word.into()), ScalarValue::bigint(word.into())]);
                        }
                        row.push(xmax.clone());
                        combined.extend(row);
                        Ok(())
                    };
                    append(&mut combined, 0, leaf, true)?;
                    if let Some(layout) = &output.query_source {
                        let first = values.len().checked_sub(output.source_width).ok_or_else(sql_error::invalid_row)?;
                        for slot in layout {
                            combined.push(match slot {
                                Some(i) => values.get(first + i).ok_or_else(sql_error::invalid_row)?.clone(),
                                None => ScalarValue::NULL,
                            });
                        }
                    }
                    for version in &output.versions {
                        match version {
                            RowVersion::Old => append(&mut combined, width, old_table, action != catalog::TriggerEvent::Insert)?,
                            RowVersion::New => append(&mut combined, 2 * width, leaf, action != catalog::TriggerEvent::Delete)?,
                        }
                    }
                    values = combined;
                } else {
                    values.insert(width, xmax);
                    // Joined writes append captured source columns after the target.
                    let slot = width + 1;
                    values.insert(slot, xmin);
                    values.insert(slot + 1, ScalarValue::bigint(leaf.into()));
                    let mut image_start = slot + 2;
                    if output.needs_tid {
                        let Target::Table(table) = destination else { return Err(sql_error::unsupported()) };
                        let (tid, _) = crate::rows::command_word(access.commands, table, &values)?;
                        let current = ScalarValue::bigint(tid);
                        let old = match action {
                            catalog::TriggerEvent::Insert => ScalarValue::NULL,
                            catalog::TriggerEvent::Update => ScalarValue::bigint(old_heap.ok_or_else(sql_error::invalid_row)?.0),
                            _ => current.clone(),
                        };
                        let new = if action == catalog::TriggerEvent::Delete { ScalarValue::NULL } else { current.clone() };
                        values.splice(image_start..image_start, [current, old, new]);
                        image_start += 3;
                    }
                    if !output.versions.is_empty() {
                        let versions = image_start + width * 2;
                        values.splice(versions..versions, [
                            ScalarValue::bigint(old_table.into()),
                            ScalarValue::bigint(leaf.into()),
                        ]);
                        let flags = versions + 2;
                        let present = |yes| if yes { ScalarValue::integer(1) } else { ScalarValue::NULL };
                        values.insert(flags, present(!matches!(action, catalog::TriggerEvent::Insert)));
                        values.insert(flags + 1, present(!matches!(action, catalog::TriggerEvent::Delete)));
                    }
                }
                Ok(values::Row::from_values(values))
            };
            let rows = match &mut output.projection {
                ReturningProjection::Row { expressions, .. } => functions.evaluate(|eval| {
                    images.into_iter().map(|image| {
                        let image = project(image, false)?;
                        expressions.iter().map(|expr| {
                            Ok(expr.evaluate_row_with_parameters(&image, parameters, eval)?)
                        }).collect::<error::Result<Vec<_>>>()
                    }).collect::<error::Result<Vec<_>>>()
                })?,
                ReturningProjection::Query(read) => {
                    let input = read.returning_input(output.versions.len() + usize::from(output.query_source.is_some()))?;
                    input.clear();
                    for image in images {
                        input.push(project(image, true)?.into_values());
                    }
                    let mut rows = Vec::new();
                    let mut retained = 0;
                    let mut execute = |context: ExecContext<'_>| functions.evaluate(|eval| {
                        read.execute(parameters, access, context, eval, |mut batches| {
                            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                                control.account_rows(&mut retained, &batch)?;
                                rows.extend(batch);
                            }
                            Ok(())
                        })
                    });
                    if let Some(observation) = &output.observation {
                        observation.execute(access, read, parameters, control, execute)?;
                    } else {
                        execute(control)?;
                    }
                    rows
                }
            };
            // An INSTEAD action can emit rows for a different command.
            // Its UPDATE tuples do not count as deleted rows.
            if writer.update_rule.is_none() {
                changed = rows.len() as u64;
            }
            Some((output.columns.clone(), rows))
        } else { None };
        let settings = functions.changes();
        pending.append(checks.into_inner());
        Ok(WriteResult { reply: Reply::Command(tag, Some(changed)), settings, returned })
    }

    pub(super) fn with_statement<T>(
        &mut self,
        implicit: bool,
        mut operation: impl FnMut(&Session, &Access<'_>, &mut Writer<'_>, ExecContext<'_>, &mut crate::rows::DeferredChecks) -> error::Result<T>,
    ) -> error::Result<T> {
        use engine::{transaction_failure, RowConflict};
        use error::transaction::Failure::{Deadlock, StaleSchema, StaleWrite, TimedOut};
        let txn = match self.active.take() {
            Some(txn) => txn,
            None => self.begin_transaction(!implicit)?,
        };
        self.commands.get_mut().begin(txn.id())?;
        let instance = self.instance.clone();
        let engine = instance.engine();
        let can_rebind = super::can_rebind_statement(txn.isolation(), implicit);
        let mut deadlines = Self::write_deadlines(&txn);
        let probe = self.cancellation_probe();
        let lock_timeout = self.timeout(Key::TransactionLockTimeout);
        let mut finish_failed = false;
        let mut successful_settings = None;
        let result = (|| loop {
            let control = self.write_control(&deadlines, &probe)?;
            let statement = engine.begin_statement(&txn)?;
            let mut pending = crate::rows::DeferredChecks::default();
            let changes = std::cell::RefCell::default();
            let mut read_version = None;
            let command_mark = self.commands.borrow().mark();
            let attempt = self.activity.constraints.attempt(|| {
                let mut access = self.access_for(Some(&txn), Some(&statement))?;
                read_version = Some(access.snapshot.version());
                access.statement_settings = Some(&changes);
                let notice = |message| self.function_notice(message);
                let mut writer = self.statement_writer(&access, &notice, can_rebind)?;
                let result = operation(self, &access, &mut writer, control, &mut pending)?;
                // Cancellation during the last row or trigger must precede
                // end_statement, while all of its writes can still roll back.
                control.check()?;
                Ok::<_, error::Error>(result)
            });
            if attempt.is_err() {
                self.commands.get_mut().restore(command_mark);
            }
            if let Err(error) = engine.end_statement(&txn, &statement, attempt.is_err()) {
                finish_failed = true;
                return match attempt {
                    Err(ref error)
                        if matches!(transaction_failure(error), Some(Deadlock | TimedOut)) =>
                    {
                        attempt
                    }
                    _ if deadlines
                        .transaction
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(WriteTimeout::Transaction.error())
                    }
                    _ => Err(error.into()),
                };
            }
            drop(statement);
            if attempt.is_ok() {
                successful_settings = changes.into_inner();
                self.deferred.finish_command(pending, &self.activity.constraints);
            }
            match attempt {
                Err(ref error) if error.is::<RowConflict>() => {
                    if let Some(RowConflict(Some(release))) = error.downcast_ref() {
                        if deadlines.lock.is_none() {
                            deadlines.lock =
                                lock_timeout.and_then(|limit| Instant::now().checked_add(limit));
                        }
                        // The watch owns no statement boundary. Wait with only the
                        // enclosing transaction and release it before the next attempt.
                        loop {
                            // The condition variable wakes on lock release. Only
                            // client disconnects and shutdown need periodic checks.
                            let check_client = Duration::from_millis(50);
                            let wait = self.check_write(&deadlines)?.map_or(
                                check_client,
                                |(deadline, _)| {
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .min(check_client)
                                },
                            );
                            if release.wait(wait) {
                                break;
                            }
                        }
                    }
                }
                Err(ref error)
                    if transaction_failure(error) == Some(StaleWrite)
                        && can_rebind
                        && self.can_refresh_snapshot(read_version)? => {}
                Err(ref error)
                    if implicit && can_rebind
                        && transaction_failure(error) == Some(StaleSchema)
                        && self.can_refresh_snapshot(read_version)? => {}
                Err(ref error)
                    if matches!(
                        error.downcast_ref::<executor::ReadInterruption>(),
                        Some(
                            executor::ReadInterruption::TimedOut
                                | executor::ReadInterruption::TransactionTimedOut
                        )
                    ) =>
                {
                    self.check_write(&deadlines)?;
                    return Err(executor::ReadInterruption::TimedOut.into());
                }
                result => return result,
            }
            if implicit && can_rebind {
                engine.refresh_retry_snapshot(&txn)?;
            }
        })();

        if implicit && result.is_ok() {
            let ready = self.deferred.validate(self, &instance, &txn, self.search_path());
            self.deferred = Default::default();
            self.activity.constraints = Default::default();
            let keep = match ready.and_then(|actions| self.apply_on_commit(&txn, &actions)) {
                Ok(keep) => keep,
                Err(error) => {
                    self.commands.get_mut().finish(false);
                    let _ = engine.abort(&txn);
                    return Err(error);
                }
            };
            let settings = successful_settings.as_deref().unwrap_or(&self.settings);
            if let Err(error) = self.commit_transaction(&txn, settings) {
                self.commands.get_mut().finish(false);
                let _ = engine.abort(&txn);
                return Err(error.into());
            }
            self.commands.get_mut().finish(true);
            self.delete_rows = keep;
        } else if implicit
            || finish_failed
            || result.as_ref().is_err_and(|error| {
                error.is::<crate::OutputError>()
                    || matches!(
                        transaction_failure(error),
                        Some(
                            Deadlock
                                | StaleWrite
                                | StaleSchema
                                | TimedOut
                                | TxFailure::RollbackRequired
                        )
                    )
            })
        {
            self.commands.get_mut().finish(false);
            if let Err(error) = engine.abort(&txn) {
                if !implicit {
                    self.active = Some(txn);
                }
                return Err(error.into());
            }
            self.activity.constraints = Default::default();
            self.deferred = Default::default();
        } else {
            self.active = Some(txn);
        }
        self.publish_settings(successful_settings);
        result
    }

    pub(super) fn timeout(&self, key: Key) -> Option<Duration> {
        let pg_key = match key {
            Key::QueryTimeout => Some(Key::StatementTimeout),
            Key::TransactionLockTimeout => Some(Key::LockTimeout),
            _ => None,
        };
        // Preserve explicitly selected legacy limits. A fresh PG session has
        // no implicit statement or lock deadline when its settings show zero.
        if let Some(pg_key) = pg_key.filter(|pg| self.settings.configured(*pg) || !self.settings.configured(key)) {
            let Some(Setting::Integer(ms)) = self.settings.get(pg_key) else { unreachable!() };
            return (*ms != 0).then(|| Duration::from_millis(*ms));
        }
        let setting = self.settings.get(key)?;
        let micros = match setting {
            Setting::Integer(value) => *value,
            Setting::Signed(value) => u64::try_from(*value).ok()?,
            _ => return None,
        };
        Some(Duration::from_micros(micros))
    }

    fn check_write(
        &self,
        deadlines: &WriteDeadlines,
    ) -> error::Result<Option<(Instant, WriteTimeout)>> {
        if (self.disconnected)() {
            // The same probe also receives a protocol CancelRequest.
            // Only actual output failures should close the connection.
            return Err(executor::ReadInterruption::Cancelled.into());
        }
        let earliest = deadlines.earliest();
        if let Some((deadline, reason)) = earliest {
            if Instant::now() >= deadline {
                return Err(reason.error());
            }
        }
        Ok(earliest)
    }
}

/// After binding RETURNING against the user's namespace, a simple CTE
/// projection can expose the underlying table and its access paths.
fn pull_read_source(q: &mut query::Query<'_>) -> Option<()> {
    use query::{ColumnIdentity, ColumnRef, Expr, RangeTableEntry as Entry};
    let [Entry::Table(target), entry] = q.relations.as_mut_slice() else {
        return None;
    };
    let Entry::CommonTable { reference, .. } = entry else {
        return None;
    };
    let [def] = q.common_tables.as_mut_slice() else {
        return None;
    };
    if reference.levels != 0 || reference.index != 0 || def.materialized {
        return None;
    }
    let source = &mut def.query;
    if !q.subqueries.is_empty()
        || !source.filter.is_empty()
        || source.set.is_some()
        || !source.order.is_empty()
        || source.limit.is_some()
        || source.grouping.is_some()
        || source.options.distinct
        || source.lock.is_some()
        || !source.having.is_empty()
        || !source.subqueries.is_empty()
        || !source.common_tables.is_empty()
    {
        return None;
    }
    let [Entry::Table(table)] = source.relations.as_slice() else {
        return None;
    };
    if table.sampling.is_some() || table.snapshot.is_some() || table.id == catalog::Oid::INVALID {
        return None;
    }

    let columns = source
        .projection
        .iter()
        .map(|p| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            let mut v = v.clone();
            v.relation = query::RelationIndex(1);
            Some(Expr::Column(ColumnRef::Column(v)))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut valid = true;
    let mut map = |v: query::Var, levels: usize| {
        if levels != 0 || v.relation.0 != 1 {
            return None;
        }
        if let ColumnIdentity::Output(i) = v.identity {
            if let Some(field) = columns.get(i.0) {
                return Some(field.clone());
            }
        }
        valid = false;
        None
    };
    let mut expressions = q
        .projection
        .iter()
        .map(|p| p.expression.clone())
        .collect::<Vec<_>>();
    let mut filters = q.filter.clone();
    for e in &mut expressions {
        e.substitute_columns(&mut map);
    }
    for filter in &mut filters {
        filter.substitute_columns(&mut map);
    }
    if !valid
        || q.sources.nodes.iter().any(
            |(_, node)| matches!(node,query::Source::Join{conditions,..} if !conditions.is_empty()),
        )
    {
        return None;
    }
    let Entry::Table(mut table) = source.relations.pop()? else {
        unreachable!()
    };
    if table.name == target.alias.as_deref().unwrap_or(&target.name) && table.alias.is_none() {
        table.alias = Some(std::borrow::Cow::Owned(
            [table.name.as_slice(), b"_1"].concat(),
        ));
    }
    for (p, e) in q.projection.iter_mut().zip(expressions) {
        p.expression = e;
    }
    q.filter = filters;
    q.relations[1] = Entry::Table(table);
    q.common_tables.clear();
    Some(())
}

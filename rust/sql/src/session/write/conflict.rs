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

use super::{Access, ExecContext};
use crate::rows::BindingId;
use catalog::Relation;
use parser::query::ConflictSelect;
use sql_error::{Diagnostic, SqlState};
use values::ScalarValue;

/// Strong implication for conjunctions and integer ranges. Unknown
/// expressions are accepted only on structural identity. NULL comparisons
/// cannot make a row satisfy the inference condition.
fn implies(given: &query::Expr, required: &query::Expr) -> bool {
    use query::{Comparison::*, Expr, LogicalOperator, Predicate};
    if given == required { return true; }
    let (Expr::Predicate(lhs), Expr::Predicate(rhs)) = (given, required) else { return false };
    if let Predicate::Logical { operator: LogicalOperator::And, operands } = &**rhs {
        return operands.iter().all(|p| implies(given, p));
    }
    if let Predicate::Logical { operator: LogicalOperator::And, operands } = &**lhs {
        return operands.iter().any(|p| implies(p, required));
    }
    fn bound(p: &Predicate) -> Option<(&Expr, query::Comparison, i64)> {
        let Predicate::Compare { left, right, operator, .. } = p else { return None };
        if !left.try_return_type()?.is_signed_integer() || !right.try_return_type()?.is_signed_integer() {
            return None;
        }
        let value = crate::select::constant_value(right)?.as_i64().ok()??;
        Some((left, optimizer::access::key_comparison(*operator)?, value))
    }
    let (Some((x, op, a)), Some((y, needed, b))) = (bound(lhs), bound(rhs)) else { return false };
    if x != y { return false; }
    match (op, needed) {
        (Gt, Gt | Ge) | (Ge | Eq, Ge) => a >= b,
        (Ge | Eq, Gt) => a > b,
        (Lt, Lt | Le) | (Le | Eq, Le) => a <= b,
        (Le | Eq, Lt) => a < b,
        (Eq, Eq) => a == b,
        _ => false,
    }
}

pub(in crate::session) struct ConflictProjection {
    pub read: crate::session::ReadPlan,
    pub slots: Vec<usize>,
    pub observation: Option<Box<ProjectionObservation>>,
}

pub(in crate::session) struct ProjectionObservation {
    pub origins: Box<crate::session::explain::Origins>,
    pub metrics: Option<executor::PlanMetrics>,
    pub image_offset: usize,
}

impl ConflictProjection {
    pub(in crate::session) fn measured(&self) -> bool {
        self.observation.as_ref().is_some_and(|o| o.metrics.is_some())
    }

    /// The guard and SET target list are separate projections. Both use
    /// the locked conflict image, and a false or null guard skips SET.
    fn project(
        &self, before: &values::Row, values: &[ScalarValue], access: &Access<'_>,
        eval: physical_expr::EvalContext<'_>, control: ExecContext<'_>,
        common: Option<Vec<crate::rows::CommonRows>>,
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        let scoped = common.as_deref().map(|rows| access.with_common(rows));
        let scope = scoped.as_ref().unwrap_or(access);
        if scoped.is_some() { scope.bindings.swap(&access.bindings); }
        let mut args = values.to_vec();
        args.extend(self.slots.iter().map(|&slot| before.values()[slot].clone()));
        let mut projected = None;
        let control = self.observation.as_ref().and_then(|o| o.metrics.as_ref())
            .map_or(control, |m| control.with_metrics(m));
        let result = self.read.execute(&args, scope, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(2).unwrap())? {
                for row in batch {
                    if projected.replace(row).is_some() { return Err(sql_error::invalid_row()); }
                }
            }
            Ok(())
        });
        if scoped.is_some() { scope.bindings.swap(&access.bindings); }
        result?;
        Ok(projected)
    }
}

pub(super) struct Conflict {
    pub(super) assignment_query: Option<Box<ConflictProjection>>,
    pub(super) guard_query: Option<Box<ConflictProjection>>,
    pub(super) arbiters: Vec<engine::TabletId>,
    pub(super) exists: Option<Box<super::exists::Exists>>,
    pub(super) guard_image: Option<parser::ConflictImage>,
    pub(super) expressions: Vec<row_store::RowExpression>,
    excluded: Vec<(usize, row_store::RowExpression)>,
    projected: Vec<Option<std::sync::Arc<physical_expr::PhysicalExpr>>>,
    pub(super) select_lock: Option<ConflictSelect>,
    pub(super) guard: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
    pub(super) update: Option<crate::CompiledWrite<BindingId>>,
    pub(super) parameters: Vec<Option<sql_types::SqlType>>,
}

impl Conflict {
    pub(super) fn charge_programs(&self, storage: &mut crate::select::PlanStorage<'_>) {
        // The compiled update is embedded in Conflict, separately from the INSERT.
        storage.fixed(size_of_val(self));
        storage.vector(&self.arbiters);
        storage.vector(&self.parameters);
        storage.expressions(&self.guard);
        if let Some(update) = &self.update {
            storage.write_target(update);
        }
        // Conflict probes have their own executor metrics, but their display
        // nodes do not own the compiled reads. Charge each here once.
        for projection in [&self.guard_query, &self.assignment_query].into_iter().flatten() {
            storage.vector(&projection.slots);
            storage.totals += projection.read.planning_memory();
        }
        if let Some(probe) = &self.exists {
            storage.fixed(size_of_val(probe.as_ref()));
            if let super::exists::Path::Query { read, .. } = &probe.path {
                storage.totals += read.planning_memory();
            }
        }
        for expression in storage.vector(&self.projected).iter().flatten() {
            storage.expression(expression);
        }
        for expression in storage.vector(&self.expressions) {
            storage.fixed(expression.heap_bytes());
        }
        for (_, expression) in storage.vector(&self.excluded) {
            storage.fixed(expression.heap_bytes());
        }
    }

    pub(super) fn has_projections(&self) -> bool {
        self.exists.is_none() && (self.assignment_query.is_some() || self.guard_query.is_some())
    }

    pub(super) fn compile(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        table: &Relation,
        target: parser::query::ConflictTarget<'_>,
        insert: &super::WritePlan,
        types: binding::state::Parameters<'_>,
    ) -> error::Result<Self> {
        if table.has_descendants()
            || !table.record_fields().is_empty()
        {
            return Err(sql_error::unsupported());
        }
        let columns = table.codec().columns();
        let layers = &insert.target.views;
        let input = layers.last().map_or(columns, |v| v.metadata.columns.as_slice());
        let source_id = |id| rewrite::ViewProjection::base_id(layers, id);
        let alias = write.node.insert_target_alias().unwrap_or(table.name.as_bytes());
        let visible = || input.iter().filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible);
        let clause = write.node.conflict_clause().ok_or_else(sql_error::syntax)?;
        if write.node.conflict_update() || write.node.conflict_select() {
            for (target, _) in clause.update_assignments() {
                if let Some([prefix, ..]) = target.column_path().filter(|path| path.len() > 1) {
                    if prefix.as_text() == alias && !visible().any(|c| c.name == alias) {
                        let mut report = Diagnostic::error(SqlState::UNDEFINED_COLUMN, format!(
                            r#"column "{}" of relation "{}" does not exist"#, std::str::from_utf8(alias)?, table.name));
                        report.hint = Some("SET target columns cannot be qualified with the relation name.".into());
                        return Err(report.at_offset(prefix.span().start).into());
                    }
                }
            }
            if let Some(reference) = clause.find_column_reference(|path|
                matches!(path, [row, field] if row.as_text() == b"excluded"
                    && (alias == b"excluded" || !visible().any(|c| c.name == field.as_text()))))
            {
                let [row, field] = reference.column_path().ok_or_else(sql_error::syntax)? else {
                    return Err(sql_error::syntax());
                };
                if alias == b"excluded" {
                    return Err(Diagnostic::error(SqlState::AMBIGUOUS_ALIAS,
                        r#"table reference "excluded" is ambiguous"#).at_offset(row.span().start).into());
                }
                let mut report = Diagnostic::error(SqlState::UNDEFINED_COLUMN,
                    format!("column excluded.{} does not exist", std::str::from_utf8(field.as_text())?));
                report.hint = binding::suggest_column(field.as_text(),
                    visible().map(|c| (&b"excluded"[..], c.name.as_slice())));
                return Err(report.at_offset(row.span().start).into());
            }
        }
        let mut projected = Vec::new();
        let mut partition_nulls = false;
        use parser::query::ConflictTarget;
        let mut keys = Vec::new();
        let mut syntax = Vec::new();
        let mut expressions = Vec::new();
        let mut arbiters = Vec::new();
        let mut partial = false;
        let matched;
        // The write target was opened under the relation lock. In a
        // repeatable-read transaction the SQL snapshot can predate ATTACH.
        let current = access.owner.map(|tx| access.instance.engine().catalog_snapshot(tx)).transpose()?;
        let target_resolver = match &current {
            Some(snapshot) => access.resolver_at(snapshot)?,
            None => access.resolver()?,
        };
        match target {
            ConflictTarget::Constraint(name) => {
                if table.is_partitioned() {
                    let resolved = target_resolver.partition_constraint_arbiter(table, name)?;
                    if !resolved.immediate {
                        return Err(crate::diagnostic::deferred_arbiter(table, name));
                    }
                    if resolved.exclusion {
                        if write.node.conflict_select() || write.node.conflict_update() {
                            let action = if write.node.conflict_select() { "SELECT" } else { "UPDATE" };
                            return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                                format!("ON CONFLICT DO {action} not supported with exclusion constraints")).into());
                        }
                        return Ok(Self {
                            assignment_query: None, guard_query: None,
                            exists: None, guard_image: None,
                            arbiters: resolved.arbiters, expressions: Vec::new(), excluded: Vec::new(), projected: Vec::new(), select_lock: None,
                            guard: Vec::new(), update: None, parameters: Vec::new(),
                        });
                    }
                    keys = resolved.key_columns.into_iter().map(|id| {
                        columns.iter().position(|c| c.id == id).ok_or_else(sql_error::invalid_row)
                    }).collect::<error::Result<Vec<_>>>()?;
                    arbiters = resolved.arbiters;
                    partition_nulls = resolved.nulls_not_distinct;
                    matched = true;
                } else {
                    let leaf = table.leaf()?;
                    let oid = target_resolver.unique_constraint_index(table.oid(), name)?;
                    let tablet = if let Some(index) = table.indexes().iter().position(|i| i.oid == oid) {
                        let target = &leaf.indexes[index];
                        let key = &table.indexes()[index];
                        if key.timing != catalog::ConstraintTiming::Immediate {
                            return Err(crate::diagnostic::deferred_arbiter(table, &key.name));
                        }
                        if key.exclusion {
                            if write.node.conflict_select() || write.node.conflict_update() {
                                let action = if write.node.conflict_select() { "SELECT" } else { "UPDATE" };
                                return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                                    format!("ON CONFLICT DO {action} not supported with exclusion constraints")).into());
                            }
                            // Only DO NOTHING can use this arbiter. The index
                            // computes both its predicate and its expression keys.
                            return Ok(Self {
                                assignment_query: None, guard_query: None,
                                exists: None, guard_image: None,
                                arbiters: vec![target.tablet], expressions: Vec::new(), excluded: Vec::new(), projected: Vec::new(), select_lock: None,
                                guard: Vec::new(), update: None, parameters: Vec::new(),
                            });
                        }
                        if !target.unique || target.predicate.is_some() {
                            return Err(sql_error::unsupported());
                        }
                        target.tablet
                    } else if table
                        .primary_name
                        .as_ref()
                        .is_some_and(|n| n.as_bytes() == name)
                    {
                        leaf.base.tablet
                    } else {
                        return Err(sql_error::unsupported());
                    };
                    keys = table
                        .unique_key(tablet)
                        .and_then(|(_, parts)| parts)
                        .ok_or_else(sql_error::unsupported)?;
                    arbiters.push(tablet);
                    matched = true;
                }
            }
            ConflictTarget::Columns(names) => {
                if names.is_empty() {
                    let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR,
                        "ON CONFLICT DO UPDATE requires inference specification or constraint name");
                    report.hint = Some("For example, ON CONFLICT (column_name).".into());
                    return Err(report.at_offset(write.node.conflict_clause().ok_or_else(sql_error::syntax)?.span().start).into());
                }
                let resolver = access.resolver()?;
                let lookup = binding::state::Binder::simple(resolver);
                let bind = |node: &parser::Node| binding::bind_table_expression(
                    node, table.metadata(), table.name.as_bytes(),
                    write.settings.binding(table.schema_name.as_bytes(), false), &lookup,
                );
                let mut required = Vec::new();
                for node in names {
                    let element = node.inference_element().map_err(|message|
                        Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(node.span().start))?;
                    let name = element.expression;
                    let mut require = |key, mut ty: sql_types::SqlType| -> error::Result<()> {
                        use binding::declaration::{object_name, resolve_collation, resolve_operator_class};
                        let mut options = catalog::ColumnKey::default();
                        if let Some(collation) = element.collation {
                            resolve_collation(resolver, collation, &mut ty)?;
                            options.collation = Some(ty.collation_oid());
                        }
                        if let Some(class) = &element.class {
                            let name = object_name(class)?;
                            options.opclass = Some(resolve_operator_class(resolver, catalog::IndexMethod::Btree, ty.oid(), Some(name))?);
                        }
                        if options != catalog::ColumnKey::default() { required.push((key, options)); }
                        Ok(())
                    };
                    let name = if name.kind() == parser::NodeKind::Ident {
                        name
                    } else if let Some([field]) = name.column_path() {
                        field
                    } else {
                        let expr = bind(name)?;
                        require(catalog::InferenceKey::Expression(Box::new(expr.clone())),
                            expr.sql_type().ok_or_else(sql_error::unsupported)?)?;
                        if !expressions.contains(&expr) {
                            expressions.push(expr);
                            syntax.push(name);
                        }
                        continue;
                    };
                    let slot = input
                        .iter()
                        .position(|c| {
                            c.visibility == catalog_types::ColumnVisibility::Visible
                                && c.name == name.as_text()
                        })
                        .ok_or_else(|| {
                            let mut report = Diagnostic::error(SqlState::UNDEFINED_COLUMN,
                                format!(r#"column "{}" does not exist"#, String::from_utf8_lossy(name.as_text())));
                            let excluded = (write.node.conflict_update() || write.node.conflict_select()).then_some(&b"excluded"[..]);
                            report.hint = binding::suggest_column(name.as_text(),
                                std::iter::once(alias).chain(excluded).flat_map(|source|
                                    visible().map(move |c| (source, c.name.as_slice()))));
                            report.at_offset(write.node.inference_location().unwrap_or(node.span().start))
                        })?;
                    let id = source_id(input[slot].id).ok_or_else(sql_error::unsupported)?;
                    require(catalog::InferenceKey::Column(id), input[slot].column_type.sql_type.clone())?;
                    keys.push(columns.iter().position(|c| c.id == id).ok_or_else(sql_error::invalid_row)?);
                }
                keys.sort_unstable();
                keys.dedup();
                // A full unique index is always eligible. A partial index
                // requires a proof that its predicate holds for any row
                // satisfying the inference predicate.
                let inference = write.node.conflict_predicate().map(|node| {
                    binding::bind_row_expression(
                        node, table.metadata(), write.node.insert_target_alias().unwrap_or(table.name.as_bytes()),
                        write.settings.binding(table.schema_name.as_bytes(), false), &lookup,
                        query::RowExpressionKind::Filter,
                    )
                }).transpose()?;
                if table.is_partitioned() {
                    if !expressions.is_empty() || inference.is_some() {
                        return Err(sql_error::unsupported());
                    }
                    let ids = keys.iter().map(|&slot| columns[slot].id).collect::<Vec<_>>();
                    (arbiters, partition_nulls, matched) = target_resolver.partition_arbiters(table, &ids, &required)?;
                } else {
                    let leaf = table.leaf()?;
                    let fields: Vec<_> = keys.iter().map(|&i| columns[i].id).collect();
                    if let Some(primary) = table.primary_index_oid() {
                        if expressions.is_empty()
                            && keys.len() == table.codec().primary_slots().len()
                            && table.codec().primary_slots().iter().all(|s| keys.contains(s))
                            && (required.is_empty() || target_resolver.infer_index(table, primary, &fields, &[], &required)?)
                        {
                            arbiters.push(leaf.base.tablet);
                        }
                    }
                    let mut full = !arbiters.is_empty();
                    for (index, descriptor) in leaf.indexes.iter().zip(table.indexes()) {
                        if descriptor.exclusion || (!index.unique && descriptor.timing == catalog::ConstraintTiming::Immediate) {
                            continue;
                        }
                        if !target_resolver.infer_index(table, descriptor.oid, &fields, &expressions, &required)? {
                            continue;
                        }
                        if index.predicate.is_some() {
                            let (Some(given), Some(required)) = (&inference, target_resolver.index_predicate(descriptor.oid)?) else {
                                continue;
                            };
                            if !implies(given, &required) { continue; }
                        } else {
                            full = true;
                        }
                        if descriptor.timing != catalog::ConstraintTiming::Immediate {
                            return Err(crate::diagnostic::deferred_arbiter(table, &descriptor.name));
                        }
                        arbiters.push(index.tablet);
                    }
                    partial = !full;
                    matched = !arbiters.is_empty();
                }
            }
        }
        let select_lock = write.node.conflict_lock();
        if !matched {
            return Err(Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                "there is no unique or exclusion constraint matching the ON CONFLICT specification",
            )
            .into());
        }
        let input_keys = keys.iter().map(|&slot| {
            input.iter().position(|c| source_id(c.id) == Some(columns[slot].id)).ok_or_else(sql_error::unsupported)
        }).collect::<error::Result<Vec<_>>>()?;
        let names = input
            .iter()
            .map(|c| c.name.as_slice())
            .collect::<Vec<_>>();
        let nulls_not_distinct = partition_nulls || (!table.is_partitioned() && table.leaf()?.indexes.iter()
            .any(|index| index.nulls_not_distinct && arbiters.contains(&index.tablet)));
        let action = write
            .node
            .conflict_action(&names, |i| input[i].visibility == catalog_types::ColumnVisibility::Visible, &input_keys, &syntax, nulls_not_distinct, partial)
            .ok_or_else(sql_error::unsupported)?;
        // EXCLUDED is bound to parameters in parent column order. Only
        // evaluate virtual fields actually referenced by the conflict action.
        let mut excluded = Vec::new();
        if !table.virtual_columns().is_empty() {
            let ids = columns.iter().map(|c| c.id).collect::<Vec<_>>();
            for (slot, column) in columns.iter().enumerate() {
                if let Some(expr) = table.virtual_columns().expression(column.id) {
                    if write.node.find_row_reference(b"excluded", |field| field == column.name).is_some() {
                        excluded.push((slot, crate::compile_row_expression(expr, &ids)?));
                    }
                }
            }
        }
        let mut programs = Vec::new();
        let mut parameters = Vec::new();
        let mut guard = Vec::new();
        let mut guard_image = None;
        let mut assignment_query = None;
        let mut guard_query = None;
        let mut exists = None;
        let update = action
            .map(|(mut node, count, mut condition)| {
                let ids = columns.iter().map(|c| c.id).collect::<Vec<_>>();
                for (i, column) in input.iter().enumerate() {
                    let reads = write.node.find_row_reference(b"excluded", |name| name == column.name).is_some();
                    if reads {
                        if let Some(acl) = &insert.target.access { acl.require_select(Some(column.id))?; }
                    }
                    if !layers.is_empty() {
                        let field = if reads || input_keys.contains(&i) {
                            let mut expr = rewrite::ViewProjection::base_field(layers, column.id)
                                .ok_or_else(sql_error::unsupported)?;
                            table.virtual_columns().expand_row(&mut expr);
                            for oid in expr.called_functions() { access.resolver()?.require_execute(oid)?; }
                            Some(plan_builder::build_row_expression(&expr, &ids)?)
                        } else { None };
                        projected.push(field);
                    }
                }
                let mut params = input
                    .iter()
                    .map(|c| Some(c.column_type.sql_type.clone()))
                    .collect::<Vec<_>>();
                if !expressions.is_empty() {
                    let ids: Vec<_> = columns.iter().map(|c| c.id).collect();
                    for expr in &expressions {
                        programs.push(crate::compile_row_expression(expr, &ids)?);
                        params.push(Some(expr.sql_type().ok_or_else(sql_error::unsupported)?));
                    }
                }
                let internal = params.len();
                if count > 0 {
                    let Some(hints) = types.types() else {
                        return Err(sql_error::unsupported());
                    };
                    let mut external = insert.parameter_types(count);
                    for (slot, hint) in external.iter_mut().zip(hints) {
                        if hint.is_some() { slot.clone_from(hint); }
                    }
                    params.extend(external);
                }
                if let Some(inner) = condition.as_ref().and_then(|action|
                    action.as_update().and_then(|q| q.filter()).or_else(|| action.as_delete().and_then(|q| q.filter()))
                        .and_then(|filter| filter.as_node().exists_query()))
                {
                    exists = Some(Box::new(super::exists::Exists::compile(access,
                        crate::QuerySource { node: inner, source: write.source, settings: write.settings },
                        binding::state::Parameters::Prepared(&params))?));
                    condition = None;
                }
                let guard_probe = condition.as_ref().and_then(|action|
                    action.as_update().and_then(|q| q.filter()).or_else(|| action.as_delete().and_then(|q| q.filter())))
                    .is_some_and(|filter| filter.as_node().contains_subquery());
                if node.contains_subquery() || guard_probe {
                    super::validate_assignment_sources(&node)?;
                    if !layers.is_empty() { return Err(sql_error::unsupported()); }
                    let slots = input.iter().enumerate().filter_map(|(slot, col)|
                        (col.visibility == catalog_types::ColumnVisibility::Visible).then_some(slot)
                    ).collect::<Vec<_>>();
                    if let Some(acl) = &insert.target.access {
                        for &slot in &slots { acl.require_select(Some(input[slot].id))?; }
                    }
                    let columns = slots.iter().map(|&i| names[i]).collect::<Vec<_>>();
                    let mut hints = params.clone();
                    hints.extend(slots.iter().map(|&i| params[i].clone()));
                    let options = write.settings.explain_write;
                    let image_offset = params.len();
                    let bind = |node: &parser::Node, slots| -> error::Result<_> {
                        let resolver = access.resolver()?;
                        let query = crate::QuerySource { node, source: write.source, settings: write.settings };
                        let types = binding::state::Parameters::Prepared(&hints);
                        let analyzed = crate::select::analyze_select(resolver, b"", query,
                            crate::select::SelectPurpose::Execute(types), || Ok(access))?;
                        let (read, origins) = crate::session::explain::Origins::nested(
                            resolver, analyzed, options.is_some())?;
                        // Arguments are EXCLUDED, expression keys, user parameters,
                        // then the visible columns of the locked target row.
                        let observation = origins.map(|origins| Box::new(ProjectionObservation {
                            origins, image_offset,
                            metrics: options.filter(|o| o.analyze).map(|o| {
                                crate::session::explain::metrics(o)
                            }),
                        }));
                        Ok(Box::new(ConflictProjection { read, slots, observation }))
                    };
                    if guard_probe {
                        let guard = condition.take().and_then(|action| action.conflict_guard_query(params.len(), &columns))
                            .ok_or_else(sql_error::unsupported)?;
                        guard_query = Some(bind(&guard, slots.clone())?);
                    }
                    if node.contains_subquery() {
                        let (source, assignments) = node.conflict_projection(params.len(), &columns)
                            .ok_or_else(sql_error::unsupported)?;
                        if let Some(filter) = &mut condition {
                            *filter = filter.conflict_projection(params.len(), &columns)
                                .ok_or_else(sql_error::unsupported)?.1;
                        }
                        let projection = bind(&source, slots)?;
                        params.extend(projection.read.columns().iter().map(|c| Some(c.descriptor.sql_type.clone())));
                        assignment_query = Some(projection);
                        node = assignments;
                    }
                }
                let compile = |source| crate::write::prepare_action(
                    access.resolver()?, source, binding::state::Parameters::Prepared(&params),
                    |name, kind| match select_lock {
                        Some(lock) => access.conflict_read(name, lock != ConflictSelect::Unlocked),
                        None => access.action_target(name, kind, crate::write::ViewCommand::Conflict),
                    }, true);
                let update = compile(
                    crate::WriteSource {
                        node: &node,
                        ..write
                    },
                )?;
                if count > 0 {
                    parameters = update.parameter_types(params.len()).split_off(internal);
                    parameters.truncate(count);
                }
                if let Some(condition) = condition {
                    let plan = compile(crate::WriteSource { node: &condition, ..write })?;
                    if count > 0 {
                        for (slot, inferred) in parameters.iter_mut().zip(
                            plan.parameter_types(params.len()).into_iter().skip(internal)) {
                            if slot.is_none() { *slot = inferred; }
                        }
                    }
                    use physical_plan::write::WriteOperation;
                    if plan.terms.is_some() {
                        let filter = condition.as_update().and_then(|q| q.filter())
                            .or_else(|| condition.as_delete().and_then(|q| q.filter()));
                        guard_image = filter.and_then(|f| f.as_node().null_test())
                            .and_then(|(input,_)| input.conflict_image());
                    }
                    guard = match plan.operation {
                        WriteOperation::Update { rows, .. } | WriteOperation::Delete(rows) => rows.condition.into_expressions(),
                        _ => return Err(sql_error::unsupported()),
                    };
                }
                Ok(update)
            })
            .transpose()?;
        Ok(Self {
            assignment_query,
            guard_query,
            exists,
            guard_image,
            arbiters,
            expressions: programs,
            excluded,
            projected,
            select_lock,
            guard,
            update,
            parameters,
        })
    }

    pub(super) fn apply(
        &self,
        access: &Access<'_>,
        writer: &mut crate::rows::write::StatementRows<'_, '_>,
        table: &Relation,
        row: &[ScalarValue],
        external: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        control: ExecContext<'_>,
        mut demand: impl FnMut(super::commands::Demand) -> error::Result<Option<Vec<crate::rows::CommonRows>>>,
    ) -> error::Result<bool> {
        let Some(candidate) = writer.writer.before_insert(table, row)? else { return Ok(false) };
        let (inserted, excluded) = writer.insert_with_arbiters(table, &candidate, Some(&self.arbiters))?;
        let Some(update) = &self.update else {
            return Ok(inserted);
        };
        let mut image = table.route(&candidate)?.parent_values(&excluded)?;
        if !table.policy_allows(&image, false)? {
            return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                format!(r#"new row violates row-level security policy for table "{}""#, table.name)).into());
        }
        if !inserted {
            for (slot, program) in &self.excluded {
                let value = program.evaluate(&image)?;
                image.to_mut()[*slot] = value;
            }
        }
        let row = image.as_ref();
        if !inserted {
            let projection;
            let row = if self.projected.is_empty() {
                row
            } else {
                projection = self.projected.iter().map(|expr| match expr {
                    Some(expr) => expr.evaluate_with_context(row, eval),
                    None => Ok(ScalarValue::NULL),
                }).collect::<Result<Vec<_>, _>>()?;
                &projection
            };
            let combined;
            let values = if self.parameters.is_empty() && self.expressions.is_empty() {
                row
            } else {
                let args = external.get(..self.parameters.len()).ok_or_else(sql_error::unsupported)?;
                let expressions = self.expressions.iter().map(|expr| expr.evaluate(image.as_ref()))
                    .collect::<Result<Vec<_>, _>>()?;
                combined = [row, &expressions, args].concat();
                &combined
            };
            let mut found = false;
            writer.probing_conflict = true;
            let mut check = |writer: &mut crate::rows::write::StatementRows<'_, '_>, before: &values::Row| -> error::Result<bool> {
                // The conflicting version can come from an earlier input,
                // a different arbiter key or a nested trigger. A plain DO
                // SELECT can read it. Locking it again is a cardinality error.
                if self.select_lock != Some(ConflictSelect::Unlocked) {
                    let leaf = table.route(before.values())?;
                    let key = row_store::row_key(leaf.codec(), &leaf.leaf_values(before.values())?)?;
                    if writer.writer.snapshot.changed_by_owner(leaf.leaf()?.base.tablet, &key)? {
                        let action = if self.select_lock.is_some() { "SELECT" } else { "UPDATE" };
                        let mut report = Diagnostic::error(
                            SqlState::CARDINALITY_VIOLATION,
                            format!("ON CONFLICT DO {action} command cannot affect row a second time"),
                        );
                        report.hint = Some("Ensure that no rows proposed for insertion within the same command have duplicate constrained values.".into());
                        return Err(report.into());
                    }
                }
                if !table.policy_allows(before.values(), false)? {
                    return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                        format!(r#"target row violates row-level security policy (USING expression) for table "{}""#, table.name)).into());
                }
                for view in &update.visibility {
                    if !view.accepts(before.values(), eval)? {
                        return Err(Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(r#"conflicting row is not visible through view "{}""#, view.name)).into());
                    }
                }
                found = true;
                let mode = match self.select_lock {
                    Some(ConflictSelect::Update) => Some(engine::RowLockMode::Update),
                    Some(ConflictSelect::NoKeyUpdate) => Some(engine::RowLockMode::NoKeyUpdate),
                    Some(ConflictSelect::Share) => Some(engine::RowLockMode::Share),
                    Some(ConflictSelect::KeyShare) => Some(engine::RowLockMode::KeyShare),
                    None if self.exists.is_some() || self.guard_query.is_some() || !self.guard.is_empty() => Some(engine::RowLockMode::Update),
                    _ => None,
                };
                if let Some(mode) = mode {
                    let leaf = table.route(before.values())?;
                    writer.writer.lock_old(leaf, &leaf.leaf_values(before.values())?, mode)?;
                }
                let accepted = if let Some(exists) = &self.exists {
                    exists.matches(access, values, eval, control)?
                } else if let Some(query) = &self.guard_query {
                    query.project(before, values, access, eval, control, demand(super::commands::Demand::Guard)?)?.is_some()
                } else {
                    physical_expr::matches_filter(&self.guard, before, values, eval)?
                };
                if !accepted {
                    if let Some(stats) = writer.terms.map(|terms| &terms.insert) {
                        let mut current = stats.get();
                        current.rejected += 1;
                        stats.set(current);
                    }
                }
                Ok(accepted)
            };
            if self.select_lock.is_some() {
                let physical_plan::write::WriteOperation::Delete(scan) = &update.operation else {
                    return Err(sql_error::invalid_row());
                };
                let result = executor::read_images(scan, writer, table, values, eval, control);
                writer.probing_conflict = false;
                let mut rows = result?;
                let Some(before) = rows.pop() else {
                    return Err(engine::TransactionError::Outcome(error::transaction::Failure::StaleWrite).into());
                };
                if !rows.is_empty() { return Err(sql_error::invalid_row()); }
                if !check(writer, &before)? { return Ok(false); }
                let leaf = table.route(before.values())?.oid();
                let mut values = before.into_values();
                if writer.writer.return_images {
                    let width = values.len();
                    values.extend_from_within(..width);
                    values.extend_from_within(..width);
                }
                writer.writer.returned.as_mut().ok_or_else(sql_error::unsupported)?.push(crate::rows::write::ReturnedRow {
                    row: values::Row::from_values(values), event: catalog::TriggerEvent::Update, old_xmin: None, old_table: leaf, table: leaf,
                });
                return Ok(true);
            }
            let result = if let Some(query) = &self.assignment_query {
                // Evaluate only for a real conflict after the guard. Keep
                // this exact row as the write image even for a self join.
                let physical_plan::write::WriteOperation::Update { rows, .. } = &update.operation else {
                    return Err(sql_error::invalid_row());
                };
                let candidates = executor::read_images(rows, writer, table, values, eval, control);
                writer.probing_conflict = false;
                let candidates = candidates?;
                let [before] = candidates.as_slice() else {
                    return Err(engine::TransactionError::Outcome(error::transaction::Failure::StaleWrite).into());
                };
                if !check(writer, before)? { return Ok(false); }
                let mut args = values.to_vec();
                args.extend(query.project(before, values, access, eval, control, demand(super::commands::Demand::Assignment)?)?.ok_or_else(sql_error::invalid_row)?);
                executor::WriteState {
                    operation: &update.operation, writer, storage: table, eval, control,
                }.execute(&args, executor::WriteBatch::Image(0, before))
            } else {
                executor::WriteState { operation: &update.operation, writer, storage: table, eval, control }
                    .execute_checked(values, executor::WriteBatch::All, check)
            };
            writer.probing_conflict = false;
            let (matched, _) = result?;
            if !found {
                // A concurrent transaction committed after the statement snapshot.
                return Err(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleWrite,
                )
                .into());
            }
            // The guard or a BEFORE UPDATE trigger returning NULL suppressed
            // the target row. A missing row above must still retry.
            if matched == 0 { return Ok(false); }
            if matched != 1 {
                return Err(sql_error::invalid_row());
            }
        }
        Ok(true)
    }
}

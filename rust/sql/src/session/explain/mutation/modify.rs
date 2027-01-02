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

//! The write operation owns the input rows. The arbiter and the actual
//! RETURNING projection report their outcomes independently of that input.
mod memory;
use parser::query::PgExplainOptions;

use super::super::{
    physical::{Action, ActionDetail, Leaf, Role, Runtime},
    BufferReads, Plan,
};
use super::*;
use crate::select::PlanningMemory;
use crate::write::InsertStats;

pub(in crate::session) struct Modification {
    memory: PlanningMemory,
    operation: &'static str,
    relation: String,
    targets: Vec<Leaf>,
    alias: Option<String>,
    schema: Option<String>,
    output: Vec<String>,
    conflict: Option<ConflictInfo>,
    multiple: bool,
    assignments: Vec<String>,
    sources: Vec<super::super::Plan>,
    returning: Option<super::super::Plan>,
    measured: Option<Outcome>,
    tuples: Option<[u64; 4]>,
    probes: Vec<(super::super::physical::SubplanName, super::super::Plan)>,
}

struct Outcome {
    elapsed: Option<[u64; 2]>,
    loops: u64,
    returned: usize,
    stats: InsertStats,
    reads: Option<BufferReads>,
}

impl Modification {
    // DO NOTHING still evaluates its join and guard. Bind the target
    // identity before lowering can prune or reorder the input ranges.
    pub(in crate::session) fn read_merge(
        access: &Access<'_>,
        bound: crate::select::AnalyzedSelect<'_, &Access<'_>>,
        verbose: bool,
    ) -> Result<(Self, crate::session::ReadPlan, Box<super::super::Origins>)> {
        let resolver = access.resolver()?;
        let target = bound
            .query
            .relations
            .first()
            .and_then(|entry| entry.named_table())
            .ok_or_else(sql_error::unsupported)?;
        let stored = resolver.stored_relation(target)?;
        let relation = std::str::from_utf8(&target.name)?.to_owned();
        let alias = target
            .alias
            .as_deref()
            .map(std::str::from_utf8)
            .transpose()?
            .map(str::to_owned);
        let schema = if verbose {
            Some(if stored.is_temporary() {
                "pg_temp".to_owned()
            } else {
                std::str::from_utf8(&target.schema)?.to_owned()
            })
        } else {
            None
        };
        let (read, origins) = super::super::Origins::nested(resolver, bound, true)?;
        let action = Self {
            memory: PlanningMemory::default(),
            operation: "Merge",
            relation,
            schema,
            alias,
            targets: vec![],
            output: vec![],
            conflict: None,
            multiple: false,
            assignments: vec![],
            sources: vec![],
            returning: None,
            measured: None,
            tuples: None,
            probes: Vec::new(),
        };
        Ok((action, read, origins.ok_or_else(sql_error::invalid_row)?))
    }

    pub(in crate::session) fn read_result(
        mut self,
        source: super::super::Plan,
        analysis: Option<(Option<u64>, Option<BufferReads>)>,
    ) -> Self {
        self.sources.push(source);
        if let Some((skipped, reads)) = analysis {
            self.measured = Some(Outcome {
                elapsed: None,
                loops: 1,
                returned: 0,
                stats: InsertStats::default(),
                reads,
            });
            self.tuples = skipped.map(|n| [0, 0, 0, n]);
        }
        self
    }

    // Execution consumes later write arms, so retain the size before it starts.
    pub(in crate::session) fn merge_memory(
        pair: &PairJoin,
        plan: Option<&WritePlan>,
        enabled: bool,
    ) -> PlanningMemory {
        if !enabled {
            return PlanningMemory::default();
        }
        let mut memory = pair.planning_memory();
        if let Some(plan) = plan {
            memory += memory::write(plan);
        }
        memory
    }

    pub(in crate::session) fn merge(
        access: &Access<'_>,
        pair: &PairJoin,
        memory: PlanningMemory,
        output: &[String],
        options: PgExplainOptions,
        display: &[values::ScalarValue],
        reads: Option<BufferReads>,
    ) -> Result<Self> {
        let verbose = options.verbose;
        let table = &pair.target.table;
        let alias = std::str::from_utf8(&pair.target.alias)?;
        let schema = |table: &Relation| {
            verbose.then(|| {
                if table.is_temporary() {
                    "pg_temp".to_owned()
                } else {
                    table.schema_name.to_string()
                }
            })
        };
        let targets = if table.is_partitioned() {
            table
                .leaves()
                .iter()
                .enumerate()
                .map(|(i, leaf)| Leaf {
                    name: leaf.name.clone(),
                    schema: schema(leaf),
                    alias: format!("{alias}_{}", i + 1),
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut merge = None;
        let mut measured = None;
        if let Some(stats) = &pair.stats {
            let skipped = stats
                .joined
                .checked_sub(stats.inserted + stats.updated + stats.deleted)
                .ok_or_else(sql_error::invalid_row)?;
            merge = Some([stats.inserted, stats.updated, stats.deleted, skipped]);
            measured = Some(Outcome {
                elapsed: None,
                loops: 1,
                returned: stats.returned,
                stats: InsertStats::default(),
                reads,
            });
        }
        Ok(Self {
            memory,
            operation: "Merge",
            relation: table.name.clone(),
            alias: (table.name != alias).then(|| alias.to_owned()),
            schema: schema(table),
            targets,
            conflict: None,
            output: if verbose { output.to_vec() } else { Vec::new() },
            multiple: false,
            assignments: Vec::new(),
            returning: None,
            sources: vec![super::super::Plan::merge_candidates(
                access, pair, options, display,
            )?],
            tuples: merge,
            probes: super::super::Plan::merge_probes(pair, verbose),
            measured,
        })
    }

    pub(in crate::session) fn direct(
        access: &Access<'_>,
        plan: &WritePlan,
        options: PgExplainOptions,
        values: &[values::ScalarValue],
    ) -> Result<Self> {
        if let Some(pair) = &plan.pair {
            let memory = Self::merge_memory(pair, Some(plan), options.memory);
            return Self::merge(access, pair, memory, plan.output(), options, values, None);
        }
        let verbose = options.verbose;
        let mut action = Self::describe(access, plan, options, values)?;
        if let Some(filters) = plan
            .target
            .terms
            .as_ref()
            .and_then(|t| t.view_filters.as_deref())
        {
            action
                .probes
                .extend(filters.describe(access, verbose, false)?);
        }
        Ok(action)
    }

    pub(super) fn describe(
        access: &Access<'_>,
        plan: &WritePlan,
        options: PgExplainOptions,
        values: &[values::ScalarValue],
    ) -> Result<Self> {
        let verbose = options.verbose;
        let memory = if options.memory {
            memory::write(plan)
        } else {
            PlanningMemory::default()
        };
        let (table, relation, schema) = match &plan.target.table {
            ModifyTarget::Table(id) => {
                let table = access.resolve(id)?;
                let schema = verbose.then(|| {
                    if table.is_temporary() {
                        "pg_temp".to_owned()
                    } else {
                        table.schema_name.to_string()
                    }
                });
                let name = table.name.clone();
                (Some(table), name, schema)
            }
            ModifyTarget::View(view) => {
                let schema = if verbose {
                    Some(if view.metadata.schema.starts_with(b"pg_temp_") {
                        "pg_temp".to_owned()
                    } else {
                        std::str::from_utf8(&view.metadata.schema)?.to_owned()
                    })
                } else {
                    None
                };
                (None, view.name.clone(), schema)
            }
        };
        let returning = plan.returning_plan(access, values)?;
        let output = if verbose {
            plan.output().to_vec()
        } else {
            Vec::new()
        };
        let mut targets = Vec::new();
        if plan.source.is_some() && !plan.children.is_empty() {
            let alias = plan
                .target
                .terms
                .as_ref()
                .and_then(|t| t.alias.as_deref())
                .unwrap_or(&relation);
            // route_inherited_rows drains one source and dispatches by
            // tableoid to these compiled actions, in this order.
            for (i, target) in std::iter::once(&plan.target)
                .chain(&plan.children)
                .enumerate()
            {
                let member = access.resolve(target.table.stored()?)?;
                targets.push(Leaf {
                    name: member.name.clone(),
                    schema: verbose.then(|| {
                        if member.is_temporary() {
                            "pg_temp".into()
                        } else {
                            member.schema_name.to_string()
                        }
                    }),
                    alias: format!("{alias}_{}", i + 1),
                });
            }
        }
        use physical_plan::write::WriteOperation;
        let operation = match plan.target.operation {
            WriteOperation::Insert { .. } => "Insert",
            WriteOperation::Update { .. } => "Update",
            WriteOperation::Delete(_) => "Delete",
        };
        let merging = plan.merging;
        if let ModifyTarget::View(view) = &plan.target.table {
            if !merging && plan.source.is_none() {
                let terms = plan
                    .target
                    .terms
                    .as_ref()
                    .ok_or_else(sql_error::invalid_row)?;
                if let Some(join) = view.join.as_deref().filter(|_| operation == "Update") {
                    let mut sources = Vec::new();
                    if terms.view_join.is_none() {
                        sources.push(super::view::describe(
                            access.resolver()?,
                            plan,
                            view,
                            join,
                            verbose,
                        )?);
                    }
                    return Ok(Self {
                        memory,
                        operation,
                        alias: terms.alias.clone(),
                        relation,
                        schema,
                        targets,
                        output,
                        conflict: None,
                        multiple: false,
                        assignments: vec![],
                        sources,
                        returning,
                        measured: None,
                        tuples: None,
                        probes: vec![],
                    });
                }
                let mut assignments = Vec::new();
                let mut multiple = false;
                let mut sources = Vec::new();
                if let WriteOperation::Insert { rows, .. } = &plan.target.operation {
                    multiple = rows.len() > 1;
                    if let Some(row) = rows.first().filter(|_| verbose) {
                        for (slot, column) in view.metadata.columns.iter().enumerate() {
                            let explicit = row.iter().find(|a| a.slot.0 == slot);
                            // Lowering may supply a view default that has no VALUES slot.
                            let supplied = terms.values.iter().position(|(id, _)| *id == column.id);
                            let value =
                                match (supplied.filter(|_| multiple), explicit.map(|a| &a.value)) {
                                    (Some(index), _) => {
                                        format!(r#""*VALUES*".column{}"#, index + 1)
                                    }
                                    (
                                        _,
                                        Some(physical_plan::write::WriteValue::Expression(expr)),
                                    ) => super::super::physical::assignment(access, expr, values)
                                        .ok_or_else(sql_error::unsupported)?,
                                    _ => assigned_value(
                                        access.resolver()?,
                                        "",
                                        &BTreeMap::new(),
                                        column.column_type.sql_type.oid(),
                                        view.defaults
                                            .get(slot)
                                            .and_then(Option::as_deref)
                                            .unwrap_or(&Expr::Null),
                                    )?,
                                };
                            assignments.push(value);
                        }
                    }
                } else {
                    let input = terms
                        .view_input
                        .as_ref()
                        .ok_or_else(sql_error::unsupported)?;
                    if input.metrics.is_none() {
                        sources.push(super::super::Plan::view_cursor(
                            access, plan, terms, verbose, values,
                        )?);
                    }
                }
                return Ok(Self {
                    memory,
                    operation,
                    alias: terms.alias.clone().filter(|a| a != &relation),
                    relation,
                    schema,
                    targets,
                    output,
                    conflict: None,
                    multiple,
                    assignments,
                    sources,
                    returning,
                    measured: None,
                    tuples: None,
                    probes: Vec::new(),
                });
            }
        }
        if merging || table.is_none() {
            if merging && !plan.independent_merge() {
                return Err(sql_error::unsupported());
            }
            let terms = plan
                .target
                .terms
                .as_ref()
                .ok_or_else(sql_error::invalid_row)?;
            let mut sources = Vec::new();
            for (arm, read) in plan.merge_inputs() {
                let input = arm
                    .target
                    .terms
                    .as_ref()
                    .and_then(|t| t.source.as_ref())
                    .ok_or_else(sql_error::invalid_row)?;
                sources.extend(input.describe(access, read, values)?);
            }
            return Ok(Self {
                memory,
                operation: if merging { "Merge" } else { operation },
                alias: terms.alias.clone().filter(|alias| alias != &relation),
                relation,
                targets,
                schema,
                output,
                conflict: None,
                multiple: false,
                assignments: vec![],
                sources,
                returning,
                measured: None,
                tuples: None,
                probes: Vec::new(),
            });
        }
        let table = table.ok_or_else(sql_error::invalid_row)?;
        let rows = match &plan.target.operation {
            WriteOperation::Insert { rows, .. } => rows,
            WriteOperation::Update { .. } | WriteOperation::Delete(_) => {
                for (handle, alias) in plan.write_leaves() {
                    let binding = access.binding(handle)?;
                    let mut leaves = binding.leaves();
                    let (_, leaf) = leaves.next().ok_or_else(sql_error::invalid_row)?;
                    if leaves.next().is_some() || binding.table.oid() != table.oid() {
                        return Err(sql_error::invalid_row());
                    }
                    targets.push(Leaf {
                        name: leaf.name.clone(),
                        schema: verbose.then(|| {
                            if leaf.is_temporary() {
                                "pg_temp".into()
                            } else {
                                leaf.schema_name.to_string()
                            }
                        }),
                        alias: alias.clone(),
                    });
                }
                let alias = plan
                    .target
                    .terms
                    .as_ref()
                    .and_then(|terms| terms.alias.clone());
                let source = if let Some(read) = &plan.source {
                    plan.target
                        .terms
                        .as_ref()
                        .and_then(|terms| terms.source.as_ref())
                        .ok_or_else(sql_error::unsupported)?
                        .describe(access, read, values)?
                } else {
                    let scan = super::super::Plan::write_scan(
                        access,
                        plan,
                        &table,
                        alias.as_deref().unwrap_or(&table.name),
                        verbose,
                        values,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                    if table.is_partitioned()
                        || !plan.children.is_empty()
                        || plan
                            .target
                            .terms
                            .as_ref()
                            .is_some_and(|t| t.inheritance_range.is_some())
                    {
                        targets.extend(scan.cursor_targets().map(|(name, alias, schema)| Leaf {
                            name: name.to_owned(),
                            alias: alias.to_owned(),
                            schema: schema.map(str::to_owned),
                        }));
                    }
                    Some(scan)
                };
                return Ok(Self {
                    memory,
                    operation,
                    relation: table.name.clone(),
                    targets,
                    alias,
                    schema,
                    output,
                    conflict: None,
                    multiple: false,
                    assignments: Vec::new(),
                    sources: source.into_iter().collect(),
                    returning,
                    tuples: None,
                    probes: Vec::new(),
                    measured: None,
                });
            }
        };
        let resolver = access.resolver()?;
        let multiple = rows.len() > 1;
        let mut assignments = Vec::new();
        let terms = plan
            .target
            .terms
            .as_deref()
            .ok_or_else(sql_error::invalid_row)?;
        let source = match &plan.source {
            Some(source) => terms
                .source
                .as_ref()
                .ok_or_else(sql_error::invalid_row)?
                .describe(access, source, values)?,
            None => None,
        };
        if verbose && plan.source.is_none() && !rows.is_empty() {
            let range = quote(table.name.clone());
            let attrs = fields(&table, &range)?;
            for (slot, column) in table.codec().columns().iter().enumerate() {
                if column.visibility != catalog_types::ColumnVisibility::Visible {
                    continue;
                }
                if !multiple {
                    if let Some(assignment) = rows[0].iter().find(|a| a.slot.0 == slot) {
                        if let physical_plan::write::WriteValue::Expression(expr) =
                            &assignment.value
                        {
                            if let Some(term) =
                                super::super::physical::assignment(access, expr, values)
                            {
                                assignments.push(term);
                                continue;
                            }
                        }
                    }
                }
                let oid = column.column_type.sql_type.oid();
                let explicit = terms
                    .values
                    .iter()
                    .enumerate()
                    .find(|(_, (id, _))| *id == column.id);
                let term = match explicit {
                    Some((index, _)) if multiple => format!(r#""*VALUES*".column{}"#, index + 1),
                    Some((_, (_, value))) => assigned_value(resolver, &range, &attrs, oid, value)?,
                    None => assigned_value(
                        resolver,
                        &range,
                        &attrs,
                        oid,
                        table
                            .default_expression(slot)
                            .as_deref()
                            .unwrap_or(&Expr::Null),
                    )?,
                };
                assignments.push(term);
            }
        }
        let probes = Self::conflict_probes(access, plan, verbose, values, false)?;
        Ok(Self {
            memory,
            operation,
            relation: table.name.clone(),
            targets: Vec::new(),
            alias: terms.alias.clone(),
            schema,
            output,
            conflict: conflict(access, plan, &table, values)?,
            multiple,
            assignments,
            measured: None,
            tuples: None,
            probes,
            returning,
            sources: source.into_iter().collect(),
        })
    }

    pub(in crate::session) fn completed(
        mut self,
        elapsed: Option<[std::time::Duration; 2]>,
    ) -> Self {
        if let Some(outcome) = &mut self.measured {
            outcome.elapsed = elapsed.and_then(Runtime::nanos);
        }
        self
    }

    pub(in crate::session) fn into_plan(self, definitions: Vec<(String, Plan)>) -> Plan {
        self.finish().with_definitions(definitions)
    }

    fn conflict_probes(
        access: &Access<'_>,
        plan: &WritePlan,
        verbose: bool,
        values: &[values::ScalarValue],
        measured: bool,
    ) -> Result<Vec<(super::super::physical::SubplanName, super::super::Plan)>> {
        use super::super::physical::{ConflictParameters, Plan, SubplanName};
        let Some(terms) = plan.conflict_terms() else {
            return Ok(Vec::new());
        };
        let exists = terms.exists.filter(|p| p.measured() == measured);
        let guard = terms.guard_query.filter(|p| p.measured() == measured);
        let assignment = terms.assignment_query.filter(|p| p.measured() == measured);
        if exists.is_none() && guard.is_none() && assignment.is_none() {
            return Ok(Vec::new());
        }
        let table = access.resolve(plan.target.table.stored()?)?;
        let fields = conflict_params(access.resolver()?, plan, &table)?;
        let alias = plan
            .target
            .terms
            .as_ref()
            .and_then(|t| t.alias.as_deref())
            .unwrap_or(&table.name);
        let params = ConflictParameters {
            excluded: &fields,
            external: fields.len() + terms.expression_keys,
            values,
            before: None,
        };
        let mut inputs = Vec::new();
        if let Some(probe) = exists {
            let input = Plan::conflict_guard(access, probe, verbose, params)?;
            inputs.push((SubplanName::conflict_guard(), input));
        }
        for (checking, projection) in [(true, guard), (false, assignment)] {
            if let Some(projection) = projection {
                let input =
                    Plan::conflict_projection(access, projection, verbose, &table, alias, params)?;
                inputs.push((SubplanName::conflict_projection(checking), input));
            }
        }
        Ok(inputs)
    }

    pub(in crate::session) fn measured(
        mut self,
        access: &Access<'_>,
        plan: &WritePlan,
        verbose: bool,
        display: &[values::ScalarValue],
        returned: usize,
        reads: Option<BufferReads>,
    ) -> Result<Self> {
        let terms = plan
            .target
            .terms
            .as_deref()
            .ok_or_else(sql_error::invalid_row)?;
        if self.operation == "Merge" {
            let mut candidates = 0;
            let mut counts = [0; 4];
            for arm in plan.merge_actions() {
                let terms = arm
                    .target
                    .terms
                    .as_ref()
                    .ok_or_else(sql_error::invalid_row)?;
                if let Some(source) = &terms.source {
                    self.sources.push(source.take()?);
                    candidates += source.candidates();
                }
                let slot = match arm.target.kind {
                    WriteKind::Insert => 0,
                    WriteKind::Update => 1,
                    WriteKind::Delete => 2,
                };
                counts[slot] += terms.merge_changed;
            }
            counts[3] = candidates
                .checked_sub(counts[..3].iter().sum())
                .ok_or_else(sql_error::invalid_row)?;
            self.tuples = Some(counts);
        } else if let Some(source) = &terms.source {
            self.sources.push(source.take()?);
        } else if terms.view_join.is_some() && self.operation == "Update" {
            let ModifyTarget::View(view) = &plan.target.table else {
                return Err(sql_error::invalid_row());
            };
            let join = view.join.as_deref().ok_or_else(sql_error::invalid_row)?;
            self.sources.push(super::view::describe(
                access.resolver()?,
                plan,
                view,
                join,
                verbose,
            )?);
        } else if terms.view_input.is_some() {
            self.sources.push(super::super::Plan::view_cursor(
                access, plan, terms, verbose, display,
            )?);
        } else if let Some(scan) = self.sources.first_mut() {
            scan.measure_images(plan)?;
        }
        self.probes
            .extend(Self::conflict_probes(access, plan, verbose, display, true)?);
        self.returning = plan.measured_returning()?;
        let stats = terms.insert.get();
        if let Some(filters) = &terms.view_filters {
            self.probes.extend(filters.describe(access, verbose, true)?);
        }
        self.measured = Some(Outcome {
            elapsed: None,
            loops: 1,
            returned,
            stats,
            reads,
        });
        Ok(self)
    }

    fn finish(self) -> Plan {
        let mut details = Vec::new();
        if let Some(info) = self.conflict {
            details.push(ActionDetail::Text(
                "Conflict Resolution",
                info.action.into(),
            ));
            if !info.arbiters.is_empty() {
                details.push(ActionDetail::Arbiters(info.arbiters));
            }
            if let Some(filter) = info.filter {
                details.push(ActionDetail::Text("Conflict Filter", filter));
                if let Some(outcome) = &self.measured {
                    details.push(ActionDetail::Removed(
                        "Rows Removed by Conflict Filter",
                        outcome.stats.rejected,
                    ));
                }
            }
            if let Some(outcome) = &self.measured {
                details.push(ActionDetail::Count(
                    "Tuples Inserted",
                    outcome.stats.inserted,
                ));
                details.push(ActionDetail::Count(
                    "Conflicting Tuples",
                    outcome.stats.conflicts,
                ));
            }
        }
        let action = Action {
            operation: self.operation,
            relation: self.relation,
            alias: self.alias,
            schema: self.schema,
            targets: self.targets,
            tuples: self.tuples,
            reads: self.measured.as_ref().and_then(|o| o.reads),
            details,
        };
        let runtime = match &self.measured {
            None => Runtime::NotRequested,
            Some(o) if o.loops == 0 => Runtime::NeverExecuted,
            Some(o) => Runtime::Measured {
                rows: o.returned as u64,
                loops: o.loops,
                removed: None,
                timing: o.elapsed,
            },
        };
        // Initializers precede the source, per-row probes follow it. RETURNING
        // supplies the output slots and the final group of attached plans.
        let mut children = Vec::with_capacity(self.probes.len() + self.sources.len().max(1));
        let mut probes = Vec::new();
        for (name, plan) in self.probes {
            let inputs = if name.is_init() {
                &mut children
            } else {
                &mut probes
            };
            inputs.push((Role::Attached(name), plan));
        }
        if self.sources.is_empty() {
            let stats = self.measured.map(|o| o.stats);
            children.push((
                Role::WriteInput,
                Plan::write_values(self.multiple, self.assignments, stats),
            ));
        } else {
            let single = self.sources.len() == 1;
            children.extend(
                self.sources
                    .into_iter()
                    .map(|p| (if single { Role::Outer } else { Role::Member }, p)),
            );
        }
        children.extend(probes);
        let mut plan = Plan::write_action(action, children, self.returning, self.output, runtime);
        plan.add_memory(self.memory);
        plan
    }
}

impl Plan {
    pub(in crate::session) fn modification(action: Modification) -> Self {
        action.finish()
    }
}

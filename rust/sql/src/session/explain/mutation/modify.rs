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
use super::super::{json_plan::PlanNode, physical::Role, Plan};
use super::*;
use crate::write::InsertStats;
use serde_json::{json, Value};

enum Product<'a> {
    Row(&'a crate::rows::RowInput),
    Projection(&'a crate::rows::UpdateAction),
    Insert(
        &'a executor::plan::write::WriteOperation,
        Option<&'a crate::write::RuleValues>,
    ),
}

fn also_output(
    access: &Access<'_>,
    table: &Relation,
    row: &[executor::plan::write::Assignment],
    origin: Option<&crate::write::RuleValues>,
    values: &[values::ScalarValue],
) -> Result<Vec<String>> {
    let resolver = access.resolver()?;
    let fields = origin
        .map(|v| {
            v.columns
                .iter()
                .enumerate()
                .map(|(i, id)| (*id, format!(r#""*VALUES*".column{}"#, i + 1)))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let mut output = Vec::new();
    for (slot, column) in table.codec().columns().iter().enumerate() {
        if column.visibility != catalog_types::ColumnVisibility::Visible {
            continue;
        }
        let oid = column.column_type.sql_type.oid();
        let term = if let Some((_, expr)) =
            origin.and_then(|o| o.assignments.iter().find(|(id, _)| *id == column.id))
        {
            assigned_value(resolver, "", &fields, oid, expr)?
        } else if let Some(assignment) = row.iter().find(|a| a.slot.0 == slot) {
            let executor::plan::write::WriteValue::Expression(expr) = &assignment.value else {
                return Err(sql_error::unsupported());
            };
            super::super::physical::assignment(access, expr, values)
                .ok_or_else(sql_error::unsupported)?
        } else {
            assigned_value(
                resolver,
                "",
                &fields,
                oid,
                table
                    .default_expression(slot)
                    .as_deref()
                    .unwrap_or(&Expr::Null),
            )?
        };
        output.push(term);
    }
    Ok(output)
}

enum Input<'a> {
    Source(Role, &'a Plan),
    Values,
    Returning(&'a Plan),
}

// Rule tests run against the image handed to the writer, after the
// input scan has applied its own predicates. NULL does not suppress a row.
struct RuleChecks {
    suppress_matches: bool,
    filter: Option<String>,
    condition: Option<String>,
    removed: Option<u64>,
    matched: Option<u64>,
}

impl RuleChecks {
    fn bind(
        access: &Access<'_>,
        plan: &WritePlan,
        terms: &crate::write::WriteTerms,
    ) -> Result<Option<Box<Self>>> {
        let suppress = terms
            .rules
            .as_ref()
            .map_or(&[][..], |r| r.suppress.as_slice());
        let predicate = terms
            .statement
            .as_ref()
            .and_then(|s| s.filter.as_ref())
            .and_then(|f| f.expr.as_ref().map(|expr| (f, expr)));
        if suppress.is_empty() && predicate.is_none() {
            return Ok(None);
        }
        let table = access.resolve(plan.target.table.stored()?)?;
        let test = |prior, expr: &scalar::PhysicalExpr| {
            super::super::Plan::rule_test(access, &table, prior, expr)
                .ok_or_else(sql_error::unsupported)
        };
        let mut filters = Vec::new();
        let mut condition = None;
        if let Some((filter, expr)) = predicate {
            let term = test(filter.old, expr)?;
            if filter.instead {
                filters.push(format!("({term} IS NOT TRUE)"));
            } else {
                condition = Some(term);
            }
        }
        for (prior, expr) in suppress {
            filters.push(format!("({} IS NOT TRUE)", test(*prior, expr)?));
        }
        Ok(Some(Box::new(Self {
            suppress_matches: predicate.is_some_and(|(f, _)| f.instead),
            filter: (!filters.is_empty()).then(|| and(&filters)),
            condition,
            removed: None,
            matched: None,
        })))
    }

    fn measure(&mut self, terms: &crate::write::WriteTerms) {
        let matches = terms.statement.as_ref().map_or(0, |s| s.matched.get());
        if self.condition.is_some() {
            self.matched = Some(matches);
        }
        if self.filter.is_some() {
            self.removed =
                Some(terms.suppressed.get() + if self.suppress_matches { matches } else { 0 });
        }
    }
}

pub(in crate::session) struct Modification {
    checks: Option<Box<RuleChecks>>,
    products: Vec<Modification>,
    original: Option<usize>,
    pub(in crate::session) replacement: Option<super::super::Plan>,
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

struct Leaf {
    name: String,
    schema: Option<String>,
    alias: String,
}

struct Outcome {
    elapsed: Option<[f64; 2]>,
    loops: u64,
    returned: usize,
    stats: InsertStats,
    rows_per_batch: f64,
    reads: Option<u64>,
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
            checks: None,
            products: vec![],
            original: Some(0),
            replacement: None,
            tuples: None,
            probes: Vec::new(),
        };
        Ok((action, read, origins.ok_or_else(sql_error::invalid_row)?))
    }

    pub(in crate::session) fn read_result(
        mut self,
        source: super::super::Plan,
        analysis: Option<(Option<u64>, Option<u64>)>,
    ) -> Self {
        self.sources.push(source);
        if let Some((skipped, reads)) = analysis {
            self.measured = Some(Outcome {
                elapsed: None,
                loops: 1,
                returned: 0,
                stats: InsertStats::default(),
                rows_per_batch: 0.,
                reads,
            });
            self.tuples = skipped.map(|n| [0, 0, 0, n]);
        }
        self
    }

    pub(in crate::session) fn merge(
        access: &Access<'_>,
        pair: &PairJoin,
        output: &[String],
        verbose: bool,
        display: &[values::ScalarValue],
        reads: Option<u64>,
    ) -> Result<Self> {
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
                rows_per_batch: 0.,
                reads,
            });
        }
        Ok(Self {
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
                access, pair, verbose, display,
            )?],
            checks: None,
            products: vec![],
            original: Some(0),
            replacement: None,
            tuples: merge,
            probes: super::super::Plan::merge_probes(pair, verbose),
            measured,
        })
    }

    pub(in crate::session) fn direct(
        access: &Access<'_>,
        plan: &WritePlan,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Result<Self> {
        Self::in_scope(access, plan, verbose, values, &mut Vec::new())
    }

    pub(in crate::session) fn in_scope(
        access: &Access<'_>,
        plan: &WritePlan,
        verbose: bool,
        values: &[values::ScalarValue],
        path: &mut Vec<(catalog::Oid, TriggerEvent)>,
    ) -> Result<Self> {
        if let Some(pair) = &plan.pair {
            return Self::merge(access, pair, plan.output(), verbose, values, None);
        }
        let mut action = Self::describe(access, plan, verbose, values)?;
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
        let terms = plan
            .target
            .terms
            .as_deref()
            .ok_or_else(sql_error::invalid_row)?;
        action.checks = RuleChecks::bind(access, plan, terms)?;
        if let Some(rules) = terms.rules.as_deref() {
            for rule in &rules.actions {
                let product = action.row_product(
                    access,
                    plan,
                    &rule.target,
                    Product::Row(&rule.input),
                    verbose,
                    values,
                )?;
                action.products.push(product);
            }
        }
        for projection in &plan.target.update_actions {
            let product = action.row_product(
                access,
                plan,
                &projection.target,
                Product::Projection(projection),
                verbose,
                values,
            )?;
            action.products.push(product);
        }
        for (index, (target, operation)) in plan.target.also.iter().enumerate() {
            let product = action.row_product(
                access,
                plan,
                target,
                Product::Insert(operation, terms.also_values.get(index)),
                verbose,
                values,
            )?;
            action.products.push(product);
        }
        if plan.redirect_insert {
            action.original = None;
        } else if action.operation != "Insert" {
            action.original = Some(action.products.len());
        }
        if let Some(trace) = &terms.statement {
            trace.describe(access, &mut action, path)?;
        }
        Ok(action)
    }

    pub(in crate::session) fn replace(
        &mut self,
        product: crate::session::write::Replacement,
        stats: Option<InsertStats>,
    ) -> Result<()> {
        use super::super::Plan;
        use crate::session::write::Replacement;
        self.replacement = Some(match product {
            Replacement::Command(plan) => plan,
            Replacement::Select(read, copies) => {
                let outer = if let Some(input) = self.sources.pop() {
                    input
                } else {
                    Plan::rule_values(self.multiple, std::mem::take(&mut self.assignments), stats)
                };
                outer.rule_select(read, copies)?
            }
        });
        Ok(())
    }

    pub(in crate::session) fn statement_products(
        &mut self,
        replaces: bool,
        after: bool,
        actions: Vec<Self>,
    ) {
        if replaces {
            self.original = None;
        } else if !after {
            self.original = Some(self.original.unwrap_or_default() + actions.len());
        }
        if after {
            self.products.extend(actions);
        } else {
            self.products.splice(0..0, actions);
        }
    }

    pub(in crate::session) fn skip(&mut self) {
        self.measured = Some(Outcome {
            elapsed: None,
            loops: 0,
            returned: 0,
            stats: Default::default(),
            rows_per_batch: 0.,
            reads: None,
        });
        for source in &mut self.sources {
            source.never_executed();
        }
        for product in &mut self.products {
            product.skip();
        }
    }

    pub(in crate::session) fn repeat_default(&mut self, next: Self) -> Result<()> {
        // Only INSERT DEFAULT VALUES repeats, once per matched source row.
        if self.operation != "Insert"
            || next.relation != self.relation
            || !next.products.is_empty()
            || !self.products.is_empty()
        {
            return Err(sql_error::unsupported());
        }
        let sample = next.measured.ok_or_else(sql_error::invalid_row)?;
        let total = self.measured.as_mut().ok_or_else(sql_error::invalid_row)?;
        total.loops += sample.loops;
        total.stats.inputs += sample.stats.inputs;
        total.stats.batches += sample.stats.batches;
        total.stats.inserted += sample.stats.inserted;
        total.rows_per_batch = total.stats.inputs as f64 / total.stats.batches.max(1) as f64;
        if let (Some(a), Some(b)) = (&mut total.reads, sample.reads) {
            *a += b;
        }
        Ok(())
    }

    fn row_product(
        &self,
        access: &Access<'_>,
        plan: &WritePlan,
        table: &Relation,
        rule: Product<'_>,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Result<Self> {
        use super::super::Plan;
        use crate::rows::RowInput;
        let terms = plan
            .target
            .terms
            .as_deref()
            .ok_or_else(sql_error::invalid_row)?;
        let observation = terms
            .row_metrics
            .get(self.products.len())
            .map_or(terms, |s| &s.input);
        let schema = verbose.then(|| {
            if table.is_temporary() {
                "pg_temp".to_owned()
            } else {
                table.schema_name.to_string()
            }
        });
        let mut sources = vec![];
        let mut assignments = Vec::new();
        if let Some(read) = &plan.source {
            let source = observation
                .source
                .as_ref()
                .ok_or_else(sql_error::invalid_row)?;
            sources.extend(source.describe(access, read, values)?);
        }
        let scan = |source: &Relation| {
            Plan::write_scan(
                access,
                plan,
                source,
                self.alias.as_deref().unwrap_or(&source.name),
                verbose,
                values,
            )
            .ok_or_else(sql_error::unsupported)
        };
        let mut operation = "Insert";
        match rule {
            Product::Row(RowInput::Delete { slot, key, .. }) => {
                if plan.source.is_some() {
                    return Err(sql_error::unsupported());
                }
                let source = access.resolve(plan.target.table.stored()?)?;
                let input = scan(&source)?
                    .row_delete(
                        access,
                        &source,
                        table,
                        *slot,
                        key,
                        plan.target.delete_key,
                        verbose,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                sources.push(input);
                operation = "Delete";
            }
            Product::Row(RowInput::Rule { fields, .. }) => {
                let source = access.resolve(plan.target.table.stored()?)?;
                if let Some(input) = sources.first_mut().filter(|_| verbose) {
                    input.rule_projection(access, &source, &plan.target.operation, fields)?;
                } else if verbose && plan.source.is_none() {
                    assignments = Plan::row_fields(access, &source, fields, &self.assignments)
                        .ok_or_else(sql_error::unsupported)?;
                }
                if plan.event() != TriggerEvent::Insert && plan.source.is_none() {
                    sources.push(scan(&source)?);
                }
            }
            Product::Projection(projection) | Product::Row(RowInput::Projection(projection)) => {
                if verbose {
                    assignments = Plan::update_fields(access, plan, projection, values)?;
                }
                if plan.source.is_none() {
                    match &plan.target.table {
                        ModifyTarget::Table(id) => sources.push(scan(&access.resolve(id)?)?),
                        ModifyTarget::View(_) if terms.row_metrics.is_empty() => {
                            sources.push(Plan::view_cursor(access, plan, terms, verbose, values)?)
                        }
                        ModifyTarget::View(_) => (),
                    }
                }
            }
            Product::Insert(operation, origin) => {
                let executor::plan::write::WriteOperation::Insert { rows, .. } = operation else {
                    return Err(sql_error::invalid_row());
                };
                if let Some(input) = sources.first_mut().filter(|_| verbose) {
                    input.insert_projection(access, operation)?;
                } else if let Some(row) = rows.first().filter(|_| verbose && plan.source.is_none())
                {
                    assignments = also_output(access, table, row, origin, values)?;
                }
            }
        }
        if verbose && plan.source.is_none() && operation == "Insert" {
            if let Some(input) = sources.first_mut() {
                input.row_projection(std::mem::take(&mut assignments))?;
            }
        }
        Ok(Self {
            operation,
            relation: table.name.clone(),
            schema,
            alias: None,
            targets: vec![],
            output: vec![],
            conflict: None,
            multiple: self.multiple,
            assignments,
            sources,
            returning: None,
            measured: None,
            checks: None,
            products: vec![],
            original: Some(0),
            replacement: None,
            tuples: None,
            probes: vec![],
        })
    }

    pub(super) fn describe(
        access: &Access<'_>,
        plan: &WritePlan,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Result<Self> {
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
        if let Some(join) = &plan.target.delete_join {
            let table = table.ok_or_else(sql_error::invalid_row)?;
            let terms = plan
                .target
                .terms
                .as_deref()
                .ok_or_else(sql_error::invalid_row)?;
            let action = terms
                .rules
                .as_ref()
                .and_then(|r| r.key_update.as_ref())
                .ok_or_else(sql_error::invalid_row)?;
            let source =
                super::super::Plan::rule_join(access, &table, plan, join, action, verbose, values)
                    .ok_or_else(sql_error::unsupported)?;
            if join.inherited {
                targets.push(Leaf {
                    name: relation.clone(),
                    schema: schema.clone(),
                    alias: join.target.clone(),
                });
            }
            return Ok(Self {
                operation: "Update",
                alias: (!join.inherited && join.target != relation).then(|| join.target.clone()),
                relation,
                schema,
                targets,
                output,
                sources: vec![source],
                returning,
                conflict: None,
                multiple: false,
                assignments: vec![],
                measured: None,
                checks: None,
                products: vec![],
                original: Some(0),
                replacement: None,
                tuples: None,
                probes: vec![],
            });
        }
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
        use executor::plan::write::WriteOperation;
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
                    let (relation, schema, alias) = if join.action.is_some() {
                        let table = &join.left;
                        let schema = verbose.then(|| {
                            if table.is_temporary() {
                                "pg_temp".to_owned()
                            } else {
                                table.schema_name.to_string()
                            }
                        });
                        if join.inherited {
                            targets.push(Leaf {
                                name: table.name.clone(),
                                schema: schema.clone(),
                                alias: format!("{}_1", table.name),
                            });
                        }
                        (table.name.clone(), schema, None)
                    } else {
                        (relation, schema, terms.alias.clone())
                    };
                    return Ok(Self {
                        operation,
                        alias,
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
                        checks: None,
                        products: vec![],
                        original: Some(0),
                        replacement: None,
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
                                        Some(executor::plan::write::WriteValue::Expression(expr)),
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
                    checks: None,
                    products: vec![],
                    original: Some(0),
                    replacement: None,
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
                checks: None,
                products: vec![],
                original: Some(0),
                replacement: None,
                tuples: None,
                probes: Vec::new(),
            });
        }
        let table = table.ok_or_else(sql_error::invalid_row)?;
        let rows = match &plan.target.operation {
            WriteOperation::Insert { rows, .. } => rows,
            WriteOperation::Update { .. } | WriteOperation::Delete(_) => {
                let update = plan
                    .target
                    .terms
                    .as_ref()
                    .and_then(|t| t.rules.as_ref().and_then(|r| r.key_update.as_ref()));
                let operation = if update.is_some() {
                    "Update"
                } else {
                    operation
                };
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
                    let mut scan = super::super::Plan::write_scan(
                        access,
                        plan,
                        &table,
                        alias.as_deref().unwrap_or(&table.name),
                        verbose,
                        values,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                    if let Some(action) = update.filter(|_| verbose) {
                        scan.rule_assignments(access, &table, action, values)
                            .ok_or_else(sql_error::unsupported)?;
                    }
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
                    checks: None,
                    products: vec![],
                    original: Some(0),
                    replacement: None,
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
                        if let executor::plan::write::WriteValue::Expression(expr) =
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
        let mut probes = Self::conflict_probes(access, plan, verbose, values, false)?;
        if let Some(action) = terms.rules.as_ref().and_then(|r| r.key_update.as_ref()) {
            let input = super::super::Plan::insert_rule_probe(access, &table, action, verbose)
                .ok_or_else(sql_error::unsupported)?;
            let update = Self {
                operation: "Update",
                relation: table.name.clone(),
                schema: schema.clone(),
                alias: None,
                targets: vec![],
                output: vec![],
                conflict: None,
                multiple: false,
                assignments: vec![],
                sources: vec![input],
                returning: None,
                measured: None,
                checks: None,
                products: vec![],
                original: Some(0),
                replacement: None,
                tuples: None,
                probes: vec![],
            };
            probes.push((
                super::super::physical::SubplanName::rule_update(),
                super::super::Plan::modification(update),
            ));
        }
        Ok(Self {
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
            checks: None,
            products: vec![],
            original: Some(0),
            replacement: None,
            tuples: None,
            probes,
            returning,
            sources: source.into_iter().collect(),
        })
    }

    // A rewrite may run several actions, so never charge that whole interval
    // to a single product or to the replaced original.
    pub(in crate::session) fn completed(mut self, elapsed: Option<[std::time::Duration; 2]>) -> Self {
        if self.original.is_some() && self.products.is_empty() && self.replacement.is_none() {
            if let Some(outcome) = &mut self.measured {
                outcome.elapsed = elapsed.map(|times| times.map(|t| t.as_nanos() as f64 / 1_000_000.0));
            }
        }
        self
    }

    pub(in crate::session) fn analyzed(
        self,
        definitions: Vec<(String, super::super::Plan)>,
        json: bool,
        summary: Option<&super::super::Summary>,
    ) -> Result<QueryRows> {
        if summary.is_none() || (definitions.is_empty() && (self.original.is_none() || !self.products.is_empty())) {
            return self.with_definitions(definitions, json);
        }
        super::super::Plan::modification(self)
            .with_definitions(definitions)
            .analyzed(json, None, summary)
    }

    pub(in crate::session) fn with_definitions(
        self,
        definitions: Vec<(String, super::super::Plan)>,
        json: bool,
    ) -> Result<QueryRows> {
        if definitions.is_empty() && self.replacement.is_none() {
            return self.rows(json);
        }
        let plan = super::super::Plan::modification(self).with_definitions(definitions);
        plan.rows(json)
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
        reads: Option<u64>,
    ) -> Result<Self> {
        let terms = plan
            .target
            .terms
            .as_deref()
            .ok_or_else(sql_error::invalid_row)?;
        if let Some(checks) = &mut self.checks {
            checks.measure(terms);
        }
        if let Some(replacement) = terms.statement.as_ref().and_then(|t| t.replacement.take()) {
            if let Some(source) = &terms.source {
                self.sources.push(source.take()?);
            }
            self.replace(replacement, Some(terms.insert.get()))?;
            return Ok(self);
        }
        if plan.redirect_insert {
            self.measure_products(access, plan, terms, verbose, display)?;
            return Ok(self);
        }
        if self.original.is_none() {
            if let Some(trace) = &terms.statement {
                self.products.extend(trace.observed.take());
            }
            return Ok(self);
        }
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
        } else if let Some(metrics) = &terms.rule_metrics {
            self.sources
                .first_mut()
                .ok_or_else(sql_error::invalid_row)?
                .measure_rule(metrics.get(), terms.images.get())?;
        } else if let Some(scan) = self.sources.first_mut() {
            scan.measure_images(plan)?;
        }
        self.probes
            .extend(Self::conflict_probes(access, plan, verbose, display, true)?);
        self.returning = plan.measured_returning()?;
        let stats = terms.insert.get();
        if let Some(trace) = &terms.insert_rule {
            // The executor rejects an ON CONFLICT arbiter combined with
            // this rule. Its one lookup is the only conditional child.
            let [(_, probe)] = self.probes.as_mut_slice() else {
                return Err(sql_error::invalid_row());
            };
            let rule = trace.get();
            probe.measure_insert_rule(rule)?;
            let skipped = rule
                .hits
                .checked_sub(rule.updated)
                .ok_or_else(sql_error::invalid_row)?;
            self.tuples = Some([stats.inserted, rule.updated, 0, skipped]);
        }
        if let Some(filters) = &terms.view_filters {
            self.probes.extend(filters.describe(access, verbose, true)?);
        }
        self.measure_products(access, plan, terms, verbose, display)?;
        if let Some(trace) = &terms.statement {
            self.statement_products(false, trace.after, trace.observed.take());
        }
        self.measured = Some(Outcome {
            elapsed: None,
            loops: 1,
            returned,
            rows_per_batch: stats.inputs as f64 / stats.batches.max(1) as f64,
            stats,
            reads,
        });
        Ok(self)
    }

    fn measure_products(
        &mut self,
        access: &Access<'_>,
        plan: &WritePlan,
        terms: &crate::write::WriteTerms,
        verbose: bool,
        display: &[values::ScalarValue],
    ) -> Result<()> {
        if self.products.len() != terms.row_metrics.len() {
            return Err(sql_error::invalid_row());
        }
        let first_insert = self
            .products
            .len()
            .checked_sub(plan.target.also.len())
            .ok_or_else(sql_error::invalid_row)?;
        for (index, (action, sample)) in
            self.products.iter_mut().zip(&terms.row_metrics).enumerate()
        {
            if let Some(input) = &sample.input.source {
                let mut source = input.take()?;
                if verbose && index >= first_insert {
                    source.insert_projection(access, &plan.target.also[index - first_insert].1)?;
                }
                action.sources.push(source);
            } else if sample.input.view_input.is_some() {
                let mut input =
                    super::super::Plan::view_cursor(access, plan, &sample.input, verbose, display)?;
                if verbose {
                    input.row_projection(std::mem::take(&mut action.assignments))?;
                }
                action.sources.push(input);
            } else if let Some(input) = action.sources.first_mut() {
                input.measure_product(sample)?;
            }
            let stats = sample.input.insert.get();
            action.measured = Some(Outcome {
                elapsed: None,
                loops: 1,
                returned: 0,
                rows_per_batch: stats.inputs as f64 / stats.batches.max(1) as f64,
                stats,
                reads: None,
            });
        }
        Ok(())
    }

    // Nested commands can have a single unconditional replacement. Its
    // target and input are the root seen by the enclosing CTE.
    pub(in crate::session::explain) fn into_single(mut self) -> Self {
        while self.original.is_none() && self.replacement.is_none() && self.products.len() == 1 {
            self = self.products.pop().unwrap();
        }
        self
    }

    pub(in crate::session::explain) fn measure_probe(
        &mut self,
        stats: crate::write::InsertRuleStats,
    ) -> Result<()> {
        let [scan] = self.sources.as_mut_slice() else {
            return Err(sql_error::invalid_row());
        };
        scan.measure_probe(super::super::physical::Runtime::observed(
            stats.probes,
            stats.hits,
            None,
        ))?;
        self.measured = Some(Outcome {
            elapsed: None,
            loops: stats.probes,
            returned: 0,
            stats: InsertStats::default(),
            rows_per_batch: 0.,
            reads: None,
        });
        Ok(())
    }

    fn ordered<'a>(&'a self, actions: &mut Vec<&'a Self>) {
        let (before, after) = self
            .products
            .split_at(self.original.unwrap_or(self.products.len()));
        for product in before {
            product.ordered(actions);
        }
        if self.original.is_some() || self.replacement.is_some() {
            actions.push(self);
        }
        for product in after {
            product.ordered(actions);
        }
    }

    pub(in crate::session) fn rows(&self, json: bool) -> Result<QueryRows> {
        if self.original.is_none() || !self.products.is_empty() {
            let mut actions = vec![];
            self.ordered(&mut actions);
            if actions.is_empty() && !json {
                return Ok(Tree::node("Query rewrites to nothing").rows());
            }
            if json {
                return super::super::json_plan::documents(actions.into_iter().map(Self::object));
            }
            let mut lines = Vec::new();
            for action in actions {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.extend(action.text().0);
            }
            return Ok(Tree(lines).rows());
        }
        if json {
            if let Some(plan) = &self.replacement {
                return super::super::json_output(plan.json(), None);
            }
            self.json_tree().rows()
        } else {
            Ok(self.text().rows())
        }
    }

    fn output(&self) -> &[String] {
        self.returning
            .as_ref()
            .map_or(&self.output, |plan| plan.returning_output())
    }

    // Initializers precede the write source. Per-row probes follow it,
    // then RETURNING runs on the rows the writer accepted.
    fn inputs(&self) -> impl Iterator<Item = Input<'_>> {
        let probes = |init: bool| {
            self.probes
                .iter()
                .filter(move |(name, _)| name.is_init() == init)
                .map(|(name, plan)| Input::Source(Role::Attached(*name), plan))
        };
        let sources = self.sources.iter().map(|source| {
            let role = if self.sources.len() == 1 {
                Role::Outer
            } else {
                Role::Member
            };
            Input::Source(role, source)
        });
        probes(true)
            .chain(sources)
            .chain(self.sources.is_empty().then_some(Input::Values))
            .chain(probes(false))
            .chain(self.returning.as_ref().map(Input::Returning))
    }

    fn header(&self) -> Tree {
        let mut label = quote(self.relation.clone());
        if let Some(schema) = &self.schema {
            label = format!("{}.{label}", quote(schema.clone()));
        }
        if let Some(alias) = &self.alias {
            label.push_str(&format!(" {}", quote(alias.clone())));
        }
        if let Some(outcome) = &self.measured {
            if outcome.loops == 0 {
                label.push_str(" (never executed)");
            } else {
                label.push_str(" (actual ");
                if let Some([startup, total]) = outcome.elapsed {
                    label.push_str(&format!("time={startup:.3}..{total:.3} "));
                }
                label.push_str(&format!(
                    "rows={}.00 loops={})",
                    outcome.returned, outcome.loops
                ));
            }
        }
        let mut root = Tree::node(format!("{} on {label}", self.operation));
        if !self.output().is_empty() {
            root.detail(format!("Output: {}", self.output().join(", ")));
        }
        for leaf in &self.targets {
            let name = quote(leaf.name.clone());
            let relation = match &leaf.schema {
                Some(schema) => format!("{}.{name}", quote(schema.clone())),
                None => name,
            };
            root.detail(format!(
                "{} on {relation} {}",
                self.operation,
                quote(leaf.alias.clone())
            ));
        }
        if let Some(checks) = &self.checks {
            if let Some(condition) = &checks.condition {
                root.detail(format!("Rule Condition: {condition}"));
            }
            if let Some(count) = checks.matched {
                root.detail(format!("Rows Matching Rule: {count}"));
            }
            if let Some(filter) = &checks.filter {
                root.detail(format!("Filter: {filter}"));
            }
            if let Some(count) = checks.removed.filter(|&n| n != 0) {
                root.detail(format!("Rows Removed by Filter: {count}"));
            }
        }
        if let Some(info) = &self.conflict {
            root.detail(format!("Conflict Resolution: {}", info.action));
            if !info.arbiters.is_empty() {
                let names = info.arbiters.iter().cloned().map(quote).collect::<Vec<_>>();
                root.detail(format!("Conflict Arbiter Indexes: {}", names.join(", ")));
            }
            if let Some(filter) = &info.filter {
                root.detail(format!("Conflict Filter: {filter}"));
            }
            if let Some(outcome) = &self.measured {
                let stats = outcome.stats;
                if stats.rejected > 0 {
                    root.detail(format!(
                        "Rows Removed by Conflict Filter: {}",
                        stats.rejected
                    ));
                }
                root.detail(format!("Tuples Inserted: {}", stats.inserted));
                root.detail(format!("Conflicting Tuples: {}", stats.conflicts));
            }
        }
        if let Some(counts) = self.tuples {
            let actions = ["inserted", "updated", "deleted", "skipped"]
                .into_iter()
                .zip(counts)
                .filter(|(_, n)| *n != 0)
                .map(|(name, n)| format!("{name}={n}"))
                .collect::<Vec<_>>();
            if !actions.is_empty() {
                root.detail(format!("Tuples: {}", actions.join(" ")));
            }
        }
        root
    }

    fn values_text(&self) -> Tree {
        let mut input = if self.multiple {
            r#"Values Scan on "*VALUES*""#.to_owned()
        } else {
            "Result".to_owned()
        };
        if let Some(outcome) = &self.measured {
            let stats = outcome.stats;
            if stats.batches == 0 {
                input.push_str(" (never executed)");
            } else {
                input.push_str(&format!(
                    " (actual rows={:.2} loops={})",
                    outcome.rows_per_batch, stats.batches
                ));
            }
        }
        let mut child = Tree::node(input);
        if !self.assignments.is_empty() {
            child.detail(format!("Output: {}", self.assignments.join(", ")));
        }
        child
    }

    fn text(&self) -> Tree {
        if let Some(plan) = &self.replacement {
            return Tree(plan.text());
        }
        Tree(self.lines(Vec::new()))
    }

    pub(in crate::session::explain) fn lines(
        &self,
        definitions: Vec<(String, Vec<String>)>,
    ) -> Vec<String> {
        let mut root = self.header();
        for (title, lines) in definitions {
            root.subplan(&title, &Tree(lines));
        }
        for input in self.inputs() {
            match input {
                Input::Source(role, plan) => {
                    let tree = Tree(plan.text());
                    if let Some(title) = role.title() {
                        root.subplan(&title, &tree);
                    } else {
                        root.child(tree);
                    }
                }
                Input::Values => root.child(self.values_text()),
                Input::Returning(plan) => root.0.extend(plan.returning_text()),
            }
        }
        root.0
    }

    fn json_header(&self) -> PlanNode {
        let mut root = PlanNode::new("ModifyTable", "Operation", self.operation);
        if let Some(schema) = &self.schema {
            root.add("Schema", schema.clone());
        }
        root.add("Relation Name", self.relation.as_str());
        root.add(
            "Alias",
            self.alias.as_ref().unwrap_or(&self.relation).as_str(),
        );
        root.add("Disabled", false);
        if let Some(counts) = self.tuples {
            for (key, n) in [
                "Tuples Inserted",
                "Tuples Updated",
                "Tuples Deleted",
                "Tuples Skipped",
            ]
            .into_iter()
            .zip(counts)
            {
                root.add(key, n);
            }
        }
        if !self.targets.is_empty() {
            let targets = self
                .targets
                .iter()
                .map(|leaf| {
                    let mut target = json!({"Relation Name":leaf.name, "Alias":leaf.alias});
                    if let Some(schema) = &leaf.schema {
                        target["Schema"] = json!(schema);
                    }
                    target
                })
                .collect();
            root.add("Target Tables", Value::Array(targets));
        }
        if let Some(outcome) = &self.measured {
            if let Some([startup, total]) = outcome.elapsed {
                root.add("Actual Startup Time", startup);
                root.add("Actual Total Time", total);
            }
            root.add("Actual Rows", outcome.returned);
            root.add("Actual Loops", outcome.loops);
            if let Some(reads) = outcome.reads {
                root.add("Shared Read Blocks", reads);
            }
        }
        if !self.output().is_empty() {
            root.add("Output", json!(self.output()));
        }
        if let Some(checks) = &self.checks {
            if let Some(condition) = &checks.condition {
                root.add("Rule Condition", condition.as_str());
            }
            if let Some(count) = checks.matched {
                root.add("Rows Matching Rule", count);
            }
            if let Some(filter) = &checks.filter {
                root.add("Filter", filter.as_str());
            }
            if let Some(count) = checks.removed {
                root.add("Rows Removed by Filter", count);
            }
        }
        if let Some(info) = &self.conflict {
            root.add("Conflict Resolution", info.action);
            if !info.arbiters.is_empty() {
                root.add("Conflict Arbiter Indexes", json!(info.arbiters));
            }
            if let Some(filter) = &info.filter {
                root.add("Conflict Filter", filter.as_str());
            }
            if let Some(outcome) = &self.measured {
                let stats = outcome.stats;
                if info.filter.is_some() {
                    root.add("Rows Removed by Conflict Filter", stats.rejected);
                }
                root.add("Tuples Inserted", stats.inserted);
                root.add("Conflicting Tuples", stats.conflicts);
            }
        }
        root
    }

    pub(in crate::session::explain) fn object(&self) -> Value {
        if let Some(plan) = &self.replacement {
            return plan.json();
        }
        self.json_tree().object()
    }

    fn json_tree(&self) -> PlanNode {
        let mut root = self.json_header();
        for input in self.inputs() {
            match input {
                Input::Source(role, plan) => root.child(role.annotate(plan.json())),
                Input::Values => root.inline(self.values_input()),
                Input::Returning(plan) => {
                    for child in plan.returning_json() {
                        root.child(child);
                    }
                }
            }
        }
        root
    }

    fn values_input(&self) -> PlanNode {
        let kind = if self.multiple {
            "Values Scan"
        } else {
            "Result"
        };
        let mut input = PlanNode::new(kind, "Parent Relationship", "Outer");
        if self.multiple {
            input.add("Alias", "*VALUES*");
        }
        input.add("Disabled", false);
        if let Some(outcome) = &self.measured {
            let stats = outcome.stats;
            input.add("Actual Rows", outcome.rows_per_batch);
            input.add("Actual Loops", stats.batches);
        }
        if !self.assignments.is_empty() {
            input.add("Output", json!(self.assignments));
        }
        input
    }
}

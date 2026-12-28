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

//! A write cursor reads full OLD images in storage order. Its lookup
//! key is chosen by StatementRows::visit, independently of SELECT paths.
use super::*;
use crate::session::write::WritePlan;
use physical_plan::write::{WriteOperation, WriteValue};
use sql_types::postgres::identifier::quote;

pub(super) fn slots(table: &catalog::Relation, qualifier: Option<&str>) -> Slots {
    table
        .codec()
        .columns()
        .iter()
        .map(|column| {
            if column.visibility != catalog_types::ColumnVisibility::Visible {
                return None;
            }
            let field = quote(std::str::from_utf8(&column.name).ok()?.to_owned());
            Some(Label::Plain(match qualifier {
                Some(alias) => format!("{}.{field}", quote(alias.to_owned())),
                None => field,
            }))
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(in crate::session::explain) struct ConflictParameters<'a> {
    pub excluded: &'a [String],
    pub external: usize,
    pub values: &'a [values::ScalarValue],
    pub before: Option<(usize, &'a [String])>,
}

impl ConflictParameters<'_> {
    pub(super) fn resolve(
        &self,
        access: &Access<'_>,
        slot: usize,
        ty: &sql_types::SqlType,
    ) -> Option<String> {
        if let Some(field) = self.excluded.get(slot) {
            return Some(field.clone());
        }
        if let Some((offset, fields)) = self.before {
            if let Some(index) = slot.checked_sub(offset) {
                return fields.get(index).cloned();
            }
        }
        let index = slot.checked_sub(self.external)?;
        match self.values.get(index) {
            Some(value) => Some(expressions::constant(access, value, ty)?.text()?.to_owned()),
            None => Some(format!("${}", index + 1)),
        }
    }
}

pub(in crate::session::explain) fn conflict_filter(
    base: &super::super::Access<'_>,
    table: &catalog::Relation,
    alias: &str,
    terms: &crate::session::write::ConflictTerms<'_>,
    excluded: &[String],
    values: &[values::ScalarValue],
) -> Option<Vec<String>> {
    use physical_expr::PhysicalExprKind::{And, IsNotNull, IsNull};
    let access = Access {
        base,
        parameters: Parameters::Conflict(ConflictParameters {
            excluded,
            external: excluded.len() + terms.expression_keys,
            values,
            before: None,
        }),
    };
    let fields = slots(table, Some(alias));
    let term = |expr: &physical_expr::PhysicalExpr| expressions::term(&access, expr, &fields, None, 0);
    // Whole rows and explicit ROW constructors both lower to a conjunction
    // of field tests. Only an expanded image has a whole-row name.
    if let (Some(image), [guard]) = (terms.image, terms.guard) {
        if let And(fields) = guard.kind() {
            let test = match fields.first()?.kind() {
                IsNull(_) if fields.iter().all(|f| matches!(f.kind(), IsNull(_))) => "IS NULL",
                IsNotNull(_) if fields.iter().all(|f| matches!(f.kind(), IsNotNull(_))) => {
                    "IS NOT NULL"
                }
                _ => return None,
            };
            let row = match image {
                parser::ConflictImage::Excluded => "excluded".to_owned(),
                parser::ConflictImage::Target => quote(alias.to_owned()),
            };
            return Some(vec![format!("({row}.* {test})")]);
        }
    }
    terms.guard.iter().map(|expr| term(expr)).collect()
}

impl Plan {
    pub(in crate::session) fn with_gate(mut self, test: Option<&str>, rows: Option<u64>) -> Self {
        if let Some(test) = test {
            let child = Id(self.steps.len() - 1);
            self.steps.push(Step {
                op: Operator::Gate(test.to_owned()),
                children: vec![Edge {
                    child,
                    role: Role::Outer,
                }],
                output: self.steps[child.0].output.clone(),
                filter: Vec::new(),
                runtime: rows.map_or(Runtime::NotRequested, |n| Runtime::measured(n, 1, None)),
                estimate: None,
                memory: Default::default(),
                io: None,
                workers: Vec::new(),
                fallbacks: 0,
            });
        }
        self
    }

    pub(in crate::session::explain) fn conflict_projection(
        base: &super::super::Access<'_>,
        projection: &crate::session::write::ConflictProjection,
        verbose: bool,
        table: &catalog::Relation,
        alias: &str,
        params: ConflictParameters<'_>,
    ) -> error::Result<Self> {
        let observation = projection
            .observation
            .as_ref()
            .ok_or_else(sql_error::invalid_row)?;
        let fields = slots(table, Some(alias));
        let before = projection
            .slots
            .iter()
            .map(|&i| fields.get(i)?.as_ref()?.text().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(sql_error::invalid_row)?;
        let parameters = Parameters::Conflict(ConflictParameters {
            before: Some((observation.image_offset, &before)),
            ..params
        });
        let mut description = Description::build(
            base,
            &projection.read,
            &observation.origins,
            verbose,
            parameters,
        )
        .ok_or_else(sql_error::unsupported)?;
        if let Some(metrics) = &observation.metrics {
            description.attach(metrics);
        }
        Ok(description.finish())
    }

    pub(in crate::session::explain) fn conflict_guard(
        base: &super::super::Access<'_>,
        probe: &crate::session::write::exists::Exists,
        verbose: bool,
        params: ConflictParameters<'_>,
    ) -> error::Result<Self> {
        use crate::session::write::exists::Path;
        match &probe.path {
            Path::Query {
                read,
                origins,
                metrics,
            } => {
                let origins = origins.as_ref().ok_or_else(sql_error::invalid_row)?;
                let mut description =
                    Description::build(base, read, origins, verbose, Parameters::Conflict(params))
                        .ok_or_else(sql_error::unsupported)?;
                if let Some(metrics) = metrics {
                    description.attach(metrics);
                }
                Ok(description.finish())
            }
            Path::Prefix {
                index,
                parameter,
                stats,
            } => {
                let table =
                    base.resolve(probe.table.as_ref().ok_or_else(sql_error::invalid_row)?)?;
                let key = table
                    .indexes()
                    .iter()
                    .find(|key| key.oid == *index)
                    .ok_or_else(sql_error::invalid_row)?;
                let target = table.index_target(*index)?;
                let Some(row_store::KeyPart::Column(slot, _)) = target.parts.first() else {
                    return Err(sql_error::invalid_row());
                };
                let alias =
                    std::str::from_utf8(probe.alias.as_deref().unwrap_or(table.name.as_bytes()))?;
                let names = slots(&table, verbose.then_some(alias));
                let field = names
                    .get(*slot)
                    .and_then(Option::as_ref)
                    .and_then(Label::text)
                    .ok_or_else(sql_error::invalid_row)?;
                let access = Access {
                    base,
                    parameters: Parameters::Conflict(params),
                };
                let ty = &table.codec().columns()[*slot].column_type.sql_type;
                let value = params
                    .resolve(&access, *parameter, ty)
                    .ok_or_else(sql_error::invalid_row)?;
                let index = Index {
                    name: std::str::from_utf8(&key.name)?.to_owned(),
                    covering: true,
                    condition: Some(format!("({field} = {value})")),
                    ..Default::default()
                };
                let runtime = match stats.as_ref().map(|s| s.get()) {
                    None => Runtime::NotRequested,
                    Some(s) if s.loops == 0 => Runtime::NeverExecuted,
                    Some(s) => Runtime::measured(s.rows, s.loops, None),
                };
                let op = Operator::Scan {
                    path: TablePath::Sequential,
                    name: table.name.clone(),
                    alias: alias.to_owned(),
                    schema: verbose.then(|| {
                        if table.is_temporary() {
                            "pg_temp".into()
                        } else {
                            table.schema_name.to_string()
                        }
                    }),
                    index: Some(index),
                    parallel: false,
                    disabled: false,
                };
                Ok(Self {
                    steps: vec![Step {
                        op,
                        runtime,
                        output: vec![],
                        filter: vec![],
                        children: vec![],
                        estimate: None,
                        memory: Default::default(),
                        io: None,
                        workers: Vec::new(),
                        fallbacks: 0,
                    }],
                })
            }
        }
    }

    pub(in crate::session::explain) fn view_scan(
        table: &catalog::Relation,
        alias: &str,
        verbose: bool,
        output: Vec<String>,
        filter: Vec<String>,
        runtime: Runtime,
        io: Option<executor::ScanIo>,
    ) -> Self {
        let op = Operator::Scan {
            path: TablePath::Sequential,
            name: table.name.clone(),
            alias: alias.to_owned(),
            schema: verbose.then(|| {
                if table.is_temporary() {
                    "pg_temp".into()
                } else {
                    table.schema_name.to_string()
                }
            }),
            index: None,
            parallel: false,
            disabled: false,
        };
        Self {
            steps: vec![Step {
                op,
                output: if verbose { output } else { Vec::new() },
                children: Vec::new(),
                filter,
                runtime,
                estimate: None,
                memory: Default::default(),
                io,
                workers: Vec::new(),
                fallbacks: 0,
            }],
        }
    }

    pub(in crate::session::explain) fn hash_inputs(
        probe: Self,
        build: Self,
        key: (&str, &str),
        output: Vec<String>,
        filter: Vec<String>,
        hashed: Runtime,
        runtime: Runtime,
    ) -> Self {
        let mut plan = Self { steps: Vec::new() };
        let outer = probe.append(&mut plan.steps);
        let inner = build.append(&mut plan.steps);
        let hash = plan.step(
            Operator::Hash,
            vec![Edge {
                child: inner,
                role: Role::Outer,
            }],
            plan.steps[inner.0].output.clone(),
            hashed,
        );
        let op = Operator::Join {
            kind: "Inner",
            algorithm: Algorithm::Hash(vec![format!("({} = {})", key.0, key.1)]),
            unique: false,
            disabled: false,
            residual: vec![],
            prefilter: None,
            rejected: None,
        };
        let id = plan.step(
            op,
            vec![
                Edge {
                    child: outer,
                    role: Role::Outer,
                },
                Edge {
                    child: hash,
                    role: Role::Inner,
                },
            ],
            output,
            runtime,
        );
        plan.steps[id.0].filter = filter;
        plan
    }

    pub(in crate::session::explain) fn view_cursor(
        base: &super::super::Access<'_>,
        plan: &WritePlan,
        terms: &crate::write::WriteTerms,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> error::Result<Self> {
        let crate::write::ModifyTarget::View(view) = &plan.target.table else {
            return Err(sql_error::invalid_row());
        };
        let input = terms
            .view_input
            .as_ref()
            .ok_or_else(sql_error::unsupported)?;
        let mut source = input
            .origins
            .describe(base, &input.plan, verbose)
            .ok_or_else(sql_error::unsupported)?;
        let (rows, assignments) = match &plan.target.operation {
            WriteOperation::Update { rows, assignments, .. } => (rows, assignments.as_slice()),
            WriteOperation::Delete(rows) => (rows, &[][..]),
            WriteOperation::Insert { .. } => return Err(sql_error::invalid_row()),
        };
        let alias = plan
            .target
            .terms
            .as_ref()
            .and_then(|t| t.alias.as_ref())
            .unwrap_or(&view.name);
        let access = Access {
            base,
            parameters: Parameters::Values(values),
        };
        let names = view
            .metadata
            .columns
            .iter()
            .map(|col| {
                let name = quote(std::str::from_utf8(&col.name)?.to_owned());
                Ok(Some(Label::Plain(if verbose {
                    format!("{}.{name}", quote(alias.clone()))
                } else {
                    name
                })))
            })
            .collect::<error::Result<Slots>>()?;
        let filter = rows
            .condition
            .iter()
            .map(|term| expressions::term(&access, term, &names, None, 0))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(sql_error::unsupported)?;
        let mut output = Vec::new();
        if verbose {
            for assignment in assignments {
                let WriteValue::Expression(expr) = &assignment.value else {
                    return Err(sql_error::unsupported());
                };
                output.push(
                    assignment_term(&access, expr, &names).ok_or_else(sql_error::unsupported)?,
                );
            }
            // The trigger is passed the original view row as OLD.
            output.push(format!("{}.*", quote(alias.clone())));
        }
        let runtime = if let Some(metrics) = &input.metrics {
            source.attach(metrics);
            let stats = terms.images.get();
            if stats.loops == 0 {
                Runtime::NeverExecuted
            } else {
                Runtime::measured(
                    stats.rows,
                    stats.loops,
                    (!filter.is_empty()).then_some(stats.removed),
                )
            }
        } else {
            Runtime::NotRequested
        };
        let mut steps = Vec::new();
        let child = source.finish().append(&mut steps);
        steps.push(Step {
            op: Operator::Subquery(alias.clone()),
            filter,
            output,
            runtime,
            children: vec![Edge {
                child,
                role: Role::Outer,
            }],
            estimate: None,
            memory: Default::default(),
            io: None,
            workers: Vec::new(),
            fallbacks: 0,
        });
        Ok(Self { steps })
    }

    pub(in crate::session) fn write_scan(
        base: &super::super::Access<'_>,
        plan: &WritePlan,
        table: &catalog::Relation,
        alias: &str,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Option<Self> {
        let family = plan.target.terms.as_ref()?.inheritance_range.is_some()
            || !plan.children.is_empty()
            || table.is_partitioned();
        let mut steps = Vec::new();
        let mut children = Vec::new();
        for target in std::iter::once(&plan.target).chain(&plan.children) {
            let storage = base.resolve(target.table.stored().ok()?).ok()?;
            // Partition cursors deliver the root row layout. Inheritance
            // has a separately compiled operation for each child layout.
            for leaf in crate::rows::write::scan_leaves(&storage, target.scan_slots.as_deref()) {
                let range = if family {
                    format!("{alias}_{}", children.len() + 1)
                } else {
                    alias.to_owned()
                };
                children.push(Edge {
                    child: Id(steps.len()),
                    role: Role::Member,
                });
                steps.push(Self::cursor(
                    base,
                    target,
                    &storage,
                    leaf,
                    &range,
                    family,
                    plan.reads_images(),
                    verbose,
                    values,
                )?);
            }
        }
        if steps.len() != 1 {
            steps.push(Step {
                op: if steps.is_empty() {
                    Operator::EmptyScan(alias.to_owned())
                } else {
                    Operator::Append { parallel: false }
                },
                output: Vec::new(),
                filter: Vec::new(),
                children,
                runtime: Runtime::NotRequested,
                estimate: None,
                memory: Default::default(),
                io: None,
                workers: Vec::new(),
                fallbacks: 0,
            });
        }
        Some(Self { steps })
    }

    fn cursor(
        base: &super::super::Access<'_>,
        target: &crate::CompiledWrite<crate::rows::BindingId>,
        table: &catalog::Relation,
        leaf: &catalog::Relation,
        alias: &str,
        member: bool,
        images: bool,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Option<Step> {
        let rows = match &target.operation {
            WriteOperation::Update { rows, .. } | WriteOperation::Delete(rows) => rows,
            WriteOperation::Insert { .. } => return None,
        };
        let access = &Access {
            base,
            parameters: match target
                .terms
                .as_ref()
                .and_then(|t| t.view_filters.as_deref())
            {
                Some(filters) => Parameters::Write(values, filters),
                None => Parameters::Values(values),
            },
        };
        let names = slots(table, verbose.then_some(alias));
        let index = match target
            .delete_key
            .and_then(|key| Some((key, table.primary_probe(key.column)?.0)))
        {
            Some((key, name)) => {
                let slot = table
                    .codec()
                    .columns()
                    .iter()
                    .position(|c| c.id == key.column)?;
                let field = names.get(slot)?.as_ref()?.text()?;
                Some(Index::write_lookup(name, slot, field, key.value)?)
            }
            None => None,
        };
        let filter = match &index {
            Some(index) => index.residual(access, &rows.condition, &names, None)?,
            None => rows
                .condition
                .iter()
                .map(|test| expressions::term(access, test, &names, None, 0))
                .collect::<Option<_>>()?,
        };
        let mut output = Vec::new();
        if verbose {
            let qualify = member
                || !target.views.is_empty()
                || images
                || target.terms.as_ref().is_some_and(|t| t.scoped);
            output = write_output(
                base,
                &target.operation,
                table,
                qualify.then_some(alias),
                values,
            )?;
            if member {
                output.push(format!("{}.tableoid", quote(alias.to_owned())));
            }
            let range = if qualify { quote(alias.to_owned()) } else { String::new() };
            output.extend(row_identity(leaf, &range).ok()?);
        }
        let op = Operator::Scan {
            path: TablePath::serial(&rows.selection),
            name: leaf.name.clone(),
            alias: alias.to_owned(),
            schema: verbose.then(|| {
                if leaf.is_temporary() {
                    "pg_temp".into()
                } else {
                    leaf.schema_name.to_string()
                }
            }),
            disabled: false,
            index,
            parallel: false,
        };
        Some(Step {
            op,
            output,
            filter,
            children: Vec::new(),
            runtime: Runtime::NotRequested,
            estimate: None,
            memory: Default::default(),
            io: None,
            workers: Vec::new(),
            fallbacks: 0,
        })
    }

    pub(in crate::session) fn cursor_targets(
        &self,
    ) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
        self.steps.iter().filter_map(|step| match &step.op {
            Operator::Scan {
                name,
                alias,
                schema,
                ..
            } => Some((name.as_str(), alias.as_str(), schema.as_deref())),
            _ => None,
        })
    }

    pub(in crate::session) fn measure_images(&mut self, plan: &WritePlan) -> error::Result<()> {
        let mut scans = self.steps.iter_mut();
        let loops = plan
            .target
            .terms
            .as_ref()
            .ok_or_else(sql_error::invalid_row)?
            .images
            .get()
            .loops;
        let mut aligned = true;
        let mut append = None;
        let mut rows = 0;
        let mut measure = |stats: executor::ImageStats, clock: Option<&crate::write::ImageTiming>, io: Option<executor::ScanIo>| -> error::Result<()> {
            let scan = scans.next().ok_or_else(sql_error::invalid_row)?;
            scan.attach_write_io(io);
            scan.runtime = if stats.loops == 0 {
                Runtime::NeverExecuted
            } else {
                Runtime::Measured {
                    rows: stats.rows,
                    loops: stats.loops,
                    removed: (!scan.filter.is_empty()).then_some(stats.removed),
                    timing: clock.and_then(|c| c.elapsed(stats.loops)),
                }
            };
            Ok(())
        };
        for target in std::iter::once(&plan.target).chain(&plan.children) {
            let terms = target.terms.as_deref().ok_or_else(sql_error::invalid_row)?;
            let images = terms.images.get();
            rows += images.rows;
            aligned &= images.loops == loops;
            let leaves = terms.leaf_images.borrow();
            let times = terms.scan_times.as_ref().map(|times| times.borrow());
            let io = |slot| terms.scan_io.as_ref().and_then(|samples| samples.get(slot));
            // Inheritance executes separate writes. Only a partition cursor
            // has one interval spanning the entire set of scan members.
            if plan.children.is_empty() {
                append = times.as_ref().and_then(|t| t.append.elapsed(loops));
            }
            if leaves.is_empty() {
                measure(images, times.as_ref().and_then(|t| t.leaves.first()), io(0))?;
            } else {
                for (slot, stats) in leaves.iter().enumerate() {
                    measure(*stats, times.as_ref().and_then(|t| t.leaves.get(slot)), io(slot))?;
                }
            }
        }
        for step in scans {
            step.runtime = match step.op {
                Operator::Append { .. } if !aligned => Runtime::Unavailable,
                Operator::Append { .. } if loops > 0 => Runtime::Measured {
                    rows, loops, removed: None, timing: append,
                },
                _ => Runtime::NeverExecuted,
            };
        }
        Ok(())
    }
}

impl Step {
    pub(super) fn attach_write_io(&mut self, sample: Option<executor::ScanIo>) {
        if matches!(self.op, Operator::Scan { .. }) {
            self.io = sample;
        }
    }
}

// returning_input replaces the joined scans with a single batch of row
// images. Save their binding order before the replacement. The target,
// captured source and OLD/NEW images can all reference the same table.
pub(super) struct Images {
    bindings: Vec<BindingId>,
    reserved: Vec<String>,
}

impl Origins {
    // A write-side pruning step can split a scan after SELECT lowering.
    // Keep the resulting handles and names in physical input order.
    pub(in crate::session) fn write_partitions(
        &mut self,
        parent: BindingId,
        leaves: &[BindingId],
    ) -> error::Result<()> {
        let alias = self
            .relation(&parent)
            .ok_or_else(sql_error::unsupported)?
            .alias
            .clone();
        for (i, &leaf) in leaves.iter().enumerate() {
            self.partitions.get_mut().push((leaf, parent));
            self.write_leaves.push((leaf, format!("{alias}_{}", i + 1)));
        }
        Ok(())
    }

    pub(in crate::session) fn returning_images(
        &mut self,
        plan: &ReadPlan,
        ranges: &[String],
    ) -> Option<()> {
        let mut input = plan.root().scalar_application()?.outer;
        let mut bindings = Vec::new();
        while let Node::Join {
            outer,
            inner: Inner::Table(id),
            ..
        } = input
        {
            bindings.push(*id);
            input = outer;
        }
        let Node::Scan { table, .. } = input else {
            return None;
        };
        bindings.push(*table);
        bindings.reverse();
        self.images = Some(Box::new(Images {
            bindings,
            reserved: ranges.to_vec(),
        }));
        Some(())
    }

    pub(super) fn image_slots(&self, aliases: &mut Aliases) -> Option<Slots> {
        let images = self.images.as_ref()?;
        let mut slots = Vec::new();
        for id in &images.bindings {
            let relation = self.relation(id)?;
            let name = aliases.allocate(&relation.alias, 0);
            slots.extend(relation.slots(&name, true));
        }
        for name in &images.reserved {
            aliases.0.entry(name.clone()).or_insert(1);
        }
        Some(slots)
    }
}

// Columns are emitted in storage order. Edits within one column retain
// the order in which the executor applies them to the previous value.
fn write_output(
    base: &super::super::Access<'_>,
    operation: &WriteOperation,
    table: &catalog::Relation,
    qualifier: Option<&str>,
    values: &[values::ScalarValue],
) -> Option<Vec<String>> {
    let WriteOperation::Update { assignments, .. } = operation else {
        return Some(Vec::new());
    };
    let access = Access {
        base,
        parameters: Parameters::Values(values),
    };
    let fields = slots(table, qualifier);
    let mut ordered: Vec<_> = assignments.iter().collect();
    ordered.sort_by_key(|a| a.slot.0);
    ordered
        .into_iter()
        .map(|assignment| match &assignment.value {
            WriteValue::Expression(expr) => assignment_term(&access, expr, &fields),
            WriteValue::Partial(edits) => {
                let slot = assignment.slot.0;
                let name = fields.get(slot)?.as_ref()?.text()?;
                let ty = &table.codec().columns().get(slot)?.column_type.sql_type;
                partial_value(&access, &fields, name, ty, edits).ok()
            }
            WriteValue::NextValue => None,
        })
        .collect()
}

fn partial_value(
    access: &Access<'_>,
    fields: &Slots,
    name: &str,
    ty: &sql_types::SqlType,
    edits: &[sql_types::postgres::PartialAssignment<std::sync::Arc<physical_expr::PhysicalExpr>>],
) -> error::Result<String> {
    use sql_types::postgres::{ArrayAxis, AssignmentStep};
    let resolver = access.resolver()?;
    let term = |expr: &physical_expr::PhysicalExpr| {
        assignment_term(access, expr, fields).ok_or_else(sql_error::unsupported)
    };
    // A FieldStore exposes its replacement values, while a subscript
    // assignment also has to show which element of its input gets edited.
    if ty.base_type().is_composite() {
        let mut values = edits
            .iter()
            .map(|edit| term(&edit.value))
            .collect::<error::Result<Vec<_>>>()?;
        return Ok(if values.len() == 1 {
            values.remove(0)
        } else {
            format!("ROW({})", values.join(", "))
        });
    }
    let mut out = name.to_owned();
    for (i, edit) in edits.iter().enumerate() {
        if i > 0 {
            out = format!("({out})");
        }
        let mut current = ty.clone();
        for step in &edit.path {
            match step {
                AssignmentStep::Field { slot, .. } => {
                    let (field, next) = resolver
                        .composite_fields(current.base_type().oid())?
                        .into_iter()
                        .nth(*slot)
                        .ok_or_else(sql_error::invalid_row)?;
                    out.push('.');
                    out.push_str(&quote(field));
                    current = next;
                }
                AssignmentStep::Element { index, .. } => {
                    out.push_str(&format!("[{}]", term(index)?));
                    current = element_type(resolver, &current)?;
                }
                AssignmentStep::Jsonb { bounds } => {
                    for bound in bounds {
                        out.push_str(&format!("[{}]", term(bound)?));
                    }
                }
                AssignmentStep::Subscripts { spec, bounds, .. } => {
                    let mut keys = bounds.iter();
                    let mut key = || term(keys.next().ok_or_else(sql_error::invalid_row)?);
                    for axis in spec.axes() {
                        out.push('[');
                        if let ArrayAxis::Slice { lower, .. } = axis {
                            if *lower {
                                out.push_str(&key()?);
                            }
                            out.push(':');
                        }
                        if !matches!(axis, ArrayAxis::Slice { upper: false, .. }) {
                            out.push_str(&key()?);
                        }
                        out.push(']');
                    }
                    if !spec.is_slice() {
                        current = element_type(resolver, &current)?;
                    }
                }
            }
        }
        out.push_str(" := ");
        out.push_str(&term(&edit.value)?);
    }
    Ok(out)
}

fn element_type(
    resolver: catalog::Resolver<'_, '_>,
    ty: &sql_types::SqlType,
) -> error::Result<sql_types::SqlType> {
    let base = ty.base_type();
    if let Some(oid) = base.record_element() {
        resolver
            .domain_type(oid)?
            .or_else(|| sql_types::SqlType::composite(oid))
            .ok_or_else(sql_error::invalid_row)
    } else {
        Ok(base
            .oid()
            .array_element()
            .ok_or_else(sql_error::invalid_row)?
            .sql_type())
    }
}

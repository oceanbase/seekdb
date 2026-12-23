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

//! A DELETE rule can redirect the write to an UPDATE whose OLD and
//! destination cursors are independent, even on the same relation.
use super::*;
use crate::write::{DeleteRuleJoin, DeleteRulePath, RuleMetrics};
use sql_types::postgres::identifier::quote;

impl Plan {
    pub(in crate::session::explain) fn rule_join(
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        plan: &crate::session::write::WritePlan,
        join: &DeleteRuleJoin,
        action: &crate::rows::KeyUpdate,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Option<Self> {
        let executor::plan::write::WriteOperation::Delete(input) = &plan.target.operation else {
            return None;
        };
        if action.key != join.slot {
            return None;
        }
        let access = Access {
            base,
            parameters: match plan
                .target
                .terms
                .as_ref()
                .and_then(|t| t.view_filters.as_deref())
            {
                Some(filters) => Parameters::Write(values, filters),
                None => Parameters::Values(values),
            },
        };
        let target = write::slots(table, Some(&join.target));
        let original = write::slots(table, Some(&join.source));
        let key = target.get(join.slot)?.as_ref()?.text()?;
        let old_key = original.get(join.slot)?.as_ref()?.text()?;
        let mut output = vec![];
        let mut outer = vec![];
        let mut inner = vec![];
        if verbose {
            let mut reads = std::collections::BTreeSet::new();
            for (_, expr) in &action.fields {
                expr.visit_inputs(&mut |slot| {
                    reads.insert(slot.0);
                });
                output.push(assignment_term(&access, expr, &target)?);
            }
            for slot in &reads {
                outer.push(target.get(*slot)?.as_ref()?.text()?.to_owned());
            }
            let dest = quote(join.target.clone());
            let source = quote(join.source.clone());
            let source_key = row_identity(table, &source).ok()?;
            let target_key = row_identity(table, &dest).ok()?;
            inner.extend(source_key.iter().cloned());
            extend_fields(&mut inner, [old_key.to_owned()]);
            if !join.inherited {
                extend_fields(&mut outer, target_key.iter().cloned());
            }
            extend_fields(&mut outer, [key.to_owned()]);
            if join.inherited {
                outer.push(format!("{dest}.tableoid"));
                extend_fields(&mut outer, target_key.iter().cloned());
                inner.push(format!("{source}.tableoid"));
                output.extend(source_key);
                output.extend([format!("{source}.tableoid"), format!("{dest}.tableoid")]);
                output.extend(target_key);
            } else {
                output.extend(target_key);
                output.extend(source_key);
            }
        }
        let mut result = Self { steps: vec![] };
        let mut scan = |alias: &str, fields: Vec<String>, old: bool| {
            let names = write::slots(table, verbose.then_some(alias));
            let mut filter = vec![];
            let mut index = None;
            if let DeleteRulePath::Point {
                value,
                index: probe,
            } = &join.path
            {
                let field = names.get(join.slot)?.as_ref()?.text()?;
                if let Some((name, _)) = probe {
                    let lookup = Index::write_lookup(name, join.slot, field, *value)?;
                    if old {
                        filter = lookup.residual(&access, &input.condition, &names, None)?;
                    }
                    index = Some(lookup);
                } else if old {
                    filter = input
                        .condition
                        .iter()
                        .map(|test| expressions::term(&access, test, &names, None, 0))
                        .collect::<Option<_>>()?;
                } else {
                    filter.push(format!("({field} = {value})"));
                }
            }
            let op = Operator::Scan {
                path: TablePath::Sequential,
                name: table.name.clone(),
                alias: alias.to_owned(),
                disabled: false,
                parallel: false,
                index,
                schema: verbose.then(|| {
                    if table.is_temporary() {
                        "pg_temp".into()
                    } else {
                        table.schema_name.to_string()
                    }
                }),
            };
            let id = result.step(op, vec![], fields, Runtime::NotRequested);
            result.steps[id.0].filter = filter;
            Some(id)
        };
        let outer = scan(&join.target, outer, false)?;
        let mut inner = scan(&join.source, inner, true)?;
        let mut residual = vec![];
        if let DeleteRulePath::Materialize = join.path {
            residual.push(format!("({old_key} = {key})"));
            inner = result.step(
                Operator::Materialize,
                vec![Edge {
                    child: inner,
                    role: Role::Outer,
                }],
                result.steps[inner.0].output.clone(),
                Runtime::NotRequested,
            );
        }
        let op = Operator::Join {
            kind: "Inner",
            algorithm: Algorithm::NestedLoop {
                ordered_lookup: None,
            },
            disabled: false,
            unique: false,
            residual,
            prefilter: None,
            rejected: None,
        };
        result.step(
            op,
            vec![
                Edge {
                    child: outer,
                    role: Role::Outer,
                },
                Edge {
                    child: inner,
                    role: Role::Inner,
                },
            ],
            output,
            Runtime::NotRequested,
        );
        Some(result)
    }

    pub(in crate::session::explain) fn measure_rule(
        &mut self,
        counts: RuleMetrics,
        images: executor::ImageStats,
    ) -> error::Result<()> {
        let (join, inputs) = self
            .steps
            .split_last_mut()
            .ok_or_else(sql_error::invalid_row)?;
        let (target, old) = match inputs {
            [target, old] => (target, old),
            [target, old, buffer] => {
                let hits = counts.materialized;
                buffer.runtime = Runtime::observed(hits.loops, hits.rows, None);
                (target, old)
            }
            _ => return Err(sql_error::invalid_row()),
        };
        let scan = |step: &mut Step, sample: executor::ImageStats| {
            step.runtime = Runtime::observed(
                sample.loops,
                sample.rows,
                (!step.filter.is_empty()).then_some(sample.removed),
            );
        };
        scan(target, counts.target);
        // The point path rechecks the OLD qualifications in read_images
        // immediately after the key comparison, before yielding the match.
        let mut original = counts.original;
        original.rows = original
            .rows
            .checked_sub(images.removed)
            .ok_or_else(sql_error::invalid_row)?;
        original.removed += images.removed;
        scan(old, original);
        join.runtime = Runtime::observed(images.loops, images.rows, None);
        Ok(())
    }
}

impl Plan {
    pub(in crate::session::explain) fn insert_rule_probe(
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        action: &crate::rows::KeyUpdate,
        verbose: bool,
    ) -> Option<Self> {
        let key = table.codec().columns().get(action.key)?.id;
        let (index, _) = crate::write::PrimaryKeyLookup::index_for(table, key)?;
        let input = write::slots(table, Some("new"));
        let names = write::slots(table, verbose.then_some(table.name.as_str()));
        let field = names.get(action.key)?.as_ref()?.text()?;
        let value = input.get(action.key)?.as_ref()?.text()?;
        let index = Index {
            name: std::str::from_utf8(index).ok()?.to_owned(),
            condition: Some(format!("({field} = {value})")),
            ..Default::default()
        };
        let mut output = Vec::new();
        if verbose {
            let access = Access {
                base,
                parameters: Parameters::Values(&[]),
            };
            for (_, expr) in &action.fields {
                output.push(assignment_term(&access, expr, &input)?);
            }
            output.extend(row_identity(table, &quote(table.name.clone())).ok()?);
        }
        let mut result = Self::view_scan(
            table,
            &table.name,
            verbose,
            output,
            vec![],
            Runtime::NotRequested,
        );
        let Operator::Scan {
            index: selected, ..
        } = &mut result.steps[0].op
        else {
            return None;
        };
        *selected = Some(index);
        Some(result)
    }

    pub(in crate::session::explain) fn measure_insert_rule(
        &mut self,
        stats: crate::write::InsertRuleStats,
    ) -> error::Result<()> {
        let [step] = self.steps.as_mut_slice() else {
            return Err(sql_error::invalid_row());
        };
        let Operator::Modification(action) = &mut step.op else {
            return Err(sql_error::invalid_row());
        };
        action.0.measure_probe(stats)
    }

    pub(in crate::session::explain) fn measure_probe(
        &mut self,
        sample: Runtime,
    ) -> error::Result<()> {
        let [step] = self.steps.as_mut_slice() else {
            return Err(sql_error::invalid_row());
        };
        step.runtime = sample;
        Ok(())
    }

    pub(in crate::session::explain) fn rule_assignments(
        &mut self,
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        action: &crate::rows::KeyUpdate,
        values: &[values::ScalarValue],
    ) -> Option<()> {
        let access = Access {
            base,
            parameters: Parameters::Values(values),
        };
        for step in &mut self.steps {
            if let Operator::Scan { alias, .. } = &step.op {
                let fields = write::slots(table, Some(alias));
                let output = action
                    .fields
                    .iter()
                    .map(|(_, expr)| assignment_term(&access, expr, &fields))
                    .collect::<Option<Vec<_>>>()?;
                step.output.splice(0..0, output);
            }
        }
        Some(())
    }
}

impl Plan {
    pub(in crate::session::explain) fn rule_test(
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        prior: bool,
        expr: &scalar::PhysicalExpr,
    ) -> Option<String> {
        let access = Access {
            base,
            parameters: Parameters::Values(&[]),
        };
        let fields = write::slots(table, Some(if prior { "old" } else { "new" }));
        expressions::term(&access, expr, &fields, None, 0)
    }

    pub(in crate::session) fn rule_projection(
        &mut self,
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        operation: &executor::plan::write::WriteOperation,
        fields: &[(usize, bool, std::sync::Arc<scalar::PhysicalExpr>)],
    ) -> error::Result<()> {
        use executor::plan::write::{WriteOperation, WriteValue};
        let WriteOperation::Insert { rows, .. } = operation else {
            return Ok(());
        };
        let step = self.steps.last_mut().ok_or_else(sql_error::invalid_row)?;
        let access = Access {
            base,
            parameters: Parameters::Fields(&step.output),
        };
        // INSERT column order need not match either the source projection
        // or storage order. Build NEW from the actual assignment slots.
        let mut new = write::slots(table, Some("new"));
        for assignment in rows.first().ok_or_else(sql_error::invalid_row)? {
            if let WriteValue::Expression(expr) = &assignment.value {
                let value = assignment_term(&access, expr, &Slots::new())
                    .ok_or_else(sql_error::unsupported)?;
                *new.get_mut(assignment.slot.0)
                    .ok_or_else(sql_error::invalid_row)? = Some(Label::Plain(value));
            }
        }
        step.output =
            Self::rule_fields(base, table, fields, new).ok_or_else(sql_error::unsupported)?;
        Ok(())
    }

    pub(in crate::session::explain) fn row_fields(
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        fields: &[(usize, bool, std::sync::Arc<scalar::PhysicalExpr>)],
        assignments: &[String],
    ) -> Option<Vec<String>> {
        let mut new = write::slots(table, Some("new"));
        for (slot, value) in new.iter_mut().flatten().zip(assignments) {
            *slot = Label::Plain(value.clone());
        }
        Self::rule_fields(base, table, fields, new)
    }

    fn rule_fields(
        base: &super::super::Access<'_>,
        table: &catalog::Relation,
        fields: &[(usize, bool, std::sync::Arc<scalar::PhysicalExpr>)],
        new: Slots,
    ) -> Option<Vec<String>> {
        let old = write::slots(table, Some("old"));
        let access = Access {
            base,
            parameters: Parameters::Values(&[]),
        };
        fields
            .iter()
            .map(|(_, prior, expr)| {
                assignment_term(&access, expr, if *prior { &old } else { &new })
            })
            .collect()
    }

    pub(in crate::session::explain) fn update_fields(
        base: &super::super::Access<'_>,
        plan: &crate::session::write::WritePlan,
        projection: &crate::rows::UpdateAction,
        values: &[values::ScalarValue],
    ) -> error::Result<Vec<String>> {
        use crate::write::ModifyTarget;
        use catalog::ImageExpression;
        use executor::plan::write::{WriteOperation, WriteValue};
        let WriteOperation::Update { assignments, .. } = &plan.target.operation else {
            return Err(sql_error::invalid_row());
        };
        let table;
        let (columns, name) = match &plan.target.table {
            ModifyTarget::Table(id) => {
                table = base.resolve(id)?;
                (table.codec().columns(), &table.name)
            }
            ModifyTarget::View(view) => (view.metadata.columns.as_slice(), &view.name),
        };
        let alias = plan
            .target
            .terms
            .as_ref()
            .and_then(|t| t.alias.as_ref())
            .unwrap_or(name);
        let access = Access {
            base,
            parameters: Parameters::Values(values),
        };
        let old = columns
            .iter()
            .map(|column| {
                let field = quote(std::str::from_utf8(&column.name)?.to_owned());
                Ok(Some(Label::Plain(format!(
                    "{}.{field}",
                    quote(alias.clone())
                ))))
            })
            .collect::<error::Result<Slots>>()?;
        let mut new = old.clone();
        for assignment in assignments {
            let WriteValue::Expression(expr) = &assignment.value else {
                return Err(sql_error::unsupported());
            };
            new[assignment.slot.0] = Some(Label::Plain(
                assignment_term(&access, expr, &old).ok_or_else(sql_error::unsupported)?,
            ));
        }
        let image = |fields: &Slots| {
            projection
                .source
                .iter()
                .map(|&(slot, _)| fields.get(slot)?.as_ref()?.text().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(sql_error::invalid_row)
        };
        let submitted = image(&new)?;
        let prior = image(&old)?;
        let row = |old| format!("ROW({})", if old { &prior } else { &submitted }.join(", "));
        let mut output = vec![String::new(); projection.slots.len()];
        let mut slots = projection.slots.clone();
        slots.sort_by_key(|&(_, dest)| dest);
        for (value, (index, _)) in output.iter_mut().zip(slots) {
            *value = match projection.images.get(index) {
                None => submitted
                    .get(index)
                    .ok_or_else(sql_error::invalid_row)?
                    .clone(),
                Some(ImageExpression::Row { old }) => row(*old),
                Some(ImageExpression::Compare { op, pairs }) => {
                    let left = pairs
                        .iter()
                        .map(|p| row(p.0))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let right = pairs
                        .iter()
                        .map(|p| row(p.1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("(ROW({left}) {} ROW({right}))", op.symbol())
                }
            };
        }
        Ok(output)
    }

    pub(in crate::session::explain) fn insert_projection(
        &mut self,
        base: &super::super::Access<'_>,
        operation: &executor::plan::write::WriteOperation,
    ) -> error::Result<()> {
        use executor::plan::write::{WriteOperation, WriteValue};
        let WriteOperation::Insert { rows, .. } = operation else {
            return Err(sql_error::invalid_row());
        };
        let step = self.steps.last_mut().ok_or_else(sql_error::invalid_row)?;
        let access = Access {
            base,
            parameters: Parameters::Fields(&step.output),
        };
        let mut assignments = rows
            .first()
            .ok_or_else(sql_error::invalid_row)?
            .iter()
            .collect::<Vec<_>>();
        assignments.sort_by_key(|a| a.slot.0);
        step.output = assignments
            .into_iter()
            .map(|a| match &a.value {
                WriteValue::Expression(expr) => {
                    assignment_term(&access, expr, &Slots::new()).ok_or_else(sql_error::unsupported)
                }
                _ => Err(sql_error::unsupported()),
            })
            .collect::<error::Result<_>>()?;
        Ok(())
    }

    pub(in crate::session::explain) fn row_projection(
        &mut self,
        output: Vec<String>,
    ) -> error::Result<()> {
        self.steps
            .last_mut()
            .ok_or_else(sql_error::invalid_row)?
            .output = output;
        Ok(())
    }

    pub(in crate::session::explain) fn row_delete(
        mut self,
        base: &super::super::Access<'_>,
        source: &catalog::Relation,
        target: &catalog::Relation,
        slot: usize,
        key: &scalar::PhysicalExpr,
        bound: Option<crate::write::PrimaryKeyLookup>,
        verbose: bool,
    ) -> Option<Self> {
        let [scan] = self.steps.as_mut_slice() else {
            return None;
        };
        let Operator::Scan { alias, .. } = &scan.op else {
            return None;
        };
        let fields = write::slots(source, Some(alias));
        let access = Access {
            base,
            parameters: Parameters::Values(&[]),
        };
        let expression = assignment_term(&access, key, &fields)?;
        let test = match (key.input_slot(), bound) {
            (Some(index), Some(bound))
                if source.codec().columns().get(index.0)?.id == bound.column =>
            {
                bound.value.to_string()
            }
            _ => expression.clone(),
        };
        if verbose {
            scan.output.push(expression);
        }
        let names = write::slots(target, verbose.then_some(target.name.as_str()));
        let field = names.get(slot)?.as_ref()?.text()?;
        let output = if verbose {
            row_identity(target, &quote(target.name.clone())).ok()?
        } else {
            vec![]
        };
        let inner = Self::view_scan(
            target,
            &target.name,
            verbose,
            output.clone(),
            vec![format!("({field} = {test})")],
            Runtime::NotRequested,
        );
        let id = inner.append(&mut self.steps);
        self.step(
            Operator::Join {
                kind: "Inner",
                algorithm: Algorithm::NestedLoop {
                    ordered_lookup: None,
                },
                disabled: false,
                unique: false,
                residual: vec![],
                prefilter: None,
                rejected: None,
            },
            vec![
                Edge {
                    child: Id(0),
                    role: Role::Outer,
                },
                Edge {
                    child: id,
                    role: Role::Inner,
                },
            ],
            output,
            Runtime::NotRequested,
        );
        Some(self)
    }

    pub(in crate::session::explain) fn measure_product(
        &mut self,
        stats: &crate::rows::RuleStats,
    ) -> error::Result<()> {
        let (outer, rest) = self
            .steps
            .split_first_mut()
            .ok_or_else(sql_error::invalid_row)?;
        let source = stats.input.images.get();
        outer.runtime = Runtime::observed(
            source.loops,
            source.rows,
            (!outer.filter.is_empty()).then_some(source.removed),
        );
        if let [inner, join] = rest {
            let target = stats.target.get();
            inner.runtime = Runtime::observed(target.loops, target.rows, Some(target.removed));
            join.runtime = Runtime::observed(source.loops, target.rows, None);
        } else if !rest.is_empty() {
            return Err(sql_error::unsupported());
        }
        Ok(())
    }
}

impl Plan {
    pub(in crate::session::explain) fn rule_values(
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

    // The independent SELECT is pulled once and then copied per qualifying
    // image. The copy loop has its own cardinality, distinct from both reads.
    pub(in crate::session::explain) fn rule_select(
        mut self,
        read: Self,
        copies: Option<(usize, usize)>,
    ) -> error::Result<Self> {
        let outer = Id(self
            .steps
            .len()
            .checked_sub(1)
            .ok_or_else(sql_error::invalid_row)?);
        let child = read.append(&mut self.steps);
        let output = self.steps[child.0].output.clone();
        let materialized = copies.map_or(Runtime::NotRequested, |(loops, rows)| {
            Runtime::observed(loops as u64, rows as u64, None)
        });
        let inner = self.step(
            Operator::Materialize,
            vec![Edge {
                child,
                role: Role::Outer,
            }],
            output.clone(),
            materialized,
        );
        let runtime = copies.map_or(Runtime::NotRequested, |(_, rows)| {
            Runtime::observed(1, rows as u64, None)
        });
        self.step(
            Operator::Join {
                kind: "Inner",
                algorithm: Algorithm::NestedLoop {
                    ordered_lookup: None,
                },
                disabled: false,
                unique: false,
                residual: vec![],
                prefilter: None,
                rejected: None,
            },
            vec![
                Edge {
                    child: outer,
                    role: Role::Outer,
                },
                Edge {
                    child: inner,
                    role: Role::Inner,
                },
            ],
            output,
            runtime,
        );
        Ok(self)
    }
}

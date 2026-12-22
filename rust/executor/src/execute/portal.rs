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

use super::*;
use crate::plan::Inner;
use crate::MemoryLimit;
use std::sync::Arc;

type Row = Vec<ScalarValue>;
pub type PortalScan<E> = Box<dyn Iterator<Item = Result<Row, E>> + Send>;

impl<E> Cursor for PortalScan<E> {
    type Error = E;
    fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, E> {
        self.next()
            .transpose()
            .map(|row| row.map(values::Row::from_values))
    }
}

impl<E> BatchSource for PortalScan<E> {
    type Row = Row;
    type Error = E;
    fn next_batch(&mut self, max: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        crate::Scan(|| self.next().transpose()).next_batch(max)
    }
}

pub trait PortalReader: IndexReader {
    fn portal_index(
        &self,
        base: &Self::Storage,
        probe: &Self::Probe,
        key: &IndexSearch,
        check: &mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<PortalScan<Self::Error>, Self::Error>;

    fn portal_scan(
        &self,
        table: &Self::Table,
        slots: Option<&[usize]>,
        bounds: ScanBounds,
    ) -> Result<PortalScan<Self::Error>, Self::Error>;
}

/// Only owned operator state survives suspension. Each request supplies its
/// own cancellation probe, evaluation services and transaction handle.
pub struct Portal<E> {
    join: Option<Box<crate::nested_loop::JoinState<PortalScan<E>>>>,
    inner: Option<Arc<Vec<Row>>>,
    position: usize,
    skipped: u64,
    child: Option<Box<Self>>,
    rows: Option<PortalScan<E>>,
    slots: Option<Vec<usize>>,
    constants: Option<Vec<std::cell::OnceCell<ScalarValue>>>,
}

impl<E: 'static> Portal<E> {
    pub fn new<T, I>(plan: &PhysicalPlan<T, I>) -> Self {
        Self {
            slots: crate::projection::scan_slots(&plan.root),
            ..Self::empty()
        }
    }

    fn empty() -> Self {
        Self {
            join: None,
            inner: None,
            position: 0,
            skipped: 0,
            child: None,
            rows: None,
            slots: None,
            constants: None,
        }
    }

    pub fn next<R: StatementReader<Error = E>>(
        &mut self,
        plan: &PhysicalPlan<R::Table, R::Index>,
        parameters: &[ScalarValue],
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, E>
    where
        E: From<Error> + From<ReadInterruption> + From<MemoryLimit> + Send,
    {
        let execution = control.execution();
        let slots = self.slots.take();
        let inputs = Inputs {
            parameters,
            scan_slots: slots.as_deref(),
        };
        let result = self.pull(
            &plan.root,
            inputs,
            reader,
            control,
            eval.with_control(&execution),
        );
        control.check()?;
        result
    }

    fn child(&mut self) -> &mut Self {
        self.child.get_or_insert_with(|| Box::new(Self::empty()))
    }

    fn pull<R: StatementReader<Error = E>>(
        &mut self,
        node: &PhysicalNode<R::Table, R::Index>,
        inputs: Inputs<'_>,
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, E>
    where
        E: From<Error> + From<ReadInterruption> + From<MemoryLimit> + Send,
    {
        use PhysicalNode::*;
        control.check()?;
        if let Some(rows) = &mut self.rows {
            return rows.next().transpose();
        }
        let params = inputs.parameters;
        let local;
        let memory = if let Some(budget) = reader.memory_budget() {
            budget
        } else {
            local = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
            &local
        };
        if let Some(apply) = apply::Apply::new(node, memory) {
            let constants = self.constants.get_or_insert_with(|| apply.constants());
            let child = self.child.get_or_insert_with(|| Box::new(Self::empty()));
            while let Some(left) = child.pull(apply.outer, inputs, reader, control, eval)? {
                if let Some(row) =
                    apply.evaluate(&left, constants, params, reader, control, eval)?
                {
                    return Ok(Some(row));
                }
            }
            return Ok(None);
        }
        match node {
            NestedLoop {
                outer,
                inner,
                probe,
                condition,
            } if condition.left_nulls.is_none() => {
                let child = self.child.get_or_insert_with(|| Box::new(Self::empty()));
                let cache = &mut self.inner;
                let join = self.join.get_or_insert_with(Default::default);
                let mut reserved = memory.reserve();
                let result = join.pull(
                    NonZeroUsize::MIN,
                    &mut |_| {
                        Ok(child
                            .pull(outer, inputs, reader, control, eval)?
                            .map(|row| vec![row]))
                    },
                    *probe,
                    |left, key| {
                        let bounds = match key {
                            None => ScanBounds::Full,
                            Some(key) => ScanBounds::PrimaryKey(
                                key.as_i64().ok().flatten().ok_or_else(R::invalid_row)?,
                            ),
                        };
                        let context = EvalContext {
                            outer: Some(left),
                            ..eval
                        };
                        if condition.lateral {
                            *cache = None;
                        }
                        inner_rows(
                            cache, inner, bounds, reader, params, control, context, memory,
                        )
                    },
                    &mut reserved,
                    condition.output,
                    |row| qualify(row, condition, params, eval),
                )?;
                Ok(result.and_then(|mut rows| rows.pop()))
            }
            SubqueryFilter {
                outer,
                inner,
                predicates,
                test,
            } => {
                while let Some(left) = self.child().pull(outer, inputs, reader, control, eval)? {
                    let mut rows = inner_rows(
                        &mut self.inner,
                        inner,
                        ScanBounds::Full,
                        reader,
                        params,
                        control,
                        eval,
                        memory,
                    )?;
                    if probe_matches(&mut rows, &left, predicates, test, params, eval, control)? {
                        return Ok(Some(left));
                    }
                }
                Ok(None)
            }
            Projection { input, expressions } => {
                let Some(row) = self.child().pull(input, inputs, reader, control, eval)? else {
                    return Ok(None);
                };
                Ok(Some(
                    Project::new(expressions).project_row(row, params, eval)?,
                ))
            }
            Filter { input, predicates } => loop {
                let Some(row) = self.child().pull(input, inputs, reader, control, eval)? else {
                    return Ok(None);
                };
                if let Some(row) = filter(vec![row], predicates, params, eval)?.pop() {
                    return Ok(Some(row));
                }
            },
            Limit {
                input,
                count,
                offset,
            } => {
                if self.position as u64 >= *count {
                    return Ok(None);
                }
                while self.skipped < *offset {
                    if self
                        .child()
                        .pull(input, inputs, reader, control, eval)?
                        .is_none()
                    {
                        return Ok(None);
                    }
                    self.skipped += 1;
                }
                self.position += 1;
                self.child().pull(input, inputs, reader, control, eval)
            }
            Append { children } => {
                while let Some(input) = children.get(self.position) {
                    if let Some(row) = self.child().pull(input, inputs, reader, control, eval)? {
                        return Ok(Some(row));
                    }
                    self.child = None;
                    self.position += 1;
                }
                Ok(None)
            }
            Values { rows } => {
                let Some(row) = rows.get(self.position) else {
                    return Ok(None);
                };
                self.position += 1;
                Ok(Some(
                    row.iter()
                        .map(|e| e.evaluate_without_row(params, eval))
                        .collect::<Result<_, _>>()?,
                ))
            }
            OneRow => Ok((std::mem::replace(&mut self.position, 1) == 0).then(Vec::new)),
            Scan {
                table,
                access: ScanAccess::Table(PrimaryScan::Serial(selection)),
            } => {
                let Some(bounds) = crate::access::resolve(*selection, params)? else {
                    return Ok(None);
                };
                let rows = reader.portal_scan(table, inputs.scan_slots, bounds)?;
                self.rows.insert(rows).next().transpose()
            }
            FunctionScan {
                function,
                ordinality,
            } => {
                let rows =
                    function_rows(function, *ordinality, params, eval, &mut memory.reserve())?;
                self.rows.insert(Box::new(rows.map(Ok))).next().transpose()
            }
            _ => {
                let mut reserved = memory.reserve();
                let mut rows = Vec::new();
                instantiate(
                    node,
                    inputs,
                    reader,
                    control,
                    eval,
                    memory,
                    &mut |source| {
                        while let Some(batch) = source(NonZeroUsize::MIN)? {
                            control.check()?;
                            for row in batch {
                                reserved.grow(size_of::<Row>() + row_bytes(&row))?;
                                rows.push(row);
                            }
                        }
                        Ok(())
                    },
                )?;
                self.rows
                    .insert(Box::new(rows.into_iter().map(Ok)))
                    .next()
                    .transpose()
            }
        }
    }
}

fn inner_rows<R: StatementReader>(
    cache: &mut Option<Arc<Vec<Row>>>,
    inner: &Inner<R::Table, R::Index>,
    bounds: ScanBounds,
    reader: &R,
    parameters: &[ScalarValue],
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<PortalScan<R::Error>, R::Error>
where
    R::Error: 'static,
{
    if let Inner::Table(table) = inner {
        return reader.portal_scan(table, None, bounds);
    }
    if cache.is_none() {
        match inner::prepare(inner, parameters, reader, control, eval, memory)? {
            inner::Prepared::Rows { values, .. } => *cache = Some(Arc::new(values)),
            inner::Prepared::Function(_, function, ordinality, _) => {
                let rows = function_rows(
                    function,
                    ordinality,
                    parameters,
                    eval,
                    &mut memory.reserve(),
                )?;
                return Ok(Box::new(rows.map(Ok)));
            }
            _ => return Err(R::invalid_row()),
        }
    }
    let rows = cache.as_ref().unwrap().clone();
    Ok(Box::new(
        (0..rows.len()).map(move |index| Ok(rows[index].clone())),
    ))
}

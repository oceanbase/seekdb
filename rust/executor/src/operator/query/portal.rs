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

/// An execution that outlives its opening statement. The plan and its state
/// tree are paired once, so later calls cannot accidentally use another plan.
pub struct QueryExecution<T, I, E> {
    plan: PhysicalPlan<T, I>,
    parameters: Vec<ScalarValue>,
    root: Option<Box<OperatorState<E>>>,
    slots: Option<Vec<usize>>,
    ordered: bool,
    constants: apply::Constants,
    memory: MemoryBudget,
}

impl<
        T,
        I,
        E: Send + From<Error> + From<ReadInterruption> + From<crate::operator::MemoryLimit> + 'static,
    > QueryExecution<T, I, E>
{
    pub fn start(
        plan: PhysicalPlan<T, I>,
        parameters: Vec<ScalarValue>,
        memory: &MemoryBudget,
    ) -> Self {
        Self {
            root: Some(OperatorState::start(&plan.root, memory)),
            slots: crate::operator::projection::scan_slots(&plan.root),
            ordered: crate::operator::projection::needs_row_order(&plan.root),
            constants: apply::Constants::default(),
            memory: memory.clone(),
            plan,
            parameters,
        }
    }

    /// Discard all cursors and statement-local subquery values together.
    pub fn close(&mut self) {
        self.root = None;
        self.constants = apply::Constants::default();
    }

    pub fn read_into<R: StatementReader<Table = T, Index = I, Error = E>>(
        &mut self,
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
        output: &mut RowBatch,
    ) -> Result<(), E> {
        let Some(root) = &mut self.root else {
            output.clear();
            return Ok(());
        };
        let execution = control.execution();
        let ctx = Context {
            reader,
            control,
            eval: eval.with_control(&execution),
            inputs: Inputs {
                worker: None,
                parameters: &self.parameters,
                scan_slots: self.slots.as_deref(),
                constants: &self.constants,
            },
            memory: &self.memory,
        };
        let mut pull = |max| root.next(&self.plan.root, &ctx, &mut None, &mut None, max);
        let result = QueryBatches::new(&self.plan.output, &mut pull, control, self.ordered)
            .read_into(output);
        if output.is_empty() {
            self.close();
        }
        result
    }

    pub fn next<R: StatementReader<Table = T, Index = I, Error = E>>(
        &mut self,
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, E> {
        let mut output = RowBatch::new(NonZeroUsize::MIN);
        self.read_into(reader, control, eval, &mut output)?;
        Ok(output.take_rows().pop())
    }
}

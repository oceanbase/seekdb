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

//! Observe command groups after the same binding and access-path changes
//! used for execution. Each command has its own binding and slot namespace.
use super::*;
use crate::session::explain::{mutation::Modification, Origins, Plan};
use parser::query::PgExplainOptions;

enum Part {
    Read(Box<Origins>),
    Write(Box<Modification>),
    Pair(crate::select::PlanningMemory),
    Merge(Box<Modification>, Box<Origins>),
}

pub(super) struct Observation<'a> {
    display: &'a [ScalarValue],
    options: PgExplainOptions,
    parts: Vec<Part>,
    pub(super) ranges: Vec<String>,
    pub(super) metrics: Option<executor::PlanMetrics>,
}

impl<'a> Observation<'a> {
    pub(super) fn new(options: PgExplainOptions, display: &'a [ScalarValue]) -> Self {
        Self {
            display,
            options,
            parts: Vec::new(),
            ranges: Vec::new(),
            metrics: options.analyze.then(|| crate::session::explain::metrics(options)),
        }
    }

    pub(super) fn read(&mut self, origins: Box<Origins>) {
        self.parts.push(Part::Read(origins));
    }

    pub(super) fn merge_read(
        &mut self,
        scope: &Access<'_>,
        query: QuerySource<'_>,
        types: Parameters<'_>,
    ) -> error::Result<ReadPlan> {
        let resolver = scope.resolver()?;
        let bound = crate::select::analyze_select(
            resolver,
            b"",
            query,
            crate::select::SelectPurpose::Execute(types),
            || Ok(scope),
        )?;
        let (action, read, origins) =
            Modification::read_merge(scope, bound, self.options.verbose)?;
        self.parts.push(Part::Merge(Box::new(action), origins));
        Ok(read)
    }

    pub(super) fn write(
        &mut self,
        scope: &Access<'_>,
        plan: &mut WritePlan,
    ) -> error::Result<()> {
        if let Some(terms) = &mut plan.target.terms {
            terms.scoped = true;
            terms.timing = (self.options.analyze && self.options.timing).then(Default::default);
        }
        // Later RETURNING subplans share the definition's range namespace.
        if let ModifyTarget::Table(id) = &plan.target.table {
            self.ranges.push(scope.resolve(id)?.name.clone());
        }
        if let Some(pair) = &plan.pair {
            let memory = Modification::merge_memory(pair, Some(plan), self.options.memory);
            if let Some(pair) = plan.pair.as_mut().filter(|_| self.options.analyze) {
                pair.observe(self.options.timing);
            }
            self.parts.push(Part::Pair(memory));
            return Ok(());
        }
        let action = Modification::direct(scope, plan, self.options, self.display)?;
        self.parts.push(Part::Write(Box::new(action)));
        Ok(())
    }

    pub(super) fn finish(
        self,
        access: &Access<'_>,
        common: &[CommonRows],
        commands: Vec<Command>,
        main_rows: usize,
    ) -> error::Result<Plan> {
        if commands.len() != common.len() + 1 || commands.len() != self.parts.len() {
            return Err(sql_error::invalid_row());
        }
        let mut definitions = Vec::new();
        for (slot, (command, part)) in commands.into_iter().zip(self.parts).enumerate() {
            let scope = access.with_common(&common[..slot]);
            scope.bindings.replace(command.bindings);
            let describe = |input: &ReadPlan, origins: &Origins| -> error::Result<Plan> {
                let mut description = origins
                    .bound(&scope, input, self.options.verbose, self.display)
                    .ok_or_else(sql_error::unsupported)?;
                description.track_memory(input, self.options.memory);
                if let Some(metrics) = &self.metrics {
                    description.attach(metrics);
                }
                Ok(description.finish())
            };
            let elapsed = match &command.operation {
                Operation::Write { plan } => plan.target.terms.as_ref()
                    .and_then(|terms| terms.timing.as_ref()?.elapsed()),
                _ => None,
            };
            let child = match (command.operation, part) {
                (Operation::Read(input), Part::Read(origins)) => describe(&input, &origins)?,
                (Operation::MergeRead(input), Part::Merge(action, origins)) => {
                    let analysis = self
                        .metrics
                        .as_ref()
                        .map(|m| (m.get(input.root()).map(|s| s.rows), None));
                    Plan::modification(action.read_result(describe(&input, &origins)?, analysis))
                }
                (Operation::Write { plan, .. }, Part::Pair(memory)) => {
                    let pair = plan.pair.as_deref().ok_or_else(sql_error::invalid_row)?;
                    Plan::modification(Modification::merge(
                        &scope,
                        pair,
                        memory,
                        plan.output(),
                        self.options.verbose,
                        self.display,
                        None,
                    )?.completed(elapsed))
                }
                (Operation::Write { plan, .. }, Part::Write(action)) => {
                    let action = if self.options.analyze {
                        let returned = common.get(slot).map_or(main_rows, |cte| cte.rows.len());
                        action.measured(
                            &scope,
                            &plan,
                            self.options.verbose,
                            self.display,
                            returned,
                            None,
                        )?
                    } else {
                        *action
                    };
                    Plan::modification(action.completed(elapsed))
                }
                _ => return Err(sql_error::invalid_row()),
            };
            if let Some(definition) = common.get(slot) {
                definitions.push((std::str::from_utf8(&definition.name)?.to_owned(), child));
            } else {
                return Ok(child.with_definitions(definitions));
            }
        }
        Err(sql_error::invalid_row())
    }
}

pub(in crate::session) fn describe(
    access: &Access<'_>,
    mut query: QuerySource<'_>,
    types: Parameters<'_>,
    display: PgExplainOptions,
    named: Option<&crate::session::write::NamedWrite<'_>>,
) -> error::Result<Plan> {
    let options = PgExplainOptions {
        verbose: display.verbose,
        memory: display.memory,
        costs: display.costs,
        ..Default::default()
    };
    query.settings.explain_write = Some(options);
    let mut observation = Observation::new(options, named.map_or(&[], |n| n.display));
    let (common, commands, _) = bind_group(
        access,
        None,
        ExecContext::default(),
        query,
        types,
        Some(&mut observation),
    )?;
    if let Some(named) = named {
        let main = commands.last().ok_or_else(sql_error::invalid_row)?;
        named.metadata.validate_result(main.columns())?;
    }
    observation.finish(access, &common, commands, 0)
}

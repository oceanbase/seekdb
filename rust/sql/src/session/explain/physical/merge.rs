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

//! PairJoin owns MERGE candidate selection outside the SELECT executor.
//! Lower its actual inputs, in execution order, into the same step arena.
use super::*;
use crate::session::write::{PairJoin, SourceInput};
use sql_types::postgres::identifier::quote;

struct InputPlan {
    id: Id,
    key: String,
    fields: Vec<String>,
    unique: bool,
}

impl Plan {
    pub(in crate::session::explain) fn merge_probes(
        pair: &PairJoin,
        verbose: bool,
    ) -> Vec<(SubplanName, Plan)> {
        let mut measures = pair
            .stats
            .as_ref()
            .map(|stats| stats.probes.iter().flatten());
        pair.probes()
            .enumerate()
            .map(|(i, probe)| {
                let mut plan = Plan { steps: Vec::new() };
                let sample = measures.as_mut().and_then(Iterator::next);
                let runtime = |filter: bool| match sample {
                    None if pair.stats.is_none() => Runtime::NotRequested,
                    None => Runtime::Unavailable,
                    Some(s) if s.calls == 0 || filter && probe.limit == Some(0) => {
                        Runtime::NeverExecuted
                    }
                    Some(s) => Runtime::measured(
                        s.rows,
                        s.calls,
                        (filter && !probe.condition.is_empty()).then_some(s.removed),
                    ),
                };
                let scan = plan.step(
                    Operator::Cte {
                        name: probe.name.clone(),
                        alias: probe.alias.clone(),
                    },
                    Vec::new(),
                    if verbose {
                        vec![probe.output.clone()]
                    } else {
                        vec![]
                    },
                    runtime(true),
                );
                if !probe.condition.is_empty() {
                    plan.steps[scan.0].filter.push(probe.condition.clone());
                }
                if probe.limit.is_some() {
                    let output = if !verbose {
                        Vec::new()
                    } else if probe.column_output {
                        vec![probe.output.clone()]
                    } else {
                        vec![format!("({})", probe.output)]
                    };
                    plan.step(
                        Operator::Limit(Vec::new()),
                        vec![Edge {
                            child: scan,
                            role: Role::Outer,
                        }],
                        output,
                        runtime(false),
                    );
                }
                (SubplanName::scalar(!probe.correlated, i + 1), plan)
            })
            .collect()
    }

    fn candidate_input(
        &mut self,
        access: &super::super::Access<'_>,
        pair: &PairJoin,
        index: usize,
        options: PgExplainOptions,
        display: &[values::ScalarValue],
    ) -> error::Result<InputPlan> {
        let verbose = options.verbose;
        let stats = pair.stats.as_deref();
        let times = stats.and_then(|s| s.times.as_deref());
        let input = stats.and_then(|s| s.inputs[index]);
        let measured = |rows: Option<u64>, removed| match (stats, rows) {
            (None, _) => Runtime::NotRequested,
            (_, None) => Runtime::NeverExecuted,
            (_, Some(n)) => Runtime::measured(n, 1, removed),
        };
        let runtime = measured(input.map(|(rows, _)| rows as u64), None);
        let side = if (index == 0) == pair.source_outer {
            match &pair.source {
                SourceInput::Scan(side) => side,
                SourceInput::Query { plan, key } => {
                    let mut read = plan
                        .origins
                        .as_ref()
                        .and_then(|origins| origins.bound(access, &plan.read, options, display))
                        .ok_or_else(sql_error::unsupported)?;
                    if let Some(stats) = stats {
                        read.attach(&stats.read);
                    }
                    let id = read.finish().append(&mut self.steps);
                    let fields = plan
                        .fields
                        .iter()
                        .map(|(_, _, name)| name.clone())
                        .collect::<Vec<_>>();
                    return Ok(InputPlan {
                        id,
                        key: fields[*key].clone(),
                        fields,
                        unique: false,
                    });
                }
            }
        } else {
            &pair.target
        };
        let base = std::str::from_utf8(&side.alias)?;
        let leaves = side.table.leaves();
        let partitioned = side.table.is_partitioned();
        let qualifier = if partitioned && leaves.len() == 1 {
            format!("{base}_1")
        } else {
            base.to_owned()
        };
        let range = quote(qualifier.clone());
        let column = |slot: usize| -> error::Result<String> {
            let col = side
                .table
                .codec()
                .columns()
                .get(slot)
                .ok_or_else(sql_error::invalid_row)?;
            Ok(format!(
                "{range}.{}",
                quote(std::str::from_utf8(&col.name)?.to_owned())
            ))
        };
        let key = column(side.key)?;
        let mut fields = Vec::new();
        let mut output = Vec::new();
        if verbose {
            for &slot in &side.required {
                fields.push(column(slot)?);
            }
            output.clone_from(&fields);
            if !side.required.contains(&side.key) {
                output.push(key.clone());
            }
            if partitioned && !leaves.is_empty() {
                fields.push(format!("{range}.tableoid"));
            }
            extend_fields(&mut fields, row_identity(&side.table, &range)?);
            extend_fields(&mut output, fields[side.required.len()..].iter().cloned());
        }
        let context = Access {
            base: access,
            parameters: Parameters::Values(&[]),
        };
        if verbose && !side.projection.is_empty() {
            let slots = write::slots(&side.table, Some(&qualifier));
            fields = expressions::predicates(&context, &side.projection, &slots, None)
                .ok_or_else(sql_error::unsupported)?;
            let mut referenced = std::collections::BTreeSet::from([side.key]);
            for expr in &side.projection {
                expr.visit_inputs(&mut |slot| {
                    referenced.insert(slot.0);
                });
            }
            output = referenced
                .into_iter()
                .map(column)
                .collect::<error::Result<_>>()?;
        }
        let mut children = Vec::new();
        for (i, leaf) in leaves.iter().enumerate() {
            let alias = if partitioned {
                format!("{base}_{}", i + 1)
            } else {
                base.to_owned()
            };
            let slots = write::slots(&side.table, verbose.then_some(&alias));
            let filters = expressions::predicates(&context, &side.filters, &slots, None)
                .ok_or_else(sql_error::unsupported)?;
            let op = Operator::Scan {
                path: TablePath::Sequential,
                name: leaf.name.clone(),
                alias,
                index: None,
                parallel: false,
                disabled: false,
                schema: verbose.then(|| {
                    if leaf.is_temporary() {
                        "pg_temp".into()
                    } else {
                        leaf.schema_name.to_string()
                    }
                }),
            };
            let sample = stats.and_then(|s| s.leaves[index].get(i));
            let runtime = measured(sample.map(|s| s.0), sample.map(|s| s.1).filter(|n| *n > 0))
                .with_time(times.and_then(|t| t.leaves[index].get(i).copied()));
            let id = self.step(
                op,
                vec![],
                if leaves.len() == 1 {
                    output.clone()
                } else {
                    vec![]
                },
                runtime,
            );
            self.steps[id.0].filter = filters;
            children.push(Edge {
                child: id,
                role: Role::Member,
            });
        }
        let id = match children.as_slice() {
            [] => self.step(
                Operator::EmptyScan(base.to_owned()),
                vec![],
                output,
                runtime,
            ),
            [child] => child.child,
            _ => self.step(
                Operator::Append { parallel: false },
                children,
                output,
                runtime.with_time(times.and_then(|t| t.append[index])),
            ),
        };
        let id = if side.projection.is_empty() {
            id
        } else {
            self.step(
                Operator::Result,
                vec![Edge {
                    child: id,
                    role: Role::Outer,
                }],
                fields.clone(),
                runtime.with_time(times.and_then(|t| t.projection[index])),
            )
        };
        Ok(InputPlan {
            id,
            key,
            fields,
            unique: side.unique,
        })
    }

    pub(in crate::session) fn merge_candidates(
        access: &super::super::Access<'_>,
        pair: &PairJoin,
        options: PgExplainOptions,
        display: &[values::ScalarValue],
    ) -> error::Result<Self> {
        let verbose = options.verbose;
        let mut plan = Self { steps: Vec::new() };
        let stats = pair.stats.as_deref();
        let times = stats.and_then(|s| s.times.as_deref());
        let mut inputs = Vec::with_capacity(2);
        for index in 0..2 {
            let mut input = plan.candidate_input(access, pair, index, options, display)?;
            let sample = stats.and_then(|s| s.inputs[index]);
            let (op, rows) = if !pair.hash {
                let sort = Operator::Sort {
                    keys: vec![input.key.clone()],
                    presorted: 0,
                    stats: sample.map(|(_, bytes)| SortRun {
                        method: "sort_unstable_by_key",
                        space_kb: bytes.div_ceil(1024),
                        spilled: false,
                    }),
                };
                (sort, stats.map_or(0, |s| s.sorted[index]))
            } else if index == 1 {
                (Operator::Hash, sample.map_or(0, |s| s.0))
            } else {
                inputs.push(input);
                continue;
            };
            let runtime = match (stats, sample) {
                (None, _) => Runtime::NotRequested,
                (_, None) => Runtime::NeverExecuted,
                // Both blocking operations finish before a row can be read.
                _ => Runtime::measured(rows as u64, 1, None)
                    .with_time(times.and_then(|t| t.build[index]).map(|d| [d; 2])),
            };
            let output = plan.steps[input.id.0].output.clone();
            input.id = plan.step(
                op,
                vec![Edge {
                    child: input.id,
                    role: Role::Outer,
                }],
                output,
                runtime,
            );
            inputs.push(input);
        }
        let keys = vec![format!("({} = {})", inputs[0].key, inputs[1].key)];
        let op = Operator::Join {
            kind: match (pair.preserve_outer, pair.preserve_inner) {
                (true, true) => "Full",
                (true, false) => "Left",
                (false, true) => "Right",
                (false, false) => "Inner",
            },
            algorithm: if pair.hash {
                Algorithm::Hash(keys)
            } else {
                Algorithm::Merge(keys)
            },
            unique: verbose && inputs[1].unique,
            disabled: false,
            residual: Vec::new(),
            prefilter: None,
            rejected: None,
        };
        let children = vec![
            Edge {
                child: inputs[0].id,
                role: Role::Outer,
            },
            Edge {
                child: inputs[1].id,
                role: Role::Inner,
            },
        ];
        let output = if verbose {
            inputs.into_iter().flat_map(|p| p.fields).collect()
        } else {
            Vec::new()
        };
        plan.step(
            op,
            children,
            output,
            stats.map_or(Runtime::NotRequested, |s| {
                Runtime::measured(s.joined, 1, None).with_time(times.and_then(|t| t.join))
            }),
        );
        Ok(plan)
    }
}

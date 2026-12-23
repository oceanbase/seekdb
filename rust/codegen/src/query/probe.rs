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

//! Bind scalar probes in the scope of their outer input.

use super::{generate_block, join::join_inputs, Parameters, ResolveAggregate};
use crate::lower::{Lowering, LoweringError};
use optimizer::plan::{Probe, ProbeStrategy};
use scalar::InputSlot;
use LoweringError::Unsupported;

pub(super) fn lower_probes<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    probes: Vec<Probe<'_, T, I>>,
    outer_slots: &[Vec<u64>],
    outer_skip: usize,
    parameters: &mut Parameters,
) -> Result<Vec<executor::plan::ScalarProbe<T, I>>, E> {
    use executor::plan::{ProbeKind, ScalarProbe};
    let mut plans = Vec::with_capacity(probes.len());
    let width = outer_slots.iter().map(Vec::len).sum();
    for probe in probes {
        let (input, kind, independent) = match probe {
            Probe::Integer { input, strategy } => {
                let (input, slots, _) = join_inputs(resolve, input, outer_slots, parameters)?;
                let mut child = Lowering::correlated(
                    outer_slots.iter().chain(&slots).map(Vec::as_slice),
                    outer_slots.len(),
                );
                let local = |slot: Option<InputSlot>| {
                    slot.and_then(|slot| slot.0.checked_sub(width))
                        .map(InputSlot)
                        .ok_or(Unsupported)
                };
                match *strategy {
                    ProbeStrategy::FirstInteger { key, inner, output } => {
                        let inner = local(child.expression(&inner)?.input_slot())?;
                        let output = local(child.expression(&output)?.input_slot())?;
                        let key = child.expression(&key)?;
                        parameters.extend(child.parameter_types());
                        (input, ProbeKind::FirstInteger { key, inner, output }, false)
                    }
                    ProbeStrategy::IntegerExists { outer, inner } => {
                        let outer = child.expression(&outer)?.input_slot().ok_or(Unsupported)?;
                        let inner = local(child.expression(&inner)?.input_slot())?;
                        (input, ProbeKind::IntegerExists { outer, inner }, false)
                    }
                }
            }
            Probe::General {
                kind,
                independent,
                plan,
            } => {
                let (plan, _) = generate_block(resolve, *plan, outer_slots)?;
                parameters.extend(plan.parameter_types);
                let kind = match kind {
                    query::SubqueryKind::Scalar => ProbeKind::Scalar,
                    query::SubqueryKind::Array => ProbeKind::Array,
                    query::SubqueryKind::Set => ProbeKind::Exists,
                };
                (plan.plan.root, kind, independent)
            }
        };
        plans.push(ScalarProbe {
            input,
            kind,
            outer_skip,
            independent,
        });
    }
    Ok(plans)
}

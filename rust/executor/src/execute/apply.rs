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
use crate::plan::ScalarProbe;
use std::cell::{OnceCell, RefCell};

pub(super) struct Apply<'a, T, I> {
    pub outer: &'a PhysicalNode<T, I>,
    probes: &'a [ScalarProbe<T, I>],
    filters: &'a [std::sync::Arc<scalar::PhysicalExpr>],
    projection: Option<Project<'a>>,
    memory: &'a MemoryBudget,
}

pub(super) struct Cache {
    constants: Vec<OnceCell<ScalarValue>>,
    memberships: Vec<OnceCell<Option<inner::IntegerKeys>>>,
    lookups: Vec<OnceCell<Option<inner::FirstRows>>>,
    retained: RefCell<crate::memory::Reservation>,
}

impl<'a, T, I> Apply<'a, T, I> {
    pub fn new(node: &'a PhysicalNode<T, I>, memory: &'a MemoryBudget) -> Option<Self> {
        let (applied, projection) = match node {
            PhysicalNode::Projection { input, expressions } => (&**input, Some(expressions)),
            _ => (node, None),
        };
        let (applied, filters) = match applied {
            PhysicalNode::Filter { input, predicates } => (&**input, predicates.as_slice()),
            _ => (applied, &[][..]),
        };
        let PhysicalNode::ScalarApply { outer, probes } = applied else {
            return None;
        };
        Some(Self {
            outer,
            probes,
            filters,
            projection: projection.map(Project::new),
            memory,
        })
    }

    pub fn cache(&self) -> Box<Cache> {
        let probes = self.probes;
        let memory = self.memory;
        Box::new(Cache {
            constants: probes.iter().map(|_| OnceCell::new()).collect(),
            memberships: probes.iter().map(|_| OnceCell::new()).collect(),
            lookups: probes.iter().map(|_| OnceCell::new()).collect(),
            retained: RefCell::new(memory.reserve()),
        })
    }

    pub fn evaluate<R: StatementReader<Table = T, Index = I>>(
        &self,
        left: &[ScalarValue],
        cache: &Cache,
        params: &[ScalarValue],
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
    ) -> Result<Option<Vec<ScalarValue>>, R::Error> {
        let probes = self.probes;
        let memory = self.memory;
        // Treat each subquery as a lazy slot. CASE and COALESCE
        // must not evaluate a branch the expression never reads.
        let slots: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
        let get = |slot: usize| -> Result<&ScalarValue, Error> {
            if let Some(value) = left.get(slot) {
                return Ok(value);
            }
            let index = slot - left.len();
            let cell = slots.get(index).ok_or(scalar::Error::MissingInput)?;
            if let Some(value) = cache.constants[index].get() {
                return Ok(value);
            }
            let value = cell.get_or_init(|| {
                let parent = left
                    .get(probes[index].outer_skip..)
                    .ok_or(scalar::Error::MissingInput)?;
                if let crate::plan::ProbeKind::FirstInteger { key, inner, output } = &probes[index].kind {
                    let PhysicalNode::Scan { table, .. } = &probes[index].input else {
                        return Err(R::invalid_row());
                    };
                    return inner::first_integer(
                        &cache.lookups[index],
                        reader,
                        table,
                        || key.evaluate_with_values(parent, params, eval),
                        *inner,
                        *output,
                        control,
                        memory,
                    );
                }
                if let crate::plan::ProbeKind::IntegerExists { outer, inner } = probes[index].kind {
                    let PhysicalNode::Scan { table, .. } = &probes[index].input else {
                        return Err(R::invalid_row());
                    };
                    return inner::exists(
                        &cache.memberships[index],
                        reader,
                        table,
                        parent.get(outer.0),
                        inner,
                        control,
                        memory,
                    );
                }
                let context = EvalContext {
                    outer: Some(parent),
                    ..eval
                };
                let value = evaluate_probe(&probes[index], params, reader, control, context, memory)?;
                if probes[index].independent {
                    let mut reservation = cache.retained.borrow_mut();
                    reservation.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
                    cache.constants[index].get_or_init(|| value.clone());
                }
                Ok(value)
            });
            value.as_ref().map_err(|_| Error::InvalidRow)
        };
        let row = (|| -> Result<_, Error> {
            for filter in self.filters {
                let result = filter.evaluate_with_borrowed_input(
                    |slot, ty| Ok(get(slot.0)?.view(ty)?),
                    params,
                    eval,
                )?;
                if result.truth()? != scalar::Truth::True {
                    return Ok(None);
                }
            }
            match &self.projection {
                Some(project) => project.project_slots(get, params, eval).map(Some),
                None => (0..left.len() + probes.len())
                    .map(|slot| get(slot).cloned())
                    .collect::<Result<Vec<_>, _>>()
                    .map(Some),
            }
        })();
        // The borrowed input interface can only carry scalar errors.
        // Return the original storage or SQL error at this boundary.
        if row.is_err() {
            for slot in slots {
                if let Some(Err(error)) = slot.into_inner() {
                    return Err(error);
                }
            }
        }
        row.map_err(Into::into)
    }
}

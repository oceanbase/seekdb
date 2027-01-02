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

//! Compile a physical scalar once. Programs are independent of the
//! operator, row, parameter values and expression scratch space.

use crate::state::ProjectionMemo;
use crate::{Error, EvalContext, InputSlot, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::SqlType;
use std::{borrow::Cow, ops::Deref, sync::{Arc, OnceLock}};

mod comparison;
mod operation;
mod steps;

/// Only roots that are actually executed need a program. Keep the cache
/// off the debug representation so running a query does not change EXPLAIN.
#[derive(Default, Clone)]
pub(super) struct Compiled(OnceLock<Arc<Program>>);

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Compiled")
    }
}

impl Compiled {
    pub(super) fn get<'a>(&'a self, root: &PhysicalExpr) -> &'a Arc<Program> {
        self.0.get_or_init(|| Arc::new(Program::compile(root, &[])))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0.get().map_or(0, |program| {
            size_of::<Program>() + 2 * size_of::<usize>() + program.retained_bytes()
        })
    }
}

/// Row scopes share their explicit projection memo. Standalone and
/// parameterized calls allocate a memo only when the program needs one.
#[derive(Clone, Copy)]
pub(super) enum Frame<'a> {
    Local(usize),
    Projection(&'a ProjectionMemo<'a>),
    Row(&'a crate::ExpressionRow<'a>),
}

pub(super) enum Program {
    Load(Operand),
    Steps(steps::Steps),
}

// Eager parameter slices use SQL order. A lazy provider can number the
// same inputs differently. Bind both positions, never the provider or value.
pub(super) struct Parameter {
    pub(super) slot: usize,
    pub(super) source: usize,
    pub(super) ty: SqlType,
}

pub(super) enum Operand {
    Parameter(Parameter),
    Input(InputSlot, SqlType),
    Outer(InputSlot),
    Literal(ScalarValue),
}

// A stored composite can outlive the type layout that produced it. Bind
// those operands to steps to check their layouts in SQL evaluation order.
fn needs_record_check(expr: &PhysicalExpr) -> bool {
    let ty = expr.result_type().base_type();
    ty.is_composite() || ty.record_element().is_some()
}

impl Operand {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Literal(value) => value.retained_payload_bytes(),
            _ => 0,
        }
    }

    fn bind_parameter(slot: usize, ty: &SqlType, sources: &[usize]) -> Self {
        let source = sources.get(slot).copied().unwrap_or(slot);
        Self::Parameter(Parameter { slot, source, ty: ty.clone() })
    }

    fn bind(expr: &PhysicalExpr, sources: &[usize]) -> Option<Self> {
        if expr.projection_slot().is_some() || needs_record_check(expr) {
            return None;
        }
        match expr.kind() {
            Kind::Parameter { slot } => {
                Some(Self::bind_parameter(*slot, expr.result_type(), sources))
            }
            Kind::Input(slot) => Some(Self::Input(*slot, expr.result_type().clone())),
            Kind::OuterInput(slot) => Some(Self::Outer(*slot)),
            Kind::Constant(value) => Some(Self::Literal(value.clone())),
            _ => None,
        }
    }

    /// Parameters and literals need only value errors. Convert those at the
    /// consuming instruction, leaving full SQL errors to row accessors.
    #[inline]
    pub(super) fn parameter<'a>(
        &'a self,
        input: impl FnOnce(&Parameter) -> Result<&'a ScalarValue, values::Error>,
    ) -> Result<&'a ScalarValue, values::Error> {
        match self {
            Self::Parameter(param) => input(param),
            Self::Literal(value) => Ok(value),
            Self::Input(..) | Self::Outer(_) => Err(values::Error::MissingInput),
        }
    }
}

// Parameters and materialized rows lend values. Only an input adapter
// that can produce owned values (e.g. a storage view) needs Cow. Constants
// and outer slots are borrowed in both cases.
pub(super) trait InputValue<'a>: Deref<Target = ScalarValue> {
    fn borrowed(value: &'a ScalarValue) -> Self;
    fn materialize(self) -> ScalarValue;
}

impl<'a> InputValue<'a> for &'a ScalarValue {
    fn borrowed(value: &'a ScalarValue) -> Self { value }
    fn materialize(self) -> ScalarValue { self.clone() }
}

impl<'a> InputValue<'a> for Cow<'a, ScalarValue> {
    fn borrowed(value: &'a ScalarValue) -> Self { Cow::Borrowed(value) }
    fn materialize(self) -> ScalarValue { self.into_owned() }
}

impl Program {
    pub(super) fn compile(root: &PhysicalExpr, sources: &[usize]) -> Self {
        if let Some(leaf) = Operand::bind(root, sources) {
            return Self::Load(leaf);
        }
        Self::Steps(steps::Steps::compile(root, sources))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Steps(program) => program.retained_bytes(),
            Self::Load(operand) => operand.retained_bytes(),
        }
    }

    pub(super) fn scratch_width(&self) -> usize {
        match self {
            Self::Steps(steps) => steps.width,
            Self::Load(_) => 0,
        }
    }

    #[inline]
    pub(super) fn run<'a, V: InputValue<'a>, E>(
        &'a self,
        read: impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        frame: Frame<'_>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        match self {
            Self::Load(leaf) => Ok(read(leaf)?.materialize()),
            Self::Steps(steps) => steps.run(read, context, frame),
        }
    }
}

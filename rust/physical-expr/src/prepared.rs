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

//! Repeated evaluation of a bound SQL scalar without an input row.
//! Keep only the expression and its parameter contract. Services, interrupt
//! probes and scratch space belong to the execution that supplies the values.

use crate::workspace::Evaluation;
use crate::{Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::postgres::routines::Volatility;
use sql_types::SqlType;
use std::{ops::Range, sync::Arc};

pub struct PreparedExpression {
    root: Arc<PhysicalExpr>,
    parameters: Box<[SqlType]>,
    direct: Option<Range<usize>>,
}

impl PreparedExpression {
    /// Accept only immutable, row-independent operations over built-in types.
    /// Unknown node kinds keep the ordinary executor's lifecycle and semantics.
    pub fn prepare(root: &Arc<PhysicalExpr>, types: &[Option<SqlType>]) -> Option<Self> {
        fn supported(
            node: &PhysicalExpr,
            types: &[Option<SqlType>],
            remaining: &mut usize,
        ) -> bool {
            if *remaining == 0
                || node.projection_slot().is_some()
                || node.result_type().builtin().is_none()
            {
                return false;
            }
            *remaining -= 1;
            match node.kind() {
                Kind::Parameter { slot } => {
                    return types.get(*slot).and_then(Option::as_ref) == Some(node.result_type());
                }
                Kind::Call {
                    volatility: Volatility::Immutable,
                    ..
                } if !node.returns_set() => {}
                // Searched CASE uses ordinary boolean predicates. Simple
                // CASE may dispatch user-defined comparison functions.
                Kind::AssignSqlValue { input, target } if input.result_type() == target => {}
                Kind::Constant(_)
                | Kind::NativeCompare(..)
                | Kind::Case { selector: None, .. }
                | Kind::FirstNonNull { .. }
                | Kind::And(_)
                | Kind::Or(_)
                | Kind::Not(_)
                | Kind::Truth(_)
                | Kind::IsTruth { .. }
                | Kind::IsNull(_)
                | Kind::IsNotNull(_)
                | Kind::BinaryCast { .. }
                | Kind::CastInteger { .. } => {}
                _ => return false,
            }
            let mut valid = true;
            node.kind().visit_children(|child| {
                valid = valid && supported(child, types, remaining);
            });
            valid
        }

        let mut remaining = EvalContext::CHECK_INTERVAL;
        if types.len() > remaining || !supported(root, types, &mut remaining) {
            return None;
        }
        let direct = match root.kind() {
            Kind::Call { arguments, .. } => PhysicalExpr::parameter_range(arguments),
            _ => None,
        };
        Some(Self {
            root: root.clone(),
            parameters: types.iter().cloned().collect::<Option<_>>()?,
            direct,
        })
    }

    pub fn retained_bytes(&self) -> usize {
        self.root.retained_bytes() + std::mem::size_of_val(self.parameters.as_ref())
    }

    pub fn evaluate(
        &self,
        values: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        context.check_iteration(0)?;
        if values.len() != self.parameters.len() {
            return Err(Error::MissingInput);
        }
        for (value, ty) in values.iter().zip(&self.parameters) {
            value.validate_type(ty)?;
        }
        if let (Some(range), Kind::Call { function, .. }) = (&self.direct, self.root.kind()) {
            return Ok(function.invoke(&values[range.clone()], &context.functions)?);
        }
        self.root.eval(
            &|_, _| Err(Error::MissingInput),
            values,
            context,
            Evaluation::Standalone,
        )
    }
}

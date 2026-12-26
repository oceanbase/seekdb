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

//! A site's arguments live only during one invocation. Take the empty buffer
//! out before descending so a nested call can borrow its own slots freely.

use crate::{Error, EvalContext, PhysicalExpr, ScalarValue};
use sql_function::FunctionInfo;
use std::{cell::RefCell, sync::Arc};

#[derive(Default)]
pub struct ExpressionState {
    pub(super) array_membership: crate::postgres::ArrayMembership,
    arguments: RefCell<Vec<Vec<ScalarValue>>>,
}

impl ExpressionState {
    pub(super) fn invoke<'a>(
        &self,
        site: usize,
        function: &FunctionInfo,
        arguments: &'a [Arc<PhysicalExpr>],
        evaluate: impl Fn(&'a Arc<PhysicalExpr>) -> Result<ScalarValue, Error>,
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let mut values = {
            let mut slots = self.arguments.borrow_mut();
            if slots.len() <= site {
                slots.resize_with(site + 1, Vec::new);
            }
            std::mem::take(&mut slots[site])
        };
        let result = (|| {
            values.reserve(arguments.len());
            for (index, argument) in arguments.iter().enumerate() {
                context.check_iteration(index)?;
                values.push(evaluate(argument)?);
            }
            Ok(function.invoke(&values, &context.functions)?)
        })();
        // Drop owned strings and decimals on both success and failure.
        values.clear();
        self.arguments.borrow_mut()[site] = values;
        result
    }
}

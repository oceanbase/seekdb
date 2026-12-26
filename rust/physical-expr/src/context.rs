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

//! Per-execution bindings and services for expression evaluation.

use crate::{
    AssignmentDiagnostic, AssignmentMode, AssignmentSite, Error, ExecControl, ExpressionState,
};
use charset::CharacterSet;
use sql_function::FunctionContext;
use values::ScalarValue;

/// State and services belong to the current execution, never to a cached plan.
#[derive(Clone, Copy)]
pub struct EvalContext<'a> {
    pub generic_plan: bool,
    pub outer: Option<&'a [ScalarValue]>,
    pub statement_timestamp: Option<i64>,
    pub notice: Option<&'a dyn Fn(String)>,
    pub functions: FunctionContext<'a>,
    pub state: &'a ExpressionState,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
    pub assignment_mode: AssignmentMode,
    pub assignment_site: Option<AssignmentSite>,
    pub control: ExecControl<'a>,
    pub interrupt_poll: Option<&'a crate::InterruptPoll>,
}

pub enum Warning<'a> {
    InvalidEncoding {
        charset: CharacterSet,
        suffix: &'a [u8],
    },
    Assignment(AssignmentDiagnostic),
}

pub fn with_standalone_context<R>(run: impl FnOnce(EvalContext<'_>) -> R) -> R {
    sql_function::with_standalone_context(|functions| {
        run(EvalContext::new(
            functions,
            &ExpressionState::default(),
            ExecControl::default(),
        ))
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn with_test_context<R>(run: impl FnOnce(EvalContext<'_>) -> R) -> R {
    sql_function::test_support::with_context(|functions| {
        run(EvalContext::new(
            functions,
            &ExpressionState::default(),
            ExecControl::default(),
        ))
    })
}

impl<'a> EvalContext<'a> {
    #[inline]
    pub fn new(
        functions: FunctionContext<'a>,
        state: &'a ExpressionState,
        control: ExecControl<'a>,
    ) -> Self {
        Self {
            functions,
            state,
            control,
            interrupt_poll: None,
            generic_plan: false,
            outer: None,
            notice: None,
            statement_timestamp: None,
            warning: None,
            assignment_mode: AssignmentMode::default(),
            assignment_site: None,
        }
    }

    pub fn with_control<'execution>(
        self,
        control: &'execution ExecControl<'execution>,
    ) -> EvalContext<'execution>
    where
        'a: 'execution,
    {
        EvalContext {
            control: *control,
            interrupt_poll: None,
            functions: FunctionContext {
                control,
                ..self.functions
            },
            ..self
        }
    }

    pub(super) const CHECK_INTERVAL: usize = 64;

    #[inline]
    pub fn check_iteration(&self, index: usize) -> Result<(), Error> {
        if index == 0 {
            if let Some(poll) = self.interrupt_poll {
                return poll.check(&self.control).map_err(Error::Interrupted);
            }
        }
        if index.is_multiple_of(Self::CHECK_INTERVAL) {
            self.control.check().map_err(Error::Interrupted)?;
        }
        Ok(())
    }
}

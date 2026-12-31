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

/// A row binding lives only for the current invocation of a correlated plan.
/// Its source may be a selected batch position or a pair of join inputs.
#[derive(Clone, Copy)]
pub struct OuterBindings<'a> {
    width: usize,
    read: &'a dyn Fn(usize) -> Result<ScalarValue, Error>,
}

impl<'a> OuterBindings<'a> {
    pub fn new(width: usize, read: &'a dyn Fn(usize) -> Result<ScalarValue, Error>) -> Self {
        Self { width, read }
    }

    pub fn len(self) -> usize {
        self.width
    }

    pub fn is_empty(self) -> bool {
        self.width == 0
    }

    pub fn value(self, slot: usize) -> Result<ScalarValue, Error> {
        if slot >= self.width {
            return Err(Error::MissingInput);
        }
        (self.read)(slot)
    }
}

impl Default for OuterBindings<'_> {
    fn default() -> Self {
        Self::new(0, &|_| Err(Error::MissingInput))
    }
}

/// State and services belong to the current execution, never to a cached plan.
#[derive(Clone, Copy)]
pub struct EvalContext<'a> {
    pub generic_plan: bool,
    pub outer: Option<OuterBindings<'a>>,
    pub statement_timestamp: Option<i64>,
    pub notice: Option<&'a dyn Fn(String)>,
    pub functions: FunctionContext<'a>,
    pub state: &'a ExpressionState,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
    pub assignment_mode: AssignmentMode,
    pub assignment_site: Option<AssignmentSite>,
    pub control: ExecControl<'a>,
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

impl<'a> EvalContext<'a> {
    pub fn new(
        functions: FunctionContext<'a>,
        state: &'a ExpressionState,
        control: ExecControl<'a>,
    ) -> Self {
        Self {
            functions,
            state,
            control,
            generic_plan: false,
            outer: None,
            notice: None,
            statement_timestamp: None,
            warning: None,
            assignment_mode: AssignmentMode::default(),
            assignment_site: None,
        }
    }

    /// Standalone expressions and aggregate transitions share their
    /// execution's cache until an operator supplies the current batch.
    pub fn column_cache(self) -> &'a column_batch::VectorCache {
        match self.functions.batch_row {
            Some((_, cache)) => cache,
            None => self.state.cache.get_or_init(|| self.functions.services.column_cache()),
        }
    }

    pub fn at<'row>(self, position: usize, cache: &'row column_batch::VectorCache) -> EvalContext<'row>
    where
        'a: 'row,
    {
        EvalContext {
            functions: FunctionContext { batch_row: Some((position, cache)), ..self.functions },
            ..self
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
            functions: FunctionContext {
                control,
                ..self.functions
            },
            ..self
        }
    }

    pub fn check_iteration(self, index: usize) -> Result<(), Error> {
        if index.is_multiple_of(64) {
            self.control.check().map_err(Error::Interrupted)?;
        }
        Ok(())
    }
}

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

use std::{cell::RefCell, collections::BTreeMap};

use parser::Node;
use sql_error::{Diagnostic, SqlState};
use ::sql_types::SqlType;

/// Shared by all uses of a parameter in one PostgreSQL statement. A type
/// inferred later does not retroactively type an earlier unconstrained use.
#[derive(Default)]
pub struct ParameterInference {
    inferred: RefCell<BTreeMap<usize, SqlType>>,
    untyped: RefCell<Vec<usize>>,
}

impl ParameterInference {
    pub fn get(&self, index: usize) -> Option<SqlType> {
        self.inferred.borrow().get(&index).cloned()
    }

    pub(crate) fn infer(&self, index: usize, ty: &SqlType) -> error::Result<()> {
        if self.inferred.borrow_mut().entry(index).or_insert_with(|| ty.clone()) != ty {
            return Err(Diagnostic::error(
                SqlState::AMBIGUOUS_PARAMETER,
                format!("inconsistent types deduced for parameter ${}", index + 1),
            )
            .into());
        }
        Ok(())
    }

    pub(crate) fn record_untyped(&self, index: usize) {
        self.untyped.borrow_mut().push(index);
    }

    pub(crate) fn check(&self) -> error::Result<()> {
        let untyped = self.untyped.borrow();
        let Some(&first) = untyped.iter().min() else { return Ok(()) };
        // PostgreSQL checks inconsistent occurrences before unknown slots.
        let inferred = self.inferred.borrow();
        let (index, state) = match untyped.iter().find(|index| inferred.contains_key(index)) {
            Some(&index) => (index, SqlState::AMBIGUOUS_PARAMETER),
            None => (first, SqlState::INDETERMINATE_DATATYPE),
        };
        Err(Diagnostic::error(
            state,
            format!("could not determine data type of parameter ${}", index + 1),
        )
        .into())
    }
}

pub enum ParameterLookup {
    Prepare(Option<SqlType>),
    Value(SqlType),
    Missing,
    Undefined,
    Unsupported,
}

pub use query::BoundParameter;

pub trait ParameterFacts {
    fn routine_result(&self) -> Option<&SqlType> { None }
    fn routine_argument(&self, _path: &[Node]) -> Option<query::BoundParameter> { None }
    fn parameter(&self, index: usize) -> ParameterLookup;
    fn projection_template(&self, projection: &Node) -> Option<ProjectionTemplate>;
}

pub use query::ProjectionTemplate;

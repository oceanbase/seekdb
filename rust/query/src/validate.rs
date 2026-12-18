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

//! Local invariants shared by the query walk and catalog codec.
use crate::{Expr, Predicate};
use sql_types::Oid;

fn boolean(expr: &Expr) -> bool {
    expr.try_return_type()
        .is_some_and(|ty| ty.base_type().oid() == Oid::BOOL)
}

impl Predicate {
    pub(crate) fn valid_condition_inputs(&self) -> bool {
        match self {
            Self::Not(expr) | Self::Truth(expr) => boolean(expr),
            Self::Logical { operands, .. } => !operands.is_empty() && operands.iter().all(boolean),
            _ => true,
        }
    }
}

impl Expr {
    pub(crate) fn valid_condition_inputs(&self) -> bool {
        match self {
            Self::Predicate(predicate) => predicate.valid_condition_inputs(),
            Self::Case(case) if case.operand.is_none() => {
                case.arms.iter().all(|[condition, _]| boolean(condition))
            }
            Self::Aggregate(aggregate) => aggregate.filter.as_ref().is_none_or(boolean),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_nodes_require_typed_boolean_operands() {
        let number = Expr::SignedInteger {
            value: 1,
            length: 1,
            precision: 1,
        };
        assert!(!Predicate::Truth(number.clone()).valid_condition_inputs());
        assert!(!Predicate::Not(Expr::Null).valid_condition_inputs());
        assert!(!Predicate::Logical {
            operator: crate::LogicalOperator::And,
            operands: vec![Expr::Boolean(false), number],
        }
        .valid_condition_inputs());
        assert!(Predicate::Truth(Expr::Boolean(true)).valid_condition_inputs());
    }
}

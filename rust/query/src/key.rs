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

use crate::{Comparison, ComparisonOperator};

// Dates count days, timestamps count microseconds and crossing the time
// zone boundary requires the session zone. A residual SQL comparison
// cannot recover a matching pair discarded by a raw hash or range probe.
fn needs_calendar_conversion(a: sql_types::Oid, b: sql_types::Oid) -> bool {
    use sql_types::Oid;
    let calendar = |ty| matches!(ty, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ);
    a != b && (calendar(a) || calendar(b))
}

pub fn signed_key_pair(a: &sql_types::SqlType, b: &sql_types::SqlType) -> bool {
    a.is_signed_integer() && b.is_signed_integer() && !needs_calendar_conversion(a.oid(), b.oid())
}

/// Native key probes rely on the comparison's original ordering. A remapped
/// operator must still execute as a filter, even if its SQL spelling is unchanged.
pub fn key_comparison(operator: ComparisonOperator) -> Option<Comparison> {
    match operator {
        ComparisonOperator::UserComparison(_)
        | ComparisonOperator::NamedComparison { .. }
        | ComparisonOperator::HashedMembership { .. } => None,
        ComparisonOperator::Native(_) | ComparisonOperator::BooleanTest => operator.operation(),
        ComparisonOperator::Catalog(procedure) => {
            use sql_types::postgres::builtins::{operator, OperatorName};
            let original = operator(procedure.operator?)?;
            let OperatorName::Comparison(operation) = original.name else {
                return None;
            };
            if matches!(original.procedure.args(), [a, b] if needs_calendar_conversion(*a, *b)) {
                return None;
            }
            // Enum equality keys use stable member identities, which need
            // not follow the declared order after ALTER TYPE ADD VALUE.
            if original.procedure.args().contains(&sql_types::Oid::ANYENUM)
                && operation != Comparison::Eq
            {
                return None;
            }
            (original.procedure.oid == procedure.oid).then_some(operation)
        }
    }
}

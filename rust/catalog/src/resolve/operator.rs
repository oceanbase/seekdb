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

//! Resolve pg_operator and verify its operands against the referenced pg_proc entry.

use super::*;

impl Resolver<'_, '_> {
    pub(super) fn operator_candidates(
        self,
        symbol: &str,
        args: &[Option<Oid>],
    ) -> Result<Vec<Routine>> {
        // With one unknown operand, try the known type on both sides first.
        let operands = match args {
            [Some(right)] => Some((Oid::INVALID, *right)),
            [left, right] => left.or(*right).zip(right.or(*left)),
            _ => None,
        };
        if let Some((left, right)) = operands {
            if let Some(row) = self
                .reader
                .operator_by_signature(symbol, left, right, PG_CATALOG)?
            {
                return Ok(vec![self.operator_row(row)?]);
            }
        }
        self.reader
            .operators_named(symbol)?
            .into_iter()
            .filter(|row| row.oprnamespace == PG_CATALOG && (row.oprleft == Oid::INVALID) == (args.len() == 1))
            .map(|row| self.operator_row(row))
            .collect()
    }

    pub(super) fn operator_by_oid(self, oid: Oid) -> Result<Routine> {
        self.operator_row(self.reader.require::<Operator>(oid)?)
    }

    fn operator_row(self, row: Operator) -> Result<Routine> {
        // An installed kernel is not proof of a visible pg_proc declaration.
        // Share this lookup with stored calls, including unary operators.
        let function = self.procedure_by_oid(row.oprcode)?;
        let (left, right) = match *function.args {
            [right] => (Oid::INVALID, right),
            [left, right] => (left, right),
            _ => return Err(Error::InvalidCatalog),
        };
        if function.kind != ProcedureKind::Function
            || row.oid == Oid::INVALID
            || row.oprkind != if left == Oid::INVALID { "l" } else { "b" }
            || row.oprleft != left
            || row.oprright != right
            || row.oprresult != function.result
            || (row.oid < Oid(crate::FIRST) && row.oprnamespace != PG_CATALOG)
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Routine {
            operator: Some(row.oid),
            ..function
        })
    }
}

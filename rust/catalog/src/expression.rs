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

use crate::{Error, Result};
use row_store::{RowCodec, RowExpression};
use values::ScalarValue;

pub type RowExpressionCompiler = fn(&query::Expr, &[u64]) -> Result<RowExpression>;

/// NOT VALID still checks new writes. NOT ENFORCED also disables that check.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Validated,
    NotValid,
    NotEnforced,
}

impl CheckState {
    pub fn enforced(self) -> bool {
        self != Self::NotEnforced
    }

    pub fn validated(self) -> bool {
        self == Self::Validated
    }

    pub(crate) fn from_constraint(row: &crate::records::Constraint) -> Self {
        if row.conenforced == 0 {
            Self::NotEnforced
        } else if row.convalidated == 0 {
            Self::NotValid
        } else {
            Self::Validated
        }
    }
}

enum CheckTarget {
    Row,
    Domain { slot: usize, name: String },
}

pub struct Check {
    target: CheckTarget,
    pub(crate) name: String,
    program: RowExpression,
}

impl Check {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn compile(
        compiler: RowExpressionCompiler,
        codec: &RowCodec,
        virtuals: &query::VirtualColumns,
        name: String,
        expression: &query::Expr,
    ) -> Result<Self> {
        let slots: Vec<_> = codec.columns().iter().map(|c| c.id).collect();
        let mut expanded;
        let expression = if virtuals.is_empty() {
            expression
        } else {
            expanded = expression.clone();
            virtuals.expand_row(&mut expanded);
            &expanded
        };
        Ok(Self {
            target: CheckTarget::Row,
            name,
            program: compiler(expression, &slots)?,
        })
    }

    pub fn verify(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(table, row, notice, false)
    }

    pub fn validate_existing(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(table, row, notice, true)
    }

    fn verify_row(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        existing: bool,
    ) -> error::Result<()> {
        let input = match &self.target {
            CheckTarget::Row => row,
            CheckTarget::Domain { slot, .. } => {
                std::slice::from_ref(row.get(*slot).ok_or(Error::InvalidCatalog)?)
            }
        };
        match self.program.evaluate_with_notice(input, notice)?.as_i64().map_err(|_| Error::InvalidCatalog)? {
            Some(1) | None => Ok(()),
            Some(0) if let CheckTarget::Domain { name, .. } = &self.target => {
                Err(Error::DomainCheckViolation {
                    domain: name.clone(),
                    constraint: self.name.clone(),
                }.into())
            }
            Some(0) if existing => Err(Error::InvalidCheckData {
                table: table.into(),
                constraint: self.name.clone(),
            }.into()),
            Some(0) => Err(Error::CheckViolation {
                table: table.into(),
                constraint: self.name.clone(),
            }
            .into()),
            _ => Err(Error::InvalidCatalog.into()),
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.name.capacity() + self.program.heap_bytes() + match &self.target {
            CheckTarget::Row => 0,
            CheckTarget::Domain { name, .. } => name.capacity(),
        }
    }
}

impl crate::storage::Reader<'_> {
    /// Bind VALUE to the final slot. DML checks all domains, while ALTER
    /// checks only columns whose type or value is being introduced.
    pub(crate) fn domain_checks(
        self,
        codec: &RowCodec,
        affected: impl Fn(u64) -> bool,
    ) -> Result<Vec<Check>> {
        let mut checks = Vec::new();
        for (slot, column) in codec.columns().iter().enumerate() {
            let Some(ty) = Some(&column.column_type.sql_type).filter(|ty| ty.is_domain()) else {
                continue;
            };
            if !affected(column.id) {
                continue;
            }
            let domain = self.require::<crate::records::TypeDefinition>(ty.oid())?;
            let name = domain.typname.clone();
            for parent in self.domain_chain(domain)?.into_iter().rev() {
                for c in self.children::<crate::records::Constraint>(crate::Oid(2666), parent.oid)? {
                    let expr = self.domain_check(&c)?;
                    let compile = self.compiler.ok_or(Error::UnsupportedConstraint)?;
                    checks.push(Check {
                        target: CheckTarget::Domain { slot, name: name.clone() },
                        name: c.conname,
                        program: compile(&expr, &[1])?,
                    });
                }
            }
        }
        Ok(checks)
    }
}

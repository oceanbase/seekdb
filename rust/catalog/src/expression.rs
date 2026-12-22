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

use crate::{Error, Oid, Resolver, Result, FIRST};
use query::{codec, Expr};
use row_store::{RowCodec, RowExpression};
use values::ScalarValue;

pub type RowExpressionCompiler = fn(&query::Expr, &[u64]) -> Result<RowExpression>;

// Index keys, partition bounds and statistics retain the result type even
// when it is only implied by a function signature. Restore exactly the same edges on load.
fn reference_results(refs: &mut codec::References, values: &[Expr]) {
    refs.row_types.extend(values.iter().filter_map(Expr::try_return_type)
        .map(|ty| ty.oid()).filter(|id| *id >= Oid(FIRST)));
}

pub(crate) fn load_expressions(
    resolver: &Resolver<'_, '_>,
    owner: Oid,
    data: &str,
) -> Result<(Vec<Expr>, codec::References)> {
    let (values, mut refs) = codec::decode_expressions(owner, data.as_bytes(), resolver)
        .map_err(|_| Error::InvalidCatalog)?;
    reference_results(&mut refs, &values);
    Ok((values, refs))
}

pub(crate) fn store_expressions(
    resolver: &Resolver<'_, '_>,
    owner: Oid,
    expressions: Vec<Expr>,
    refs: &mut codec::References,
) -> Result<Option<String>> {
    if expressions.is_empty() {
        return Ok(None);
    }
    reference_results(refs, &expressions);
    let (bytes, dependencies) = codec::encode_expressions(owner, expressions, resolver)
        .map_err(|err| match err {
            codec::Error::StaleDefinition => Error::Transaction(error::transaction::Failure::StaleSchema),
            codec::Error::Catalog(err) => err,
            _ => Error::UnsupportedConstraint,
        })?;
    refs.merge(dependencies);
    Ok(Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?))
}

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

    /// Only a transition to enforced requires validation of existing rows.
    /// A redundant ENFORCED clause keeps NOT VALID intact.
    pub fn with_enforcement(self, enabled: bool) -> Self {
        match (self, enabled) {
            (_, false) => Self::NotEnforced,
            (Self::NotEnforced, true) => Self::Validated,
            _ => self,
        }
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
    Domain { slot: usize, schema: String, name: String },
}

pub struct Check {
    target: CheckTarget,
    pub(crate) name: String,
    program: RowExpression,
    pub(crate) calls: Box<[Oid]>,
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
            calls: expression.called_functions().into_iter().collect(),
        })
    }

    pub fn verify(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(table, row, notice, None)
    }

    pub fn validate_existing(
        &self,
        table: &crate::Relation,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(&table.name, row, notice, Some(&table.schema_name))
    }

    pub fn accepts_domain_value(
        &self, value: &ScalarValue, notice: Option<&dyn Fn(String)>,
    ) -> error::Result<bool> {
        self.accepts(std::slice::from_ref(value), notice)
    }

    fn accepts(&self, input: &[ScalarValue], notice: Option<&dyn Fn(String)>) -> error::Result<bool> {
        match self.program.evaluate_with_notice(input, notice)?.as_i64().map_err(|_| Error::InvalidCatalog)? {
            Some(1) | None => Ok(true),
            Some(0) => Ok(false),
            _ => Err(Error::InvalidCatalog.into()),
        }
    }

    fn verify_row(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        existing_schema: Option<&str>,
    ) -> error::Result<()> {
        let input = match &self.target {
            CheckTarget::Row => row,
            CheckTarget::Domain { slot, .. } => {
                std::slice::from_ref(row.get(*slot).ok_or(Error::InvalidCatalog)?)
            }
        };
        match self.accepts(input, notice)? {
            true => Ok(()),
            false if let CheckTarget::Domain { schema, name, .. } = &self.target => {
                Err(Error::DomainCheckViolation {
                    schema: schema.clone(),
                    domain: name.clone(),
                    constraint: self.name.clone(),
                }.into())
            }
            false if let Some(schema) = existing_schema => Err(Error::InvalidCheckData {
                schema: schema.into(),
                table: table.into(),
                constraint: self.name.clone(),
            }.into()),
            false => Err(Error::CheckViolation {
                table: table.into(),
                constraint: self.name.clone(),
            }
            .into()),
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.calls) + self.name.capacity() + self.program.heap_bytes() + match &self.target {
            CheckTarget::Row => 0,
            CheckTarget::Domain { schema, name, .. } => schema.capacity() + name.capacity(),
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
            self.append_domain_checks(ty.oid(), slot, &mut checks)?;
        }
        Ok(checks)
    }

    pub(crate) fn compile_domain_check(
        self, c: &crate::records::Constraint, slot: usize, domain: &crate::records::TypeDefinition,
    ) -> Result<Check> {
        let expr = self.domain_check(c)?;
        let compile = self.compiler.ok_or(Error::UnsupportedConstraint)?;
        Ok(Check {
            target: CheckTarget::Domain {
                slot,
                schema: self.require::<crate::records::Namespace>(domain.typnamespace)?.nspname,
                name: domain.typname.clone(),
            },
            name: c.conname.clone(),
            program: compile(&expr, &[1])?,
            calls: expr.called_functions().into_iter().collect(),
        })
    }

    pub(crate) fn append_domain_checks(self, oid: Oid, slot: usize, checks: &mut Vec<Check>) -> Result<()> {
        let domain = self.require::<crate::records::TypeDefinition>(oid)?;
        let chain = self.domain_chain(domain)?;
        let target = chain.first().ok_or(Error::InvalidCatalog)?;
        for parent in chain.iter().rev() {
            let mut constraints = self.children::<crate::records::Constraint>(Oid(2666), parent.oid)?;
            constraints.sort_by(|a, b| a.conname.cmp(&b.conname));
            for c in constraints {
                checks.push(self.compile_domain_check(&c, slot, target)?);
            }
        }
        Ok(())
    }
}

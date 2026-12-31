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

/// Refuse to evaluate a SECURITY DEFINER body whose owner lacks EXECUTE on
/// a function in it. Every program without a session passes this check.
pub fn apply_owner_rights(rights: query::OwnerRights, program: RowExpression) -> RowExpression {
    match rights {
        query::OwnerRights::Unneeded => program,
        query::OwnerRights::Granted => program.with_privileges(None::<fn() -> error::Error>),
        query::OwnerRights::Denied(kind, name) =>
            program.with_privileges(Some(move || Error::RelationPermission(kind, name.clone()).into())),
    }
}

pub type RowExpressionCompiler = fn(&query::Expr, &[u64]) -> Result<RowExpression>;

/// Keep the catalog Var in stored definitions so LIKE and inheritance can
/// rebind it. Only the executable scalar knows the actual owning relation.
pub(crate) fn specialize_tableoid(expr: &Expr, owner: Oid) -> std::borrow::Cow<'_, Expr> {
    let id = query::CatalogColumnId(crate::TABLE_OID_COLUMN);
    if !expr.references_column(id) {
        return std::borrow::Cow::Borrowed(expr);
    }
    let mut value = expr.clone();
    value.substitute_columns(&mut |var, level| {
        (level == 0 && var.catalog_id() == Some(id)).then(|| Expr::Call {
            sql: None,
            function: query::Function::Cast,
            operands: vec![Expr::SignedInteger { value: owner.into(), length: 10, precision: 10 }].into(),
            return_type: sql_types::Oid::OID.sql_type(),
            nullable: false,
        })
    });
    std::borrow::Cow::Owned(value)
}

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

#[derive(Clone, Copy)]
enum DomainSource {
    Column,
    RangeBounds,
    ArrayElement { base: Option<Oid>, modifier: i32 },
}

enum CheckTarget {
    Row(Oid),
    Domain { slot: usize, name: String, schema: String, source: DomainSource },
}

enum CheckProgram {
    Expression(RowExpression),
    DomainNotNull,
}

pub struct Check {
    target: CheckTarget,
    pub(crate) name: String,
    program: CheckProgram,
    pub(crate) calls: Box<[Oid]>,
}

impl Check {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn privileged(&self) -> bool {
        matches!(&self.program, CheckProgram::Expression(program) if program.privileged())
    }

    pub(crate) fn compile(
        compiler: RowExpressionCompiler,
        owner: Oid,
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
        if expression.requires_session_routine() {
            return Err(Error::UnsupportedConstraint);
        }
        Ok(Self {
            target: CheckTarget::Row(owner),
            name,
            program: CheckProgram::Expression(compiler(&specialize_tableoid(expression, owner), &slots)?),
            calls: expression.called_functions().into_iter().collect(),
        })
    }

    pub fn verify(
        &self,
        table: &str,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(table, row, notice, None, None)
    }

    pub fn verify_with_calls(
        &self, table: &str, row: &[ScalarValue], notice: Option<&dyn Fn(String)>,
        calls: &row_store::RowCall<'_>,
    ) -> error::Result<()> {
        self.verify_row(table, row, notice, None, Some(calls))
    }

    pub fn validate_existing(
        &self,
        table: &crate::Relation,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        self.verify_row(&table.name, row, notice, Some(&table.schema_name), None)
    }

    pub fn accepts_domain_value(
        &self, value: &ScalarValue, notice: Option<&dyn Fn(String)>,
    ) -> error::Result<bool> {
        self.accepts(std::slice::from_ref(value), notice, None, None)
    }

    fn accepts(&self, input: &[ScalarValue], notice: Option<&dyn Fn(String)>, relation: Option<(Oid, &str)>,
        calls: Option<&row_store::RowCall<'_>>) -> error::Result<bool> {
        let program = match &self.program {
            CheckProgram::Expression(expr) => expr,
            CheckProgram::DomainNotNull => {
                let CheckTarget::Domain { name, schema, .. } = &self.target else { return Err(Error::InvalidCatalog.into()) };
                if input.first().ok_or(Error::InvalidCatalog)?.is_null() {
                    return Err(Error::DomainNull { domain: name.clone(), schema: schema.clone() }.into());
                }
                return Ok(true);
            }
        };
        match program.evaluate_with_calls(input, notice, relation, calls)?.as_i64().map_err(|_| Error::InvalidCatalog)? {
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
        calls: Option<&row_store::RowCall<'_>>,
    ) -> error::Result<()> {
        if let CheckTarget::Domain { slot, name, schema, source: DomainSource::ArrayElement { base, modifier } } = &self.target {
            let value = row.get(*slot).ok_or(Error::InvalidCatalog)?;
            let Some(bytes) = value.as_bytes().map_err(|_| Error::InvalidCatalog)? else {
                return Ok(());
            };
            let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
            let array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
                .ok_or(Error::InvalidCatalog)?;
            for item in array.elements {
                let mut value = item.map_or(ScalarValue::NULL, |s| ScalarValue::binary(s.into_bytes().into()));
                if let Some(oid) = base.filter(|_| !value.is_null()) {
                    let input = sql_types::postgres::routines::SessionFunction::ArrayDomainInput(oid, *modifier);
                    value = calls.ok_or(Error::UnsupportedConstraint)?(input, &[value])?;
                }
                if !self.accepts(std::slice::from_ref(&value), notice, None, calls)? {
                    return Err(Error::DomainCheckViolation {
                        schema: schema.clone(), domain: name.clone(), constraint: self.name.clone(),
                    }.into());
                }
            }
            return Ok(());
        }
        if let CheckTarget::Domain { slot, name, schema, source: DomainSource::RangeBounds } = &self.target {
            let value = row.get(*slot).ok_or(Error::InvalidCatalog)?;
            let Some(bytes) = value.as_bytes().map_err(|_| Error::InvalidCatalog)? else { return Ok(()) };
            if bytes == b"empty" { return Ok(()); }
            let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
            let (lo, hi, _) = sql_types::postgres::range_bounds(text).ok_or(Error::InvalidCatalog)?;
            for endpoint in [lo, hi].into_iter().flatten() {
                if !self.accepts(&[ScalarValue::integer(endpoint)], notice, None, calls)? {
                    return Err(Error::DomainCheckViolation {
                        schema: schema.clone(), domain: name.clone(), constraint: self.name.clone(),
                    }.into());
                }
            }
            return Ok(());
        }
        let (input, relation) = match &self.target {
            CheckTarget::Row(owner) => (row, Some((*owner, table))),
            CheckTarget::Domain { slot, .. } => {
                (std::slice::from_ref(row.get(*slot).ok_or(Error::InvalidCatalog)?), None)
            }
        };
        match self.accepts(input, notice, relation, calls)? {
            true => Ok(()),
            false if let CheckTarget::Domain { name, schema, .. } = &self.target => {
                Err(Error::DomainCheckViolation {
                    schema: schema.clone(), domain: name.clone(),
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
        std::mem::size_of_val(&*self.calls) + self.name.capacity() + match &self.program {
            CheckProgram::Expression(expr) => expr.heap_bytes(),
            CheckProgram::DomainNotNull => 0,
        } + match &self.target {
            CheckTarget::Row(_) => 0,
            CheckTarget::Domain { name, schema, .. } => name.capacity() + schema.capacity(),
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
            if !affected(column.id) { continue; }
            let ty = &column.column_type.sql_type;
            if ty.is_domain() {
                self.append_domain_checks(self.resolver(), ty.oid(), slot, &mut checks)?;
            } else {
                let (domain, source) = if let Some(domain) = ty.range_subtype().filter(|oid| *oid >= Oid(FIRST)) {
                    (domain, DomainSource::RangeBounds)
                } else if let Some(element) = ty.record_element() {
                    if self.require::<crate::records::TypeDefinition>(element)?.typtype != "d" {
                        continue;
                    }
                    let ty = self.resolver().domain_type(element)?.ok_or(Error::InvalidCatalog)?;
                    let base = ty.base_type();
                    (element, DomainSource::ArrayElement { base: base.builtin(), modifier: base.typmod() })
                } else {
                    continue;
                };
                let start = checks.len();
                self.append_domain_checks(self.resolver(), domain, slot, &mut checks)?;
                for check in &mut checks[start..] {
                    if let CheckTarget::Domain { source: target, .. } = &mut check.target {
                        *target = source;
                    }
                }
            }
        }
        Ok(checks)
    }

    pub(crate) fn compile_domain_check(
        self, c: &crate::records::Constraint, slot: usize, name: &str, ns: Oid,
    ) -> Result<Check> {
        let expr = self.domain_check(c)?;
        let compile = self.compiler.ok_or(Error::UnsupportedConstraint)?;
        Ok(Check {
            target: CheckTarget::Domain {
                slot, source: DomainSource::Column, name: name.into(),
                schema: self.require::<crate::records::Namespace>(ns)?.nspname,
            },
            name: c.conname.clone(),
            program: CheckProgram::Expression(compile(&expr, &[1])?),
            calls: expr.called_functions().into_iter().collect(),
        })
    }

    pub(crate) fn append_domain_checks(self, resolver: Resolver<'_, '_>, oid: Oid, slot: usize, checks: &mut Vec<Check>) -> Result<()> {
        let domain = self.require::<crate::records::TypeDefinition>(oid)?;
        let name = domain.typname.clone();
        let ns = domain.typnamespace;
        if domain.is_base_definition() { return Ok(()); }
        let chain = self.domain_chain(domain)?;
        if chain.iter().any(|d| d.typnotnull != 0) {
            checks.push(Check {
                target: CheckTarget::Domain {
                    slot, source: DomainSource::Column, name: name.clone(),
                    schema: self.require::<crate::records::Namespace>(ns)?.nspname,
                },
                name: String::new(),
                program: CheckProgram::DomainNotNull,
                calls: Box::default(),
            });
        }
        for parent in chain.into_iter().rev() {
            let mut constraints = self.children::<crate::records::Constraint>(Oid(2666), parent.oid)?;
            constraints.sort_by(|a, b| a.conname.cmp(&b.conname));
            for c in constraints.into_iter().filter(|c| c.contype == "c") {
                // Predefined domains can live outside the visible schemas.
                let label = if oid < Oid(FIRST) { resolver.format_type(oid, None)? } else { name.clone() };
                checks.push(self.compile_domain_check(&c, slot, &label, ns)?);
            }
        }
        Ok(())
    }
}

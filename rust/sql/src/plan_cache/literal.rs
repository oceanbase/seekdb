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

//! Extract integer literals from parsed predicates. Only the changing
//! token is parameterized. Admission and lifetime belong to PlanCache.
use super::{
    dependency::{template_table, ReadDependency},
    eligibility::{direct_read, parameterized_key, qualified},
    PlanCache, ReadExecution,
};
use crate::select::{self, AnalyzedSelect, ReadPlan, SelectPurpose};
use ::plan_cache::{Key, PlanTemplate, PreparedQuery, TemplateCost};
use crate::{rows::Access, CompileSettings, QuerySource};
use std::sync::Arc;
use parser::{BinaryOperator, NodeKind};
use binding::state::Parameters;
use values::ScalarValueView;

const MAX_SOURCE: usize = 256;

#[derive(Clone, Copy)]
pub(crate) struct Literal<'a> {
    prefix: &'a [u8],
    suffix: &'a [u8],
    value: i64,
}

impl<'a> Literal<'a> {
    pub(crate) fn parsed(source: QuerySource<'a>) -> Option<Self> {
        if source.source.len() > MAX_SOURCE { return None; }
        if qualified(source) { return None; }
        let query = direct_read(source)?;
        if query.projections().len() != 1 { return None; }
        query.projections().next()?.expression().as_node().column_path()?;
        let (BinaryOperator::Equal, left, right) = query.filter()?.binary()? else { return None };
        left.as_node().column_path()?;
        if right.kind() != NodeKind::Int { return None; }
        let span = right.span();
        let value = integer(source.source.get(span.start..span.end)?)?;
        Some(Self { prefix: &source.source[..span.start], suffix: &source.source[span.end..], value })
    }
}

impl PlanCache {
    // Only skip parsing for an exact match outside a previously parsed
    // integer token. Never infer SQL grammar from the incoming bytes.
    pub(crate) fn known_literal<'a>(&self, sql: &'a [u8], settings: CompileSettings) -> Option<Literal<'a>> {
        let mut keys = self.keys(settings)?;
        let sql = crate::statement::normalized_source(sql);
        if sql.len() > MAX_SOURCE { return None; }
        keys.find_map(|key| {
            let Key::Literal { prefix, suffix, parameter_oid, max } = key else { return None };
            let digits = sql.strip_prefix(prefix.as_ref())?.strip_suffix(suffix.as_ref())?;
            let value = integer(digits)?;
            if query::Expr::signed_integer_type(value).oid().0 != *parameter_oid { return None; }
            (value as u64 <= *max).then(|| Literal {
                prefix: &sql[..prefix.len()], suffix: &sql[sql.len() - suffix.len()..], value,
            })
        })
    }

    pub(crate) fn retry_literal(&mut self, access: &Access<'_>, sql: &[u8], settings: CompileSettings,
        literal: Literal<'_>) -> error::Result<ReadExecution>
    {
        if let Some(plans) = self.open(access, settings) {
            if let Some(hit) = literal.lookup(access, plans)? { return Ok(hit); }
        }
        // DDL, private snapshots or a changed path can invalidate a text hit.
        let parsed = crate::statement::parse(sql, settings)?;
        let crate::Statement::Select { query, explain: None } = parsed.classify().map_err(|e| parsed.locate(e))?
            else { return Err(sql_error::unsupported()) };
        let plan = select::compile_read(access, query, Parameters::Simple).map_err(|e| parsed.locate(e))?;
        Ok(ReadExecution::Ordinary(plan, Vec::new()))
    }

    pub(crate) fn literal(&mut self, access: &Access<'_>, source: QuerySource<'_>, literal: Literal<'_>)
        -> error::Result<ReadExecution>
    {
        let Some(plans) = self.open(access, source.settings) else {
            return Ok(ReadExecution::Ordinary(select::compile_read(access, source, Parameters::Simple)?, Vec::new()));
        };
        if let Some(hit) = literal.lookup(access, plans)? { return Ok(hit); }

        // Bind once. Secondary indexes and scans need the original constant
        // for selectivity, even on tables that also have a primary key.
        let resolver = access.resolver()?;
        let mut read = select::analyze_select(resolver, b"", source,
            SelectPurpose::Execute(Parameters::Simple), || Ok(access))?;
        if !literal.parameterize(&mut read) {
            return Ok(ReadExecution::Ordinary(read.plan(resolver)?, Vec::new()));
        }
        let plan = read.plan(resolver)?;
        let values = literal.values()?;
        let Some((key, dependency)) = literal.admission(access, &plan) else {
            return Ok(ReadExecution::Ordinary(plan, values));
        };
        let plan = Arc::new(plan);
        let template = PlanTemplate { executable: plan.clone(), cost: TemplateCost::Stable };
        plans.insert(key, dependency, PreparedQuery::Planned { analyzed: None, template });
        Ok(ReadExecution::Cached(plan, values, None))
    }
}

impl Literal<'_> {
    fn admission(self, access: &Access<'_>, plan: &ReadPlan) -> Option<(Key, ReadDependency)> {
        let ty = query::Expr::signed_integer_type(self.value);
        if plan.parameter_type(0) != Some(ty) || !parameterized_key(plan) { return None; }
        let table = template_table(access, plan)?;
        let max = table.codec().max_primary_key()?;
        if self.value as u64 > max { return None; }
        let key = Key::Literal {
            prefix: self.prefix.into(), suffix: self.suffix.into(), parameter_oid: ty.oid().0, max,
        };
        Some((key, ReadDependency::direct(&table, false)))
    }

    fn lookup(self, access: &Access<'_>, plans: &mut super::ReadPlans) -> error::Result<Option<ReadExecution>> {
        let Literal { prefix, suffix, value } = self;
        let oid = query::Expr::signed_integer_type(value).oid().0;
        let plan = plans.lookup(|key| {
            matches!(key, Key::Literal { prefix: p, suffix: s, parameter_oid, max }
                if *parameter_oid == oid && p.as_ref() == prefix && s.as_ref() == suffix && value as u64 <= *max)
        }, |dependency, prepared| -> error::Result<_> {
            let Some(plan) = prepared.template() else { return Ok(None) };
            Ok(dependency.rebind(access)?.then(|| plan.executable.clone()))
        })?;
        let Some(plan) = plan else { return Ok(None) };
        Ok(Some(ReadExecution::Cached(plan, self.values()?, None)))
    }

    fn values(self) -> error::Result<Vec<values::ScalarValue>> {
        let ty = query::Expr::signed_integer_type(self.value);
        let value = ScalarValueView::signed_with_type(ty, self.value).map_err(|_| sql_error::invalid_parameters())?;
        Ok(vec![value.into_owned()])
    }

    fn parameterize(self, read: &mut AnalyzedSelect<'_, &Access<'_>>) -> bool {
        use query::{BoundParameter, ColumnRef, Expr, Predicate};
        let Some(base) = read.single_base_table() else { return false };
        let Some(key) = base.primary_key else { return false };
        let crate::rows::Source::Stored(table, _, None) = &base.handle else { return false };
        if !table.is_single_relation() || !base.virtuals.is_empty() { return false; }
        let [Predicate::Compare { operator, left: Expr::Column(ColumnRef::Column(var)), right, .. }] =
            read.query.filter.as_mut_slice() else { return false };
        if var.catalog_id() != Some(query::CatalogColumnId(key))
            || var.column_type.sql_type.integer_bounds().is_none_or(|(_, max)| i128::from(self.value) > max)
            || optimizer::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq)
            || !matches!(right, Expr::SignedInteger { value, .. } if *value == self.value)
        {
            return false;
        }
        // Preserve the bound operator and literal type, including mixed-width comparisons.
        let sql_type = Some(Expr::signed_integer_type(self.value).clone());
        *right = Expr::Parameter(BoundParameter::Prepare { index: 0, sql_type });
        true
    }
}

fn integer(digits: &[u8]) -> Option<i64> {
    if (digits.len() > 1 && digits[0] == b'0') || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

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
use super::{eligibility::{cacheable, direct_read, parameterized_key, qualified}, PlanCache, ReadExecution};
use crate::select::{ReadDependency, ReadPlan};
use ::plan_cache::{Key, PlanTemplate, PreparedQuery, TemplateCost};
use crate::{rows::Access, CompileSettings, QuerySource};
use std::sync::Arc;
use parser::{BinaryOperator, NodeKind};
use sql_types::SqlType;
use values::ScalarValueView;

const MAX_SOURCE: usize = 256;

fn operand(source: QuerySource<'_>) -> Option<parser::AstExpr<'_>> {
    if source.source.len() > MAX_SOURCE { return None; }
    if qualified(source) { return None; }
    let query = direct_read(source)?;
    if query.projections().len() != 1 { return None; }
    query.projections().next()?.expression().as_node().column_path()?;
    let (BinaryOperator::Equal, left, right) = query.filter()?.binary()? else { return None };
    left.as_node().column_path()?;
    Some(right)
}

#[derive(Clone, Copy)]
pub(crate) struct Literal<'a> {
    prefix: &'a [u8],
    suffix: &'a [u8],
    value: i64,
}

impl<'a> Literal<'a> {
    fn parsed(source: QuerySource<'a>) -> Option<Self> {
        let rhs = operand(source).filter(|rhs| rhs.kind() == NodeKind::Int)?;
        let span = rhs.span();
        let value = integer(source.source.get(span.start..span.end)?)?;
        Some(Self { prefix: &source.source[..span.start], suffix: &source.source[span.end..], value })
    }
}

impl PlanCache {
    // Only skip parsing for an exact match outside a previously parsed
    // integer token. Never infer SQL grammar from the incoming bytes.
    pub(crate) fn known_literal<'a>(&self, sql: &'a [u8], settings: CompileSettings) -> Option<Literal<'a>> {
        if sql.len() > MAX_SOURCE { return None; }
        self.keys(settings)?.find_map(|key| {
            let Key::Literal { prefix, suffix, max } = key else { return None };
            let digits = sql.strip_prefix(prefix.as_ref())?.strip_suffix(suffix.as_ref())?;
            let value = integer(digits)?;
            (value as u64 <= *max).then(|| Literal {
                prefix: &sql[..prefix.len()], suffix: &sql[sql.len() - suffix.len()..], value,
            })
        })
    }

    pub(crate) fn retry_literal(&mut self, access: &Access<'_>, sql: &[u8], settings: CompileSettings,
        literal: Literal<'_>) -> error::Result<ReadExecution>
    {
        if let Some(execution) = self.literal(access, literal, settings)? { return Ok(execution); }
        // DDL, private snapshots or a changed path can invalidate a text hit.
        let parsed = crate::statement::parse(sql, settings)?;
        let crate::Statement::Select { query, explain: None } = parsed.classify().map_err(|e| parsed.locate(e))?
            else { return Err(sql_error::unsupported()) };
        let plan = crate::select::compile_read(access, query, binding::state::Parameters::Simple)
            .map_err(|e| parsed.locate(e))?;
        Ok(ReadExecution::Ordinary(plan, Vec::new()))
    }

    pub(super) fn simple(&mut self, access: &Access<'_>, source: QuerySource<'_>) -> error::Result<Option<ReadExecution>> {
        let Some(literal) = Literal::parsed(source) else { return Ok(None) };
        self.literal(access, literal, source.settings)
    }

    fn literal(&mut self, access: &Access<'_>, literal: Literal<'_>, settings: CompileSettings) -> error::Result<Option<ReadExecution>> {
        let Some(plans) = self.open(access, settings) else { return Ok(None) };
        let Literal { prefix, suffix, value } = literal;
        let ty = query::Expr::signed_integer_type(value);
        let plan = plans.lookup(|key| {
            matches!(key, Key::Literal { prefix: p, suffix: s, max }
                if p.as_ref() == prefix && s.as_ref() == suffix && value as u64 <= *max)
        }, |dependency, prepared| -> error::Result<_> {
            let Some(plan) = prepared.template() else { return Ok(None) };
            if plan.executable.parameter_type(0) != Some(ty) { return Ok(None); }
            Ok(dependency.rebind(access)?.then(|| plan.executable.clone()))
        })?;
        let plan = if let Some(plan) = plan {
            plan
        } else {
            let template = [prefix, b"$1", suffix].concat();
            let Some(plan) = compile_template(access, &template, settings, ty) else { return Ok(None) };
            if plan.parameter_type(0) != Some(ty) || !parameterized_key(&plan) { return Ok(None); }
            let Some(table) = cacheable(access, &plan) else { return Ok(None) };
            let Some(max) = table.codec().max_primary_key() else { return Ok(None) };
            if value as u64 > max { return Ok(None); }
            let key = Key::Literal { prefix: prefix.into(), suffix: suffix.into(), max };
            let plan = Arc::new(plan);
            let template = PlanTemplate { executable: plan.clone(), cost: TemplateCost::Stable };
            plans.insert(key, ReadDependency::new(&table, false), PreparedQuery::Planned { analyzed: None, template });
            plan
        };
        let value = ScalarValueView::signed_with_type(ty, value).map_err(|_| sql_error::invalid_parameters())?;
        Ok(Some(ReadExecution::Cached(plan, vec![value.into_owned()], None)))
    }
}

fn integer(digits: &[u8]) -> Option<i64> {
    if (digits.len() > 1 && digits[0] == b'0') || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn compile_template(access: &Access<'_>, sql: &[u8], settings: CompileSettings, ty: &SqlType) -> Option<ReadPlan> {
    let parsed = crate::statement::parse(sql, settings).ok()?;
    if !parsed.precision_warnings().is_empty() || parsed.truncated_identifiers().next().is_some() {
        return None;
    }
    let crate::Statement::Select { query, explain: None } = parsed.classify().ok()? else { return None };
    if operand(query)?.kind() != NodeKind::Parameter { return None; }
    // Keep the literal's SQL type, even when the primary key is wider.
    let parameters = [Some(ty.clone())];
    let resolver = access.resolver().ok()?;
    let analyzed = crate::select::analyze_select(resolver, b"", query,
        crate::select::SelectPurpose::Execute(binding::state::Parameters::Prepared(&parameters)),
        || Ok(access)).ok()?;
    let base = analyzed.single_base_table()?;
    base.primary_key?;
    let crate::rows::Source::Stored(table, _, None) = &base.handle else { return None };
    if table.is_partitioned() { return None; }
    analyzed.plan(resolver).ok()
}

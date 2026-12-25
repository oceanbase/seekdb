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

//! Bind expressions to physical inputs, parameters and function calls.

use std::collections::BTreeMap;
use std::sync::Arc;

use query::{
    BoundParameter, ColumnRef, ComparisonType, Expr, LiteralForm, LogicalOperator, Predicate,
};
use sql_function::{CallDescription, FunctionInfo, FunctionManager};
use physical_expr::{PhysicalExpr, PhysicalExprKind, PreparedComparison};
use values::{Decimal, OverflowPolicy, ScalarValue};
use sql_types::{postgres::routines::routine, Oid, SqlType};

#[derive(Debug)]
pub enum PlanBuildError {
    Unsupported,
    Evaluation(physical_expr::Error),
}

impl From<PlanBuildError> for error::Error {
    fn from(error: PlanBuildError) -> Self {
        match error {
            PlanBuildError::Unsupported => sql_error::unsupported(),
            PlanBuildError::Evaluation(error) => error.into(),
        }
    }
}

impl From<physical_expr::Error> for PlanBuildError {
    fn from(value: physical_expr::Error) -> Self {
        Self::Evaluation(value)
    }
}


#[derive(Default)]
struct GroupProjection {
    keys: Vec<Expr>,
    inputs: Vec<Expr>,
    probes: BTreeMap<usize, physical_expr::InputSlot>,
}

pub(super) struct LoweredGroup {
    pub(super) inputs: Vec<Expr>,
    pub(super) having_inputs: Vec<std::ops::Range<usize>>,
    pub(super) expressions: Vec<Arc<PhysicalExpr>>,
    pub(super) predicates: Vec<Arc<PhysicalExpr>>,
}

pub struct PhysicalExprBuilder<'a> {
    standalone: bool,
    set_width: usize,
    next_site: usize,
    grouped: Option<GroupProjection>,
    inputs: Vec<&'a [u64]>,
    outer_ends: Vec<usize>,
    scalar_ids: Vec<usize>,
    parameter_types: BTreeMap<usize, sql_types::SqlType>,
}

impl<'a> PhysicalExprBuilder<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn standalone(columns: &'a [u64]) -> Self {
        Self { standalone: true, ..Self::new(columns) }
    }

    pub(super) fn set_output(width: usize) -> Self {
        Self { set_width: width, ..Self::new(&[]) }
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self { inputs, standalone: false, set_width: 0, next_site: 0, grouped: None, outer_ends: Vec::new(), scalar_ids: Vec::new(), parameter_types: BTreeMap::new() }
    }

    pub(crate) fn correlated(parents: &[&'a [Vec<u64>]], local: &'a [Vec<u64>]) -> Self {
        let mut bindings = Self::join(Vec::new());
        for scope in parents {
            bindings.inputs.extend(scope.iter().map(Vec::as_slice));
            bindings.outer_ends.push(bindings.inputs.len());
        }
        bindings.inputs.extend(local.iter().map(Vec::as_slice));
        bindings
    }

    pub(crate) fn with_scalars(mut self, count: usize) -> Self {
        self.scalar_ids = (0..count).collect();
        self
    }

    pub(crate) fn with_scalar_ids(mut self, ids: Vec<usize>) -> Self {
        self.scalar_ids = ids;
        self
    }

    pub(crate) fn subquery(
        &mut self,
        columns: &'a [u64],
        predicates: &[Predicate],
        test: &crate::SubqueryTest,
    ) -> Result<(Vec<Arc<PhysicalExpr>>, physical_plan::SubqueryTest), PlanBuildError> {
        self.subquery_with_pair_filter(columns, predicates, test, false)
    }

    pub(crate) fn subquery_with_pair_filter(
        &mut self,
        columns: &'a [u64],
        predicates: &[Predicate],
        test: &crate::SubqueryTest,
        filtered_pair: bool,
    ) -> Result<(Vec<Arc<PhysicalExpr>>, physical_plan::SubqueryTest), PlanBuildError> {
        use physical_plan::SubqueryTest;
        let left = match test {
            crate::SubqueryTest::Quantified { left: Expr::Row(fields), .. } =>
                fields.iter().map(|field| self.expression(field)).collect::<Result<Vec<_>, _>>()?,
            crate::SubqueryTest::Quantified { left, .. } => vec![self.expression(left)?],
            _ => Vec::new(),
        };
        let outer_width = self.inputs.iter().map(|input| input.len()).sum();
        self.outer_ends.push(self.inputs.len());
        self.inputs.push(columns);
        let membership = self.integer_correlation(predicates, outer_width);
        let local = predicates.iter().enumerate().filter_map(|(i, p)|
            (p.is_immutable() && !p.any_child(Expr::references_outer)).then_some(i)
        ).collect();
        let predicates = predicates.iter().map(|p| self.predicate(p)).collect::<Result<Vec<_>, _>>()?;
        let test = match test {
            crate::SubqueryTest::Exists { negated } => {
                SubqueryTest::Exists { negated: *negated, membership, local, outer_width }
            }
            crate::SubqueryTest::Quantified { operator, right: Expr::Row(fields), any, .. } => {
                // The binder verifies a common routine or native field comparisons.
                // Combine nullable booleans before ANY/ALL examines each inner row.
                if fields.len() != left.len() { return Err(PlanBuildError::Unsupported); }
                use query::Comparison::{Eq, Ne, Lt, Le, Gt, Ge};
                let mut pair = None;
                let comparison = match operator.operation() {
                    Some(op @ (Eq | Ne)) => {
                        let mut pairs = Vec::with_capacity(fields.len());
                        let mut slots = Vec::new();
                        let hashable = fields.len() == 2 && (predicates.is_empty() || filtered_pair)
                            && crate::access::key_comparison(*operator) == Some(if *any { Eq } else { Ne });
                        for (lhs, field) in left.into_iter().zip(fields) {
                            let rhs = self.expression(field)?;
                            if hashable && lhs.result_type().is_signed_integer() && rhs.result_type().is_signed_integer() {
                                if let Some((l,r)) = lhs.input_slot().zip(rhs.input_slot()) {
                                    if l.0 < outer_width && r.0 >= outer_width {
                                        slots.push((l, physical_expr::InputSlot(r.0 - outer_width)));
                                    }
                                }
                            }
                            let cmp = self.compare(*operator, ComparisonType::Value, lhs, rhs)?;
                            pairs.push(Self::build(cmp, Oid::BOOL.sql_type())?);
                        }
                        pair = slots.try_into().ok();
                        let kind = if op == Eq { PhysicalExprKind::And(pairs) } else { PhysicalExprKind::Or(pairs) };
                        Self::build(kind, Oid::BOOL.sql_type())?
                    }
                    Some(op @ (Lt | Le | Gt | Ge)) if crate::access::key_comparison(*operator) == Some(op) => {
                        // Only equal, non-null leading fields pass control
                        // to the next field. In particular, NULL in a later
                        // column cannot change an already decided ordering.
                        let mut tail = None;
                        for (lhs, field) in left.into_iter().zip(fields).rev() {
                            let rhs = self.expression(field)?;
                            for term in [&lhs, &rhs] {
                                if term.input_slot().is_none() || !term.result_type().is_signed_integer() {
                                    return Err(PlanBuildError::Unsupported);
                                }
                            }
                            let compare = |test| Self::build(
                                PhysicalExprKind::NativeCompare(test, None, lhs.clone(), rhs.clone()),
                                Oid::BOOL.sql_type(),
                            );
                            let current = compare(op)?;
                            tail = Some(match tail {
                                None => current,
                                Some(next) => Self::build(PhysicalExprKind::Case {
                                    selector: None, arms: vec![(compare(Eq)?, next)],
                                    otherwise: Some(current), text_type: None,
                                }, Oid::BOOL.sql_type())?,
                            });
                        }
                        tail.ok_or(PlanBuildError::Unsupported)?
                    }
                    _ => return Err(PlanBuildError::Unsupported),
                };
                SubqueryTest::Quantified { comparison, any: *any, text: None, floating: None, pair, membership: None }
            }
            crate::SubqueryTest::Quantified { operator, right, left: lhs, any } => {
                let integer = |expr: &Expr| {
                    matches!(
                        expr.sql_type().and_then(|t| t.builtin()),
                        Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
                    )
                };
                let independent = predicates.is_empty()
                    && crate::access::key_comparison(*operator)
                        == Some(if *any { sql_types::postgres::Comparison::Eq } else { sql_types::postgres::Comparison::Ne })
                    && integer(lhs)
                    && integer(right);
                let right = match right {
                    Expr::OutputRef { index, .. } if index.0 < columns.len() => Self::build(
                        PhysicalExprKind::Input(physical_expr::InputSlot(outer_width + index.0)),
                        resolved_type(right)?,
                    )?,
                    _ => self.expression(right)?,
                };
                let [left] = left.try_into().map_err(|_| PlanBuildError::Unsupported)?;
                let membership = if independent {
                    let width = outer_width;
                    left.input_slot().zip(right.input_slot()).and_then(|(l, r)| {
                        (l.0 < width && r.0 >= width).then(|| (l, physical_expr::InputSlot(r.0 - width)))
                    })
                } else {
                    None
                };
                let comparison = Self::build(
                    self.compare(*operator, ComparisonType::Value, left, right)?,
                    Oid::BOOL.sql_type(),
                )?;
                SubqueryTest::Quantified { comparison, any: *any, text: None, floating: None, pair: None, membership }
            }
        };
        self.inputs.pop();
        self.outer_ends.pop();
        Ok((predicates, test))
    }

    pub fn parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    fn build(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        Ok(PhysicalExpr::try_new(kind, result_type)?)
    }

    fn call(&mut self, function: Arc<FunctionInfo>, volatility: sql_types::postgres::routines::Volatility, arguments: Box<[Arc<PhysicalExpr>]>) -> PhysicalExprKind {
        let site = self.next_site;
        self.next_site += 1;
        PhysicalExprKind::Call { function, arguments, site, volatility }
    }

    fn compare(
        &mut self, operator: query::ComparisonOperator, comparison_type: ComparisonType,
        left: Arc<PhysicalExpr>, right: Arc<PhysicalExpr>,
    ) -> Result<PhysicalExprKind, PlanBuildError> {
        // Record ordering and equality inspect the component values, including
        // NULLs. Comparing a rendered record as plain text loses that information.
        if matches!(left.kind(), PhysicalExprKind::Record { .. })
            && matches!(right.kind(), PhysicalExprKind::Record { .. })
        {
            if let Some(operation) = crate::access::key_comparison(operator) {
                return Ok(PhysicalExprKind::NativeCompare(operation, None, left, right));
            }
        }
        Ok(match prepare_comparison(operator, comparison_type, &left, &right)? {
            PreparedComparison::Catalog(function) => {
                let query::ComparisonOperator::Catalog(procedure) = operator else { unreachable!() };
                self.call(function, procedure.volatility, Box::new([left, right]))
            }
            PreparedComparison::UserComparison(oid) => PhysicalExprKind::SessionCall { fields: Box::default(),
                function: sql_types::postgres::routines::SessionFunction::UserComparison {
                    procedure: oid,
                    operator: match operator {
                        query::ComparisonOperator::NamedComparison { operator, .. } => Some(operator),
                        _ => None,
                    },
                },
                arguments: vec![left, right],
            },
            PreparedComparison::Native(operation, collation) =>
                PhysicalExprKind::NativeCompare(operation, collation, left, right),
        })
    }

    fn function(
        &mut self, function: query::Function, operands: &[Expr], result: &SqlType,
    ) -> Result<PhysicalExprKind, PlanBuildError> {
        use query::Function::*;
        let (procedure, arguments, types) = match (function, operands) {
            (ViewPredicate(oid), _) => {
                let arguments = operands.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?;
                return Ok(PhysicalExprKind::SessionCall { fields: Box::default(),
                    function: sql_types::postgres::routines::SessionFunction::ViewPredicate(oid),
                    arguments,
                });
            }
            (NullExtend, [presence, value]) => {
                let guard = Self::build(PhysicalExprKind::IsNotNull(self.expression(presence)?), Oid::BOOL.sql_type())?;
                return Ok(PhysicalExprKind::Case {
                    selector: None, arms: vec![(guard, self.expression(value)?)],
                    otherwise: Some(physical_expr::PhysicalExpr::constant(ScalarValue::NULL, result.clone())),
                    text_type: None,
                });
            }
            (Procedure(procedure), _) => {
                let arguments = operands.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?;
                (procedure, arguments, procedure.argument_types(operands))
            }
            (RangeConstructor(oid), _) => return Ok(PhysicalExprKind::SessionCall {
                function: sql_types::postgres::routines::SessionFunction::RangeConstructor(oid),
                arguments: operands.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?,
                fields: Box::default(),
            }),
            (EnumCast(_) | DomainCast(..) | RecordInput(_), [value]) => {
                let Some(sql_types::postgres::routines::Implementation::Session(function)) = function.implementation() else {
                    return Err(PlanBuildError::Unsupported);
                };
                return Ok(PhysicalExprKind::SessionCall { function, arguments: vec![self.expression(value)?], fields: Box::default() });
            }
            (NullIf(operator), [left, right]) => {
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let comparison = prepare_comparison(operator, ComparisonType::Value, &left, &right)?;
                return Ok(PhysicalExprKind::NullIf(comparison, left, right));
            }
            (CatalogCast { cast, .. }, [value])
                if cast.method == sql_types::postgres::routines::CastMethod::Binary && cast.oid >= Oid::FIRST_USER =>
            {
                return Ok(PhysicalExprKind::BinaryCast { input: self.expression(value)? });
            }
            (CatalogCast { cast, context }, [value]) if cast.method == sql_types::postgres::routines::CastMethod::Function => {
                let signature = routine(cast.function).ok_or(PlanBuildError::Unsupported)?;
                let mut arguments = vec![self.expression(value)?];
                // pg_cast support functions may take a destination typmod
                // and an explicit-cast flag in addition to the source.
                match signature.args {
                    [_] => {}
                    [_, Oid::INT4] | [_, Oid::INT4, Oid::BOOL] => {
                        arguments.push(PhysicalExpr::constant(ScalarValue::integer(result.typmod()), Oid::INT4.sql_type()));
                        if signature.args.len() == 3 {
                            arguments.push(PhysicalExpr::constant(ScalarValue::boolean(context == sql_types::postgres::routines::Coercion::Explicit), Oid::BOOL.sql_type()));
                        }
                    }
                    _ => return Err(PlanBuildError::Unsupported),
                }
                let types = arguments.iter().map(|value| value.result_type().clone()).collect();
                (signature.into(), arguments.into_boxed_slice(), types)
            }
            (Cast | AssignmentCast | RegclassLiteral | RegprocLiteral | CatalogCast { .. }, [value]) => return Ok(PhysicalExprKind::Convert { input: self.expression(value)? }),
            _ => return Err(PlanBuildError::Unsupported),
        };
        let mut function = prepare(procedure, types, result.clone(), query::input_collation(operands))?;
        if matches!(operands, [Expr::Column(_) | Expr::OuterColumn { .. }]) {
            Arc::make_mut(&mut function).set_stored_input();
        }
        Ok(self.call(function, procedure.volatility, arguments))
    }

    /// Build scalar operations above the aggregate, replacing each group
    /// key or aggregate call by a reference to the corresponding output.
    pub(super) fn group_projection<'e>(
        &mut self,
        keys: Vec<Expr>,
        targets: impl Iterator<Item = &'e Expr> + Clone,
        having: &[Predicate],
        probe_ids: &[usize],
    ) -> Result<LoweredGroup, PlanBuildError> {
        // ScalarApply appends independent results to the aggregate row. The
        // width includes aggregates referenced only in HAVING or ORDER BY.
        let mut probes = BTreeMap::new();
        if !probe_ids.is_empty() {
            let mut width = 0;
            super::visit_group_inputs(&keys, targets.clone(), having, |expr| {
                if matches!(expr, Expr::Aggregate(_)) || keys.contains(expr) {
                    width += 1;
                }
            });
            // With no visible group inputs, project_with_probes emits
            // one hidden GroupKey or CountAll to preserve cardinality.
            let width = width.max(1);
            for (i, &id) in probe_ids.iter().enumerate() {
                probes.insert(id, physical_expr::InputSlot(width + i));
            }
        }
        self.grouped = Some(GroupProjection { keys, inputs: Vec::new(), probes });
        let expressions = targets.map(|t| self.expression(t)).collect::<Result<_, _>>()?;
        // HAVING can consume aggregates that are absent from SELECT.
        let mut having_inputs = Vec::with_capacity(having.len());
        let mut predicates = Vec::with_capacity(having.len());
        let mut start = self.grouped.as_ref().ok_or(PlanBuildError::Unsupported)?.inputs.len();
        for predicate in having {
            predicates.push(self.predicate(predicate)?);
            let end = self.grouped.as_ref().ok_or(PlanBuildError::Unsupported)?.inputs.len();
            having_inputs.push(start..end);
            start = end;
        }
        let group = self.grouped.take().ok_or(PlanBuildError::Unsupported)?;
        if let Some(first) = group.probes.values().map(|slot| slot.0).min() {
            if first != group.inputs.len().max(1) {
                return Err(PlanBuildError::Unsupported);
            }
        }
        Ok(LoweredGroup { inputs: group.inputs, having_inputs, expressions, predicates })
    }

    pub fn expression(&mut self, expression: &Expr) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        self.build_expression(expression, false)
    }

    pub(crate) fn function_scan(&mut self, expression: &Expr) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        // Inline expression-only SQL functions before folding a literal
        // record constructor. Keep the named result type on the scan.
        if let Expr::Call { sql: Some(def), operands, return_type, .. } = expression {
            if !def.result_fields.is_empty() && !def.language.is_procedural() && operands.iter().all(|arg|
                !arg.depends_on_row() && !arg.uses_parameter() && arg.is_immutable()
                    && PhysicalExprBuilder::new(&[]).expression(arg).is_ok_and(|expr| expr.evaluate(&[]).is_ok()))
            {
                if let Some(body) = def.inline(operands).filter(|body|
                    !body.depends_on_row() && !body.uses_parameter() && body.is_immutable())
                {
                    if let Some(value) = PhysicalExprBuilder::new(&[]).expression(&body).ok()
                        .and_then(|expr| expr.evaluate(&[]).ok())
                    {
                        return Ok(PhysicalExpr::constant(value, return_type.clone()));
                    }
                }
            }
        }
        // OUT columns describe the row layout even for a single RECORD.
        let fields = !expression.output_fields().is_empty();
        self.build_expression(expression, fields)
    }

    fn build_expression(
        &mut self,
        expression: &Expr,
        has_output_fields: bool,
    ) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        let result_type = match expression.try_return_type() {
            Some(declaration) if declaration.oid() == Oid::RECORD && (has_output_fields
                || matches!(expression, Expr::Call { sql: Some(def), .. }
                    if def.routine_call().is_some() && def.returns_set && !expression.output_fields().is_empty())) =>
                declaration.clone(),
            Some(declaration) => {
                super::check_result_type(declaration, expression)?;
                declaration.clone()
            }
            // The wire protocol decodes an unspecified parameter as text.
            None if matches!(expression, Expr::Parameter(BoundParameter::Prepare { .. })) => {
                Oid::TEXT.sql_type()
            }
            None => SqlType::NULL,
        };
        if let Some(group) = &mut self.grouped {
            if matches!(expression, Expr::Aggregate(_)) || group.keys.contains(expression) {
                let slot = physical_expr::InputSlot(group.inputs.len());
                group.inputs.push(expression.clone());
                return Self::build(PhysicalExprKind::Input(slot), result_type);
            }
            if let Expr::Subquery { index, width: 1, .. } = expression {
                let slot = group.probes.get(index).ok_or(PlanBuildError::Unsupported)?;
                return Self::build(PhysicalExprKind::Input(*slot), result_type);
            }
            if matches!(expression, Expr::Column(_)) {
                return Err(PlanBuildError::Unsupported);
            }
        }
        if let Expr::Call { function, operands, .. } = expression {
            use sql_types::postgres::routines::{Implementation, SessionFunction};
            if let Some(Implementation::Session(SessionFunction::JsonPopulate { mode, .. })) = function.implementation() {
                let target = operands.first().and_then(Expr::sql_type).ok_or(PlanBuildError::Unsupported)?.oid();
                let arguments = operands.iter().map(|v| self.expression(v)).collect::<Result<Vec<_>, _>>()?;
                return Self::build(PhysicalExprKind::SessionCall { fields: Box::default(),
                    function: SessionFunction::JsonPopulate { mode, target, scan: has_output_fields },
                    arguments,
                }, result_type);
            }
        }
        let node = match expression {
            Expr::OutputRef { index, .. } if index.0 < self.set_width =>
                PhysicalExprKind::Input(physical_expr::InputSlot(index.0)),
            Expr::StatementTimestamp { utc, with_zone, precision, .. } => {
                // A timestamptz holds an instant. Only a local timestamp includes the session offset.
                PhysicalExprKind::StatementTimestamp { utc: *utc || *with_zone, precision: *precision }
            }
            Expr::Null => PhysicalExprKind::Constant(ScalarValue::NULL),
            Expr::Parameter(BoundParameter::Prepare { index, sql_type }) => {
                if let Some(declaration) = sql_type {
                    self.parameter_types.insert(*index, declaration.clone());
                }
                PhysicalExprKind::Parameter { slot: *index }
            }
            Expr::Parameter(BoundParameter::Value { index, .. }) =>
                PhysicalExprKind::Parameter { slot: *index },
            Expr::Boolean(value) => PhysicalExprKind::Constant(ScalarValue::boolean(*value)),
            Expr::SignedInteger { value, .. } => {
                let width = result_type
                    .integer_width()
                    .ok_or(PlanBuildError::Unsupported)?;
                PhysicalExprKind::Constant(
                    ScalarValue::signed_integer(width, *value).map_err(physical_expr::Error::from)?,
                )
            }
            // The parser retains these digits as a u64. PostgreSQL assigns
            // numeric to literals outside bigint range, even within arithmetic.
            Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(
                ScalarValue::decimal(Decimal::from_integer(i128::from(*value)))
                    .map_err(physical_expr::Error::from)?,
            ),
            Expr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex | LiteralForm::Bit | LiteralForm::EnumArray) =>
            {
                let value = ScalarValue::from_bytes(&literal.return_type, literal.bytes.as_ref())
                    .map_err(physical_expr::Error::from)?;
                PhysicalExprKind::Constant(value)
            }
            Expr::Literal(literal) if matches!(literal.form, LiteralForm::EnumMember(_)) => {
                let LiteralForm::EnumMember(member) = literal.form else { unreachable!() };
                PhysicalExprKind::Constant(ScalarValue::named_enum(&literal.return_type, member)
                    .map_err(physical_expr::Error::from)?)
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Temporal => {
                PhysicalExprKind::Constant(ScalarValue::bigint(i64::from_le_bytes(
                    literal.bytes.as_ref().try_into().map_err(|_| PlanBuildError::Unsupported)?,
                )))
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Double => {
                let text = String::from_utf8(literal.bytes.to_vec())
                    .map_err(|_| PlanBuildError::Unsupported)?;
                let value = sql_function::conversion::input_value(None, text, &literal.return_type)
                    .map_err(physical_expr::Error::from)?;
                PhysicalExprKind::Constant(value)
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                let ty = &literal.return_type;
                let value = Decimal::parse_literal(&literal.bytes, ty).map_err(physical_expr::Error::Decimal)?;
                PhysicalExprKind::Constant(
                    ScalarValue::decimal_with_type(ty, value).map_err(physical_expr::Error::from)?,
                )
            }
            Expr::Subquery { index, width: 1, .. } => {
                let slot = self.scalar_ids.binary_search(index).map_err(|_| PlanBuildError::Unsupported)?;
                PhysicalExprKind::Input(physical_expr::InputSlot(self.inputs.iter().map(|v| v.len()).sum::<usize>() + slot))
            }
            Expr::Call { function: query::Function::Sql { .. }, sql: Some(def), operands, .. } => {
                if let Some(inlined) = def.inline(operands) {
                    return self.expression(&inlined);
                }
                let arguments = operands.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?;
                use sql_types::postgres::routines::SessionFunction;
                let call = if matches!(def.body, query::FunctionBody::Wasm { .. }) {
                    Some(SessionFunction::Wasm(def.oid))
                } else if matches!(def.body, query::FunctionBody::Native { .. }) {
                    let element = def.args.iter().zip(operands.iter())
                        .find(|(ty, _)| ty.oid() == Oid::ANYELEMENT)
                        .and_then(|(_, arg)| arg.sql_type()).map(|ty| ty.oid());
                    Some(SessionFunction::Native { oid: def.oid, strict: def.strict, element })
                } else {
                    // CHECK expressions can call SQL bodies through RowCall.
                    // Procedural expression bodies still need their standalone form.
                    def.routine_call()
                        .filter(|call| {
                            !self.standalone
                                || !call.language.is_procedural()
                                || matches!(def.body, query::FunctionBody::Block { .. })
                        })
                        .map(|mut call| {
                            // Stored expressions and aggregate support functions load
                            // the catalog declaration. Their operands already carry
                            // the concrete types selected by the caller.
                            for (ty, operand) in def.args.iter().zip(operands.iter()) {
                                if let Some(actual) = operand.sql_type() {
                                    call.types.bind_coerced(ty.oid(), &actual);
                                }
                            }
                            SessionFunction::Stored(call)
                        })
                };
                if let Some(function) = call {
                    return Self::build(
                        PhysicalExprKind::SessionCall {
                            function,
                            fields: if has_output_fields {
                                expression.output_fields().into_iter().map(|(name, oid)| (name.to_owned(), oid)).collect()
                            } else {
                                Box::default()
                            },
                            arguments,
                        },
                        result_type,
                    );
                };
                let query::FunctionBody::Expression(expr) = &def.body else {
                    return Err(PlanBuildError::Unsupported);
                };
                let ids: Vec<_> = (1..=def.args.len() as u64).collect();
                let mut body = std::borrow::Cow::Borrowed(expr.as_ref());
                if def.args.iter().any(|ty| ty.oid() == Oid::ANYENUM) {
                    body.to_mut().substitute_columns(&mut |mut var, _| {
                        let i = usize::try_from(var.catalog_id()?.0.checked_sub(1)?).ok()?;
                        if def.args.get(i)?.oid() != Oid::ANYENUM { return None; }
                        var.column_type.sql_type = operands.get(i)?.sql_type()?;
                        Some(Expr::Column(query::ColumnRef::Column(var)))
                    });
                }
                PhysicalExprKind::SqlCall {
                    function: def.oid, plpgsql: def.language.is_procedural(),
                    arguments,
                    body: PhysicalExprBuilder::new(&ids).expression(&body)?,
                    assertions: def.assertions.iter().map(|check| {
                        let mut bindings = PhysicalExprBuilder::new(&ids);
                        Ok(physical_expr::FunctionAssertion {
                            condition: bindings.expression(&check.condition)?,
                            message: check.message.as_ref().map(|msg| bindings.expression(msg)).transpose()?,
                        })
                    }).collect::<Result<_, PlanBuildError>>()?,
                    returns_set: def.returns_set,
                    strict: def.strict,
                    notices: def
                        .notices
                        .iter()
                        .map(|n| {
                            Ok(physical_expr::FunctionNotice {
                                parts: n.parts.clone(),
                                arguments: n
                                    .arguments
                                    .iter()
                                    .map(|arg| {
                                        use sql_types::postgres::NoticeArgument;
                                        Ok(match arg {
                                            NoticeArgument::Input(i) => NoticeArgument::Input((
                                                *i, if def.args[*i].oid() == sql_types::Oid::ANYELEMENT {
                                                    operands[*i].sql_type().and_then(|ty| ty.builtin())
                                                } else { def.args[*i].builtin() }.ok_or(PlanBuildError::Unsupported)?,
                                            )),
                                            NoticeArgument::Setting(key) => NoticeArgument::Setting(key.clone()),
                                            NoticeArgument::RowJson { input, fields } => NoticeArgument::RowJson {
                                                input: (*input, def.args[*input].oid()), fields: fields.clone(),
                                            },
                                        })
                                    })
                                    .collect::<Result<_, PlanBuildError>>()?,
                            })
                        })
                        .collect::<Result<_, PlanBuildError>>()?,
                }
            }
            Expr::Column(ColumnRef::Column(column))
            | Expr::OuterColumn { value: ColumnRef::Column(column), .. } => {
                let levels = match expression {
                    Expr::OuterColumn { levels, .. } => *levels,
                    _ => 0,
                };
                let scope = self.outer_ends.len().checked_sub(levels).ok_or(PlanBuildError::Unsupported)?;
                let start = if scope == 0 { 0 } else { self.outer_ends[scope - 1] };
                let end = self.outer_ends.get(scope).copied().unwrap_or(self.inputs.len());
                if column.relation.0 >= end - start {
                    return Err(PlanBuildError::Unsupported);
                }
                let relation = start + column.relation.0;
                let ids = self.inputs.get(relation).ok_or(PlanBuildError::Unsupported)?;
                let offset: usize = self.inputs[..relation].iter().map(|c| c.len()).sum();
                let index = match column.identity {
                    query::ColumnIdentity::Stale { number, current } => {
                        return Self::build(PhysicalExprKind::InvalidAttribute { number, current }, result_type);
                    }
                    query::ColumnIdentity::Catalog(id) => ids.iter().position(|&slot| slot == id.0),
                    query::ColumnIdentity::Output(query::OutputOrdinal(slot)) if slot < ids.len() => {
                        Some(slot)
                    }
                    _ => None,
                }
                .ok_or(PlanBuildError::Unsupported)?;
                let slot = physical_expr::InputSlot(offset + index);
                if levels > 0 && self.grouped.is_some() {
                    PhysicalExprKind::OuterInput(slot)
                } else {
                    PhysicalExprKind::Input(slot)
                }
            }
            Expr::Call { function: query::Function::MinMax { greatest }, operands, return_type, .. } =>
                PhysicalExprKind::MinMax {
                    greatest: *greatest,
                    inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                    collation: return_type.base_type().text_collation(),
                },
            Expr::Call { function: query::Function::UnnestArrays, operands, .. } if has_output_fields =>
                PhysicalExprKind::SessionCall {
                    function: sql_types::postgres::routines::SessionFunction::UnnestArrays,
                    fields: Box::default(),
                    arguments: operands.iter().map(|array| self.expression(array)).collect::<Result<_, _>>()?,
                },
            Expr::Call { function: query::Function::JsonArray { absent, returning }, operands, .. } => {
                use sql_types::postgres::routines::SessionFunction;
                let mut arguments = Vec::with_capacity(operands.len());
                for field in operands {
                    let ty = field.sql_type().map_or(Oid::TEXT, |t| t.base_type().oid());
                    // Strict conversion preserves SQL NULL separately from a JSON null.
                    arguments.push(Self::build(PhysicalExprKind::SessionCall { fields: Box::default(),
                        function: SessionFunction::ToJson(Some(ty)), arguments: vec![self.expression(field)?],
                    }, Oid::JSON.sql_type())?);
                }
                PhysicalExprKind::SessionCall { fields: Box::default(),
                    function: SessionFunction::JsonArray { absent: *absent, binary: *returning == Oid::JSONB },
                    arguments,
                }
            }
            Expr::Call { function: query::Function::JsonRecord { pretty }, operands, .. } => {
                use sql_types::postgres::routines::SessionFunction;
                let Some((Expr::Call {
                    function: query::Function::Record | query::Function::RecordLiteral | query::Function::WholeRow(..),
                    operands: fields, ..
                }, names)) = operands.split_first() else {
                    return Err(PlanBuildError::Unsupported);
                };
                let (pretty, names) = if *pretty {
                    let (flag, names) = names.split_first().ok_or(PlanBuildError::Unsupported)?;
                    (Some(self.expression(flag)?), names)
                } else { (None, names) };
                if names.len() != fields.len() { return Err(PlanBuildError::Unsupported); }
                let mut arguments = Vec::with_capacity(2 * fields.len());
                for (name, field) in names.iter().zip(fields) {
                    arguments.push(self.expression(name)?);
                    let ty = field.sql_type().map_or(Oid::TEXT, |t| t.base_type().oid());
                    arguments.push(Self::build(PhysicalExprKind::SessionCall { fields: Box::default(),
                        function: SessionFunction::ToJson(Some(ty)), arguments: vec![self.expression(field)?],
                    }, Oid::JSON.sql_type())?);
                }
                let record = PhysicalExprKind::SessionCall { fields: Box::default(), function: SessionFunction::JsonRecord, arguments };
                if let Some(flag) = pretty {
                    PhysicalExprKind::SessionCall { fields: Box::default(),
                        function: SessionFunction::ToJson(Some(Oid::JSON)),
                        arguments: vec![Self::build(record, Oid::JSON.sql_type())?, flag],
                    }
                } else { record }
            }
            Expr::Call { function: query::Function::ArrayConstructor, operands, return_type, .. } =>
                PhysicalExprKind::Array {
                    inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                    // A constructed record already carries its PostgreSQL text.
                    element: if operands.first().and_then(Expr::try_return_type).is_some_and(|ty| ty.oid() == return_type.oid()) {
                        return_type.builtin().unwrap_or(Oid::TEXT_ARRAY)
                    } else if return_type.record_element().is_some() {
                        operands.first().and_then(Expr::sql_type).and_then(|ty| ty.base_type().builtin())
                            .filter(|oid| !oid.is_true_array()).unwrap_or(Oid::TEXT)
                    } else {
                        return_type.oid().array_element().ok_or(PlanBuildError::Unsupported)?
                    },
                },
            Expr::Call { function: query::Function::ArrayComparison { procedure, all }, operands, .. } => {
                let [input, array] = operands.as_ref() else { return Err(PlanBuildError::Unsupported) };
                let declaration = array.sql_type().ok_or(PlanBuildError::Unsupported)?;
                let mut types = procedure.argument_types(operands);
                types[1] = if let Some(element) = declaration.record_element() {
                    sql_types::SqlType::composite(element).ok_or(PlanBuildError::Unsupported)?
                } else if let Some(element) = declaration.enum_element() {
                    element.clone()
                } else if let Some(element) = declaration.base_type().oid().array_element() {
                    element.sql_type()
                } else {
                    return Err(PlanBuildError::Unsupported);
                };
                PhysicalExprKind::ArrayComparison {
                    input: self.expression(input)?,
                    array: self.expression(array)?,
                    function: prepare(*procedure, types, result_type.clone(), query::input_collation(operands))?,
                    all: *all,
                }
            }
            Expr::Call { function: query::Function::ArraySubscript(spec), operands, .. } => {
                let (array, bounds) = operands.split_first().ok_or(PlanBuildError::Unsupported)?;
                PhysicalExprKind::Subscript {
                    array: self.expression(array)?,
                    bounds: bounds.iter().map(|value| self.expression(value)).collect::<Result<_,_>>()?,
                    spec: *spec,
                }
            }
            Expr::Call {
                function: function @ (query::Function::ArrayElement | query::Function::ArrayMember),
                operands,
                ..
            } => {
                let [array, key] = operands.as_ref() else { return Err(PlanBuildError::Unsupported) };
                let declaration = array.sql_type().ok_or(PlanBuildError::Unsupported)?;
                let ty = if declaration.enum_element().is_some() {
                    declaration.oid()
                } else {
                    declaration.builtin().ok_or(PlanBuildError::Unsupported)?
                };
                PhysicalExprKind::ArrayAccess {
                    array: self.expression(array)?,
                    key: self.expression(key)?, ty,
                    membership: matches!(function, query::Function::ArrayMember),
                }
            }
            Expr::Call { function: query::Function::Field(slot), operands, return_type: result, .. } => {
                let [input] = operands.as_ref() else { return Err(PlanBuildError::Unsupported) };
                PhysicalExprKind::Field { input: self.expression(input)?, slot: *slot, ty: result.clone() }
            }
            Expr::Call { function: query::Function::Range, operands, .. } => PhysicalExprKind::Range {
                inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
            },
            Expr::Call {
                function: query::Function::Record | query::Function::RecordLiteral | query::Function::WholeRow(..), operands, ..
            } => PhysicalExprKind::Record {
                inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                types: operands
                    .iter()
                    .map(|v| v.sql_type().unwrap_or(sql_types::postgres::Oid::TEXT.sql_type()))
                    .collect(),
            },
            Expr::Call { function, operands, return_type, .. } => self.function(*function, operands, return_type)?,
            Expr::Collate { value, .. } => {
                let input = self.expression(value)?;
                let target = resolved_type(expression)?;
                let collation = target.text_collation().ok_or(PlanBuildError::Unsupported)?;
                if value.try_return_type().and_then(SqlType::text_collation)
                    .is_some_and(|source| source.charset() != collation.charset()) {
                    return Err(PlanBuildError::Unsupported);
                }
                PhysicalExprKind::Collate { input, target }
            }
            Expr::ConvertCharset { value, return_type } => PhysicalExprKind::ConvertCharset {
                input: self.expression(value)?,
                target: return_type.text_collation().ok_or(PlanBuildError::Unsupported)?,
            },
            Expr::Coalesce { operands, .. } => PhysicalExprKind::FirstNonNull {
                inputs: operands.iter().map(|v|self.expression(v)).collect::<Result<_,_>>()?,
                text_type: None,
            },
            Expr::Case(case) => {
                let target = resolved_type(expression)?;
                super::check_projection(&case.otherwise)?;
                let mut arms = Vec::with_capacity(case.arms.len());
                for [condition, value] in &case.arms {
                    super::check_projection(value)?;
                    let condition = self.expression(condition)?;
                    let value = if target == SqlType::NULL || target.is_decimal() {
                        self.expression(value)?
                    } else {
                        self.assignment(value, target.clone())?
                    };
                    arms.push((condition, value));
                }
                let otherwise = if target == SqlType::NULL {
                    None
                } else if target.is_decimal() {
                    Some(self.expression(&case.otherwise)?)
                } else {
                    Some(self.assignment(&case.otherwise, target)?)
                };
                let selector = if let Some(subject) = &case.operand {
                    if arms.len() != case.comparisons.len() {
                        return Err(PlanBuildError::Unsupported);
                    }
                    let input = self.expression(subject)?;
                    let comparisons = arms.iter().zip(&case.comparisons)
                        .map(|((condition, _), &operator)| prepare_subject_comparison(
                            operator, ComparisonType::Value, &input, condition,
                        )).collect::<Result<_, _>>()?;
                    Some(physical_expr::CaseSelector { input, comparisons })
                } else {
                    None
                };
                PhysicalExprKind::Case {
                    selector,
                    arms,
                    otherwise,
                    text_type: None,
                }
            }
            Expr::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(PlanBuildError::Unsupported),
        };
        Self::build(node, result_type)
    }

    pub(crate) fn integer_lookup(
        &mut self,
        predicates: &[Predicate],
        target: &Expr,
        width: usize,
        first_only: bool,
    ) -> Option<physical_plan::ProbeKind> {
        use sql_types::postgres::routines::Volatility;
        let [Predicate::Compare { operator, left, right, .. }] = predicates else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq) { return None; }
        if ![left, right, target].iter().all(|expr| {
            matches!(expr.sql_type().and_then(|t| t.builtin()), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        }) {
            return None;
        }
        let (key, column) = if left.references_outer() { (left, right) } else { (right, left) };
        if !key.references_outer() || key.exceeds_volatility(Volatility::Immutable) {
            return None;
        }
        let local = |slot: physical_expr::InputSlot| slot.0.checked_sub(width).map(physical_expr::InputSlot);
        let inner = local(self.expression(column).ok()?.input_slot()?)?;
        let output = local(self.expression(target).ok()?.input_slot()?)?;
        let key = self.expression(key).ok()?;
        let mut outside = true;
        key.visit_inputs(&mut |slot| outside &= slot.0 < width);
        outside.then_some(physical_plan::ProbeKind::IntegerLookup { key, inner, output, first_only })
    }

    pub(crate) fn integer_correlation(
        &self,
        predicates: &[Predicate],
        width: usize,
    ) -> Option<(physical_expr::InputSlot, physical_expr::InputSlot)> {
        let [Predicate::Compare { operator, left, right, .. }] = predicates else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq) { return None; }
        if ![left, right].iter().all(|expr| {
            matches!(expr.sql_type().and_then(|t| t.builtin()), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        }) {
            return None;
        }
        let mut check = Self::join(self.inputs.clone());
        check.outer_ends.clone_from(&self.outer_ends);
        let l = check.expression(left).ok()?.input_slot()?;
        let r = check.expression(right).ok()?.input_slot()?;
        let (outer, inner) = if l.0 < width { (l, r) } else { (r, l) };
        (outer.0 < width && inner.0 >= width).then(|| (outer, physical_expr::InputSlot(inner.0 - width)))
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        let node = match predicate {
            Predicate::Compare {
                operator,
                comparison_type,
                left,
                right,
            } => {
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                self.compare(*operator, *comparison_type, left, right)?
            }
            Predicate::Between { subject, lower, upper, comparison_types, operators, negated } => {
                let input = self.expression(subject)?;
                let lower = self.expression(lower)?;
                let upper = self.expression(upper)?;
                PhysicalExprKind::Between {
                    operators: [
                        prepare_subject_comparison(operators[0], comparison_types[0], &input, &lower)?,
                        prepare_subject_comparison(operators[1], comparison_types[1], &input, &upper)?,
                    ],
                    input, lower, upper, negated: *negated,
                }
            }
            Predicate::Membership { subject, values, comparison_type, operator, negated } => {
                let input = self.expression(subject)?;
                let members = values.iter().map(|value| self.expression(value)).collect::<Result<Vec<_>, _>>()?;
                let member = members.iter().find(|value| value.result_type() != &SqlType::NULL)
                    .or_else(|| members.first()).ok_or(PlanBuildError::Unsupported)?;
                let index = match operator {
                    query::ComparisonOperator::HashedMembership { equality, .. } =>
                        physical_expr::IntegerMembership::prepare(*equality, &members),
                    _ => None,
                };
                // PostgreSQL builds an array for multiple non-row values.
                // Literal-only and hashed lists need no runtime materialization.
                let evaluate_list = index.is_none() && values.len() > 1
                    && !matches!(operator, query::ComparisonOperator::Native(_))
                    && member.result_type().base_type().oid().array_type().is_some()
                    && values.iter().any(|value| !matches!(value, Expr::Literal(_) | Expr::Null | Expr::Boolean(_) | Expr::Parameter(_)))
                    && !values.iter().any(Expr::depends_on_row);
                PhysicalExprKind::In {
                    index,
                    evaluate_list,
                    operator: prepare_comparison(*operator, *comparison_type, &input, member)?,
                    input, members, all: *negated,
                }
            }
            // Row IS NULL and IS NOT NULL test each field. A row with
            // both null and non-null fields satisfies neither predicate.
            Predicate::NullTest {
                row_width: _,
                operand: Expr::Call { function: query::Function::WholeRow(..) | query::Function::Record, operands, .. },
                negated,
            } if !operands.is_empty() => {
                let fields = operands.iter().map(|field| {
                    let input = self.expression(field)?;
                    Self::build(if *negated { PhysicalExprKind::IsNotNull(input) }
                        else { PhysicalExprKind::IsNull(input) }, Oid::BOOL.sql_type())
                }).collect::<Result<_, _>>()?;
                PhysicalExprKind::And(fields)
            }
            Predicate::NullTest { operand, negated, row_width } => {
                let input = self.expression(operand)?;
                if input.result_type().base_type().is_composite() || input.result_type().record_fields().is_some() {
                    PhysicalExprKind::RecordNull { input, negated: *negated, row_width: *row_width }
                } else if *negated {
                    PhysicalExprKind::IsNotNull(input)
                } else {
                    PhysicalExprKind::IsNull(input)
                }
            }
            Predicate::Logical { operator, operands } => {
                // Parentheses distinguish grouping keys during binding. Once
                // grouped subexpressions have been identified, execute each
                // remaining AND/OR chain as a single short-circuit operation.
                let mut inputs = Vec::with_capacity(operands.len());
                let mut pending = Vec::new();
                let mut source = operands.iter();
                while let Some(operand) = pending.pop().or_else(|| source.next()) {
                    if let Expr::Predicate(test) = operand {
                        if let Predicate::Logical { operator: child, operands: nested } = test.as_ref() {
                            if child == operator && *operator != LogicalOperator::Xor
                                && !self.grouped.as_ref().is_some_and(|group| group.keys.contains(operand))
                            {
                                pending.extend(nested.iter().rev());
                                continue;
                            }
                        }
                    }
                    inputs.push(self.expression(operand)?);
                }
                match operator {
                    LogicalOperator::And => PhysicalExprKind::And(inputs),
                    LogicalOperator::Or => PhysicalExprKind::Or(inputs),
                    LogicalOperator::Xor => PhysicalExprKind::Xor(inputs),
                }
            }
            Predicate::Exists { query, negated } => {
                let result = self.expression(query)?;
                if *negated {
                    PhysicalExprKind::Not(result)
                } else {
                    return Ok(result);
                }
            }
            Predicate::Like { operands: [value, pattern, escape], insensitive } => PhysicalExprKind::Like {
                insensitive: *insensitive,
                input: self.expression(value)?,
                pattern: self.expression(pattern)?,
                escape: self.expression(escape)?,
                cache: Default::default(),
            },
            Predicate::Not(expression) => PhysicalExprKind::Not(self.expression(expression)?),
            Predicate::Truth(expression) => PhysicalExprKind::Truth(self.expression(expression)?),
            _ => return Err(PlanBuildError::Unsupported),
        };
        Self::build(node, Oid::BOOL.sql_type())
    }

    pub fn assignment(
        &mut self,
        expression: &Expr,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        let input = self.expression(expression)?;
        self.assign_input(input, target)
    }

    pub fn constant_assignment(
        &mut self,
        value: ScalarValue,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        let input = PhysicalExpr::constant(value, target.clone());
        self.assign_input(input, target)
    }

    fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: SqlType) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        super::check_declaration(&target)?;
        let target = target.base_type().clone();
        if target.range_subtype().is_some() || target.is_composite() || target.record_element().is_some() || target.is_named_enum() || target.is_blob() {
            return Self::build(PhysicalExprKind::AssignSqlValue { input, target: target.clone() }, target);
        }
        if target.is_varbinary() {
            input = Self::build(PhysicalExprKind::ToBinary(input), Oid::BYTEA.sql_type())?;
        }
        if target.is_integer() || target.is_varchar() || target.is_char() || target.is_varbinary() {
            return Self::build(
                PhysicalExprKind::AssignSqlValue { input, target: target.clone() },
                target,
            );
        }
        let assignment = PhysicalExprKind::assignment(input, &target, OverflowPolicy::Error)
            .ok_or(PlanBuildError::Unsupported)?;
        Self::build(assignment, target)
    }
}

fn prepare(
    procedure: query::ProcedureRef, argument_types: Box<[SqlType]>, return_type: SqlType, input_collation: Option<Oid>,
) -> Result<Arc<FunctionInfo>, PlanBuildError> {
    let description = CallDescription {
        function_oid: procedure.oid,
        operator_oid: procedure.operator,
        variadic_array: procedure.variadic_array,
        argument_types,
        return_type,
        input_collation,
        null_behavior: procedure.null_behavior,
    };
    FunctionManager::prepare(description).map(Arc::new).map_err(|_| PlanBuildError::Unsupported)
}

fn prepare_subject_comparison(
    bound: query::SubjectComparison,
    comparison: ComparisonType,
    left: &PhysicalExpr,
    right: &PhysicalExpr,
) -> Result<physical_expr::PreparedSubjectComparison, PlanBuildError> {
    let Some(cast) = bound.cast else {
        return prepare_comparison(bound.operator, comparison, left, right).map(Into::into);
    };
    let source = left.result_type();
    let mut target = cast.target.sql_type();
    let collation = source.collation_oid();
    if collation != Oid::INVALID && target.collation_oid() != Oid::INVALID {
        target = target.with_collation_oid(collation).ok_or(PlanBuildError::Unsupported)?;
    }
    let function = if cast.function == Oid::INVALID {
        None
    } else {
        let signature = routine(cast.function).ok_or(PlanBuildError::Unsupported)?;
        Some(prepare(
            signature.into(), Box::new([source.clone()]), target.clone(),
            (collation != Oid::INVALID).then_some(collation),
        )?)
    };
    let comparison = prepare_comparison_types(bound.operator, comparison, &target, right.result_type())?;
    Ok(physical_expr::PreparedSubjectComparison {
        comparison,
        cast: Some(Arc::new(physical_expr::SubjectCast { target, function })),
    })
}

fn prepare_comparison(
    operator: query::ComparisonOperator, comparison: ComparisonType, left: &PhysicalExpr, right: &PhysicalExpr,
) -> Result<PreparedComparison, PlanBuildError> {
    prepare_comparison_types(operator, comparison, left.result_type(), right.result_type())
}

fn prepare_comparison_types(
    operator: query::ComparisonOperator, comparison: ComparisonType, left: &SqlType, right: &SqlType,
) -> Result<PreparedComparison, PlanBuildError> {
    match operator {
        query::ComparisonOperator::UserComparison(oid)
        | query::ComparisonOperator::NamedComparison { procedure: oid, .. }
        | query::ComparisonOperator::HashedMembership { comparison: oid, .. } =>
            Ok(PreparedComparison::UserComparison(oid)),
        query::ComparisonOperator::Catalog(procedure) => {
            let mut types = [left.clone(), right.clone()];
            for (index, argument) in types.iter_mut().enumerate() {
                if *argument == SqlType::NULL {
                    *argument = routine(procedure.oid).and_then(|signature| signature.args.get(index))
                        .ok_or(PlanBuildError::Unsupported)?.sql_type();
                }
            }
            let collation = match comparison {
                ComparisonType::Text(charset::TextCollation::C) => Some(Oid::C_COLLATION),
                ComparisonType::Value => types.iter().map(SqlType::collation_oid).find(|oid| *oid != Oid::INVALID),
            };
            Ok(PreparedComparison::Catalog(prepare(procedure, Box::new(types), Oid::BOOL.sql_type(), collation)?))
        }
        query::ComparisonOperator::Native(operation) => Ok(PreparedComparison::Native(operation, comparison.collation())),
    }
}

fn resolved_type(expression: &Expr) -> Result<SqlType, PlanBuildError> {
    expression
        .try_return_type()
        .cloned()
        .ok_or(PlanBuildError::Unsupported)
}

#[test]
fn long_logical_chains_lower_in_order_up_to_grouped_operands() {
    for operator in [LogicalOperator::And, LogicalOperator::Or] {
        let pair = |left, right| Expr::Predicate(Box::new(Predicate::Logical {
            operator,
            operands: vec![left, right],
        }));
        let key = pair(Expr::Boolean(false), Expr::Boolean(true));
        let mut expression = key.clone();
        for _ in 0..80 {
            expression = pair(Expr::Boolean(true), expression);
        }
        let mut lower = PhysicalExprBuilder::new(&[]);
        lower.grouped = Some(GroupProjection { keys: vec![key], ..Default::default() });
        let physical = lower.expression(&expression).unwrap();
        let inputs = match physical.kind() {
            PhysicalExprKind::And(inputs) | PhysicalExprKind::Or(inputs) => inputs,
            _ => panic!("expected a logical chain"),
        };
        assert_eq!(inputs.len(), 81);
        assert_eq!(inputs[80].input_slot(), Some(physical_expr::InputSlot(0)));
    }
}

#[test]
fn postgres_concat_uses_type_output_and_stays_distinct_from_textcat() {
    physical_expr::with_test_context(|context| {
        use charset::TextCollation;
        use sql_types::postgres::{builtins::procedure, routines::routine};
        use physical_plan::{Projection, ProjectionItem};

        let compile = |oid, types: &[Oid]| {
            let operands = types.iter().enumerate().map(|(index, ty)| {
                Expr::Parameter(BoundParameter::Prepare { index, sql_type: Some(ty.sql_type()) })
            }).collect();
            PhysicalExprBuilder::new(&[]).expression(&Expr::Call {
                sql: None,
                function: routine(oid).unwrap().into(),
                operands,
                return_type: Oid::TEXT.sql_type(),
                nullable: true,
            }).unwrap()
        };
        let text = |value: &str| ScalarValue::text(value.as_bytes().into(), TextCollation::C).unwrap();
        let program = compile(procedure::CONCAT, &[Oid::BOOL, Oid::BOOL, Oid::INT4, Oid::NUMERIC, Oid::TEXT, Oid::BYTEA]);
        let values = [
            ScalarValue::boolean(true), ScalarValue::boolean(false), ScalarValue::integer(-42),
            ScalarValue::decimal(Decimal::from_sql_text(b"1.20").unwrap()).unwrap(),
            text("😀"), ScalarValue::binary([0xab, 0xc0].into()),
        ];
        assert_eq!(program.evaluate_without_row(&values, context), Ok(text("tf-421.20😀\\xabc0")));

        for (kind, argument, expected) in [
            (Oid::FLOAT4, ScalarValue::float(1e-4), "0.0001"),
            (Oid::FLOAT4, ScalarValue::float(1e-5), "1e-05"),
            (Oid::FLOAT4, ScalarValue::float(1e6), "1e+06"),
            (Oid::FLOAT8, ScalarValue::double(1e15), "1e+15"),
            (Oid::FLOAT8, ScalarValue::double(-0.0), "-0"),
            (Oid::FLOAT8, ScalarValue::double(f64::NEG_INFINITY), "-Infinity"),
            (Oid::FLOAT8, ScalarValue::double(f64::NAN), "NaN"),
        ] {
            let program = compile(procedure::CONCAT, &[kind]);
            assert_eq!(program.evaluate_without_row(&[argument], context), Ok(text(expected)));
        }

        let calls = [procedure::TEXTCAT, procedure::CONCAT, procedure::TEXTCAT, procedure::CONCAT].map(|oid| compile(oid, &[Oid::TEXT, Oid::TEXT]));
        let columns = vec![sql_types::ColumnDesc::new(Oid::TEXT.sql_type(), true); calls.len()];
        let projection = super::share_projection(calls.into(), &columns).unwrap();
        let Projection::Expressions { mut items, memo_slots, .. } = projection else {
            panic!("expected expression projection")
        };
        // A join rewrite prepends a forwarded key. Computed outputs must move
        // one slot while the shared calls retain their per-row memo slots.
        items.insert(0, ProjectionItem::Forward(physical_expr::InputSlot(0)));
        let Projection::Expressions { items, memo_slots, layout } = Projection::from_items(items, memo_slots) else {
            panic!("expected expression projection")
        };
        let workspace = layout.workspace(memo_slots);
        for (value, expected) in [(text("A"), text("A")), (ScalarValue::NULL, text(""))] {
            let mut results = vec![text("key"); items.len()];
            let computed = items.iter().filter_map(|item| match item {
                ProjectionItem::Compute { expr, .. } => Some(expr.as_ref()),
                _ => None,
            });
            workspace.evaluate_projection_into(
                computed,
                |_, _| unreachable!(),
                &[value, ScalarValue::NULL],
                context,
                |slot, value| {
                    results[slot] = value;
                    Ok(())
                },
            ).unwrap();
            assert_eq!(results, [text("key"), ScalarValue::NULL, expected.clone(), ScalarValue::NULL, expected]);
        }
    })
}

#[test]
fn array_comparisons_use_the_selected_operator_and_sql_null_rules() {
    use sql_types::postgres::builtins::procedure;

    let operand = |index, oid: Oid| Expr::Parameter(BoundParameter::Prepare {
        index, sql_type: Some(oid.sql_type()),
    });
    let comparison = |oid, all| {
        PhysicalExprBuilder::new(&[]).expression(&Expr::Call {
            sql: None,
            function: query::Function::ArrayComparison { procedure: routine(oid).unwrap().into(), all },
            operands: Box::new([operand(0, Oid::TEXT), operand(1, Oid::TEXT_ARRAY)]),
            return_type: Oid::BOOL.sql_type(),
            nullable: true,
        }).unwrap()
    };
    let any = comparison(procedure::TEXTICREGEXEQ, false);
    let all = comparison(procedure::TEXTREGEXNE, true);
    let text = |value: &str| ScalarValue::from_bytes(&Oid::TEXT.sql_type(), value.as_bytes()).unwrap();
    physical_expr::with_test_context(|context| {
        let evaluate = |expr: &PhysicalExpr, array: &str| {
            expr.evaluate_without_row(&[text("Blue"), text(array)], context)
        };
        assert_eq!(evaluate(&any, "{NULL,^red,^blue}"), Ok(ScalarValue::boolean(true)));
        assert_eq!(evaluate(&all, "{NULL,^red,^blue}"), Ok(ScalarValue::NULL));
        assert_eq!(evaluate(&all, "{NULL,^Blue}"), Ok(ScalarValue::boolean(false)));
        assert_eq!(evaluate(&any, "{}"), Ok(ScalarValue::boolean(false)));
        assert_eq!(evaluate(&all, "{}"), Ok(ScalarValue::boolean(true)));
    });
}

#[test]
fn character_typmod_distinguishes_assignment_from_explicit_cast() {
    use sql_types::postgres::builtins::CASTS;

    physical_expr::with_test_context(|context| {
        for oid in [Oid::VARCHAR, Oid::BPCHAR] {
            let cast = *CASTS.iter().find(|cast| cast.source == oid && cast.target == oid).unwrap();
            use sql_types::postgres::routines::Coercion::*;
            let coerce = |value: &str, usage| {
                let expr = Expr::Call {
                    sql: None,
                    function: query::Function::CatalogCast { cast, context: usage },
                    operands: Box::new([Expr::Parameter(BoundParameter::Prepare {
                        index: 0, sql_type: Some(oid.sql_type()),
                    })]),
                    return_type: oid.declared(1).unwrap(),
                    nullable: false,
                };
                let value = ScalarValue::from_bytes(&oid.sql_type(), value.as_bytes()).unwrap();
                PhysicalExprBuilder::new(&[]).expression(&expr).unwrap().evaluate_without_row(&[value], context)
            };
            let expected = ScalarValue::from_bytes(&oid.sql_type(), "海".as_bytes()).unwrap();
            assert_eq!(coerce("海星", Assignment), Err(physical_expr::Error::StringTooLong));
            assert_eq!(coerce("海 ", Assignment), Ok(expected.clone()));
            assert_eq!(coerce("海星", Implicit), Err(physical_expr::Error::StringTooLong));
            assert_eq!(coerce("海星", Explicit), Ok(expected));
        }
    });
}

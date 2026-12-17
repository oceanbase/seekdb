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

//! Lower bound single-table expressions into the shared Rust evaluator.

use std::collections::BTreeMap;
use std::sync::Arc;

use charset::TextCollation;
use scalar::{
    BinaryOp, Decimal, DivisionByZero, OverflowPolicy, PhysicalExpr, PhysicalExprKind, ScalarValue,
};
use sql_types::postgres::routines::SessionFunction;
use sql_types::{IntegerWidth, Oid, SqlType};

use query::{
    BoundParameter, ColumnRef, ComparisonType, Expr, LiteralForm, LogicalOperator, Predicate,
};
use sql_function::{CallDescription, FunctionInfo, FunctionManager};
use scalar::{PreparedComparison, Decimal, OverflowPolicy, PhysicalExpr, PhysicalExprKind, ScalarValue};
use sql_types::{postgres::routines::routine, Oid, SqlType};

#[derive(Debug)]
pub enum LoweringError {
    Unsupported,
    Evaluation(scalar::Error),
}

impl From<LoweringError> for error::Error {
    fn from(error: LoweringError) -> Self {
        match error {
            LoweringError::Unsupported => sql_error::unsupported(),
            LoweringError::Evaluation(error) => error.into(),
        }
    }
}

impl From<scalar::Error> for LoweringError {
    fn from(value: scalar::Error) -> Self {
        Self::Evaluation(value)
    }
}

#[derive(Default)]
struct GroupProjection {
    keys: Vec<Expr>,
    inputs: Vec<Expr>,
    probes: BTreeMap<usize, scalar::InputSlot>,
}

pub(crate) struct Lowering<'a> {
    next_site: usize,
    grouped: Option<GroupProjection>,
    inputs: Vec<&'a [u64]>,
    // The executor prefixes a correlated row with enclosing rows, oldest
    // first. Each boundary is the end relation index of one enclosing scope.
    outer_ends: Vec<usize>,
    scalar_ids: Vec<usize>,
    parameter_types: BTreeMap<usize, sql_types::SqlType>,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self { inputs, grouped: None, outer_ends: Vec::new(), scalar_ids: Vec::new(), parameter_types: BTreeMap::new() }
    }

    pub(crate) fn correlated(parents: &[&'a [Vec<u64>]], local: &'a [Vec<u64>]) -> Self {
        let mut lower = Self::join(Vec::new());
        for scope in parents {
            lower.inputs.extend(scope.iter().map(Vec::as_slice));
            lower.outer_ends.push(lower.inputs.len());
        }
        lower.inputs.extend(local.iter().map(Vec::as_slice));
        lower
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
        test: &optimizer::SubqueryTest,
    ) -> Result<(Vec<Arc<PhysicalExpr>>, executor::plan::SubqueryTest), LoweringError> {
        use executor::plan::SubqueryTest;
        let left = match test {
            optimizer::SubqueryTest::Quantified { left, .. } => Some(self.expression(left)?),
            _ => None,
        };
        self.inputs.push(columns);
        self.outer_ends.push(1);
        let membership = self.integer_correlation(predicates, self.inputs[0].len());
        let predicates = predicates.iter().map(|p| self.predicate(p)).collect::<Result<Vec<_>, _>>()?;
        let test = match test {
            optimizer::SubqueryTest::Exists { negated } => {
                SubqueryTest::Exists { negated: *negated, membership }
            }
            optimizer::SubqueryTest::Quantified { operator, right, left: lhs, any } => {
                let integer = |expr: &Expr| {
                    matches!(
                        expr.sql_type().and_then(|t| t.builtin()),
                        Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
                    )
                };
                let independent = predicates.is_empty()
                    && *any
                    && crate::access::key_comparison(*operator) == Some(scalar::Comparison::Eq)
                    && integer(lhs)
                    && integer(right);
                let right = match right {
                    Expr::OutputRef { index, .. } if index.0 < columns.len() => Self::build(
                        PhysicalExprKind::Input(scalar::InputSlot(self.inputs[0].len() + index.0)),
                        resolved_type(right)?,
                    )?,
                    _ => self.expression(right)?,
                };
                let left = left.ok_or(LoweringError::Unsupported)?;
                let membership = if independent {
                    let width = self.inputs[0].len();
                    left.input_slot().zip(right.input_slot()).and_then(|(l, r)| {
                        (l.0 < width && r.0 >= width).then(|| (l, scalar::InputSlot(r.0 - width)))
                    })
                } else {
                    None
                };
                let comparison = Self::build(
                    self.compare(*operator, ComparisonType::Value, left, right)?,
                    Oid::BOOL.sql_type(),
                )?;
                SubqueryTest::Quantified { comparison, any: *any, membership }
            }
        };
        self.inputs.pop();
        self.outer_ends.pop();
        Ok((predicates, test))
    }

    pub fn parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    fn build(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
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
    ) -> Result<PhysicalExprKind, LoweringError> {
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
            PreparedComparison::Native(operation, collation) =>
                PhysicalExprKind::NativeCompare(operation, collation, left, right),
        })
    }

    fn function(
        &mut self, function: query::Function, operands: &[Expr], result: &SqlType,
    ) -> Result<PhysicalExprKind, LoweringError> {
        use query::Function::*;
        let (procedure, arguments, types) = match (function, operands) {
            (Procedure(procedure), _) => {
                let arguments = operands.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?;
                (procedure, arguments, procedure.argument_types(operands))
            }
            (EnumCast(_) | DomainCast(_) | RecordInput(_), [value]) => {
                let Some(sql_types::postgres::routines::Implementation::Session(function)) = function.implementation() else {
                    return Err(LoweringError::Unsupported);
                };
                return Ok(PhysicalExprKind::SessionCall { function, arguments: vec![self.expression(value)?] });
            }
            (NullIf(operator), [left, right]) => {
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let comparison = prepare_comparison(operator, ComparisonType::Value, &left, &right)?;
                return Ok(PhysicalExprKind::NullIf(comparison, left, right));
            }
            (CatalogCast { cast, assignment }, [value]) if cast.function != Oid::INVALID => {
                let signature = routine(cast.function).ok_or(LoweringError::Unsupported)?;
                let mut arguments = vec![self.expression(value)?];
                // pg_cast support functions may take a destination typmod
                // and an explicit-cast flag in addition to the source.
                match signature.args {
                    [_] => {}
                    [_, Oid::INT4] | [_, Oid::INT4, Oid::BOOL] => {
                        arguments.push(PhysicalExpr::constant(ScalarValue::integer(result.typmod()), Oid::INT4.sql_type()));
                        if signature.args.len() == 3 {
                            arguments.push(PhysicalExpr::constant(ScalarValue::boolean(!assignment), Oid::BOOL.sql_type()));
                        }
                    }
                    _ => return Err(LoweringError::Unsupported),
                }
                let types = arguments.iter().map(|value| value.result_type().clone()).collect();
                (signature.into(), arguments.into_boxed_slice(), types)
            }
            (Cast | AssignmentCast | RegclassLiteral | RegprocLiteral | CatalogCast { .. }, [value]) => return Ok(PhysicalExprKind::Convert { input: self.expression(value)? }),
            _ => return Err(LoweringError::Unsupported),
        };
        let function = prepare(procedure, types, result.clone(), query::input_collation(operands))?;
        Ok(self.call(function, procedure.volatility, arguments))
    }

    /// Lower scalar operations above the aggregate, replacing each group
    /// key or aggregate call by a reference to the corresponding output.
    pub(super) fn group_projection<'e>(
        &mut self,
        keys: Vec<Expr>,
        targets: impl Iterator<Item = &'e Expr> + Clone,
        having: &[Predicate],
        probe_ids: &[usize],
    ) -> Result<(Vec<Expr>, Vec<Arc<PhysicalExpr>>, Vec<Arc<PhysicalExpr>>), LoweringError> {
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
            for (i, &id) in probe_ids.iter().enumerate() {
                probes.insert(id, scalar::InputSlot(width + i));
            }
        }
        self.grouped = Some(GroupProjection { keys, inputs: Vec::new(), probes });
        let expressions = targets.map(|t| self.expression(t)).collect::<Result<_, _>>()?;
        // HAVING can consume aggregates that are absent from SELECT.
        let predicates = having.iter().map(|p| self.predicate(p)).collect::<Result<_, _>>()?;
        let group = self.grouped.take().ok_or(LoweringError::Unsupported)?;
        if let Some(first) = group.probes.values().map(|slot| slot.0).min() {
            if first != group.inputs.len() {
                return Err(LoweringError::Unsupported);
            }
        }
        Ok((group.inputs, expressions, predicates))
    }

    pub fn expression(&mut self, expression: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        self.lower_expression(expression, false)
    }

    pub(crate) fn function_scan(&mut self, expression: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        // OUT columns describe the row layout even for a single RECORD.
        let fields = !expression.output_fields().is_empty();
        self.lower_expression(expression, fields)
    }

    fn lower_expression(
        &mut self,
        expression: &Expr,
        has_output_fields: bool,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let result_type = match expression.try_return_type() {
            Some(declaration) if has_output_fields && declaration.oid() == Oid::RECORD => declaration.clone(),
            Some(declaration) => {
                super::check_declaration(declaration)?;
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
                let slot = scalar::InputSlot(group.inputs.len());
                group.inputs.push(expression.clone());
                return Self::build(PhysicalExprKind::Input(slot), result_type);
            }
            if let Expr::Subquery { index, width: 1, .. } = expression {
                let slot = group.probes.get(index).ok_or(LoweringError::Unsupported)?;
                return Self::build(PhysicalExprKind::Input(*slot), result_type);
            }
            if matches!(expression, Expr::Column(_)) {
                return Err(LoweringError::Unsupported);
            }
        }
        let node = match expression {
            Expr::StatementTimestamp { utc, with_zone, precision } => {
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
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Constant(
                    ScalarValue::signed_integer(width, *value).map_err(scalar::Error::from)?,
                )
            }
            // The parser retains these digits as a u64. PostgreSQL assigns
            // numeric to literals outside bigint range, even within arithmetic.
            Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(
                ScalarValue::decimal(Decimal::from_integer(i128::from(*value)))
                    .map_err(scalar::Error::from)?,
            ),
            Expr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                let value = ScalarValue::from_bytes(&literal.return_type, literal.bytes.as_ref())
                    .map_err(scalar::Error::from)?;
                PhysicalExprKind::Constant(value)
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Temporal => {
                PhysicalExprKind::Constant(ScalarValue::bigint(i64::from_le_bytes(
                    literal.bytes.as_ref().try_into().map_err(|_| LoweringError::Unsupported)?,
                )))
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                let ty = &literal.return_type;
                let value = Decimal::parse_literal(&literal.bytes, ty).map_err(scalar::Error::Decimal)?;
                PhysicalExprKind::Constant(
                    ScalarValue::decimal_with_type(ty, value).map_err(scalar::Error::from)?,
                )
            }
            Expr::Subquery { index, width: 1, .. } => {
                let slot = self.scalar_ids.binary_search(index).map_err(|_| LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(self.inputs.iter().map(|v| v.len()).sum::<usize>() + slot))
            }
            Expr::Call { function: query::Function::Sql(_), sql: Some(def), operands, .. } => {
                if let Some(inlined) = def.inline(operands) {
                    return self.expression(&inlined);
                }
                let arguments = operands.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?;
                let query::FunctionBody::Expression(expr) = &def.body else {
                    return Self::build(
                        PhysicalExprKind::SessionCall {
                            function: sql_types::postgres::routines::SessionFunction::Block {
                                oid: def.oid,
                                strict: def.strict,
                                returns_set: def.returns_set,
                            },
                            arguments,
                        },
                        result_type,
                    );
                };
                let ids: Vec<_> = (1..=def.args.len() as u64).collect();
                PhysicalExprKind::SqlCall {
                    arguments,
                    body: Lowering::new(&ids).expression(expr)?,
                    returns_set: def.returns_set,
                    strict: def.strict,
                    notices: def
                        .notices
                        .iter()
                        .map(|n| {
                            Ok(scalar::FunctionNotice {
                                parts: n.parts.clone(),
                                arguments: n
                                    .arguments
                                    .iter()
                                    .map(|&i| {
                                        Ok((i, def.args[i].builtin().ok_or(LoweringError::Unsupported)?))
                                    })
                                    .collect::<Result<_, LoweringError>>()?,
                            })
                        })
                        .collect::<Result<_, LoweringError>>()?,
                }
            }
            Expr::Column(ColumnRef::Column(column))
            | Expr::OuterColumn { value: ColumnRef::Column(column), .. } => {
                let levels = match expression {
                    Expr::OuterColumn { levels, .. } => *levels,
                    _ => 0,
                };
                let scope = self.outer_ends.len().checked_sub(levels).ok_or(LoweringError::Unsupported)?;
                let start = if scope == 0 { 0 } else { self.outer_ends[scope - 1] };
                let end = self.outer_ends.get(scope).copied().unwrap_or(self.inputs.len());
                if column.relation.0 >= end - start {
                    return Err(LoweringError::Unsupported);
                }
                let relation = start + column.relation.0;
                let ids = self.inputs.get(relation).ok_or(LoweringError::Unsupported)?;
                let offset: usize = self.inputs[..relation].iter().map(|c| c.len()).sum();
                let index = match column.identity {
                    query::ColumnIdentity::Catalog(id) => ids.iter().position(|&slot| slot == id.0),
                    query::ColumnIdentity::Output(query::OutputOrdinal(slot)) if slot < ids.len() => {
                        Some(slot)
                    }
                    _ => None,
                }
                .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(offset + index))
            }
            Expr::Call { function: query::Function::MinMax { greatest }, operands, return_type, .. } =>
                PhysicalExprKind::MinMax {
                    greatest: *greatest,
                    inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                    collation: return_type.base_type().text_collation(),
                },
            Expr::Call { function: query::Function::ArrayConstructor, operands, return_type, .. } =>
                PhysicalExprKind::Array {
                    inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                    // A constructed record already carries its PostgreSQL text.
                    element: if return_type.record_element().is_some() {
                        Oid::TEXT
                    } else {
                        return_type.oid().array_element().ok_or(LoweringError::Unsupported)?
                    },
                },
            Expr::Call { function: query::Function::ArrayComparison { procedure, all }, operands, .. } => {
                let [input, array] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                if array.sql_type().and_then(|ty| ty.builtin()) != Some(Oid::TEXT_ARRAY) {
                    return Err(LoweringError::Unsupported);
                }
                // The selected operator consumes one element, not the whole array.
                let mut types = procedure.argument_types(operands);
                types[1] = Oid::TEXT.sql_type();
                PhysicalExprKind::ArrayComparison {
                    input: self.expression(input)?,
                    array: self.expression(array)?,
                    function: prepare(*procedure, types, result_type.clone(), query::input_collation(operands))?,
                    all: *all,
                }
            }
            Expr::Call {
                function: function @ (query::Function::ArrayElement | query::Function::ArrayMember),
                operands,
                ..
            } => {
                let [array, key] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let ty = array.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::ArrayAccess {
                    array: self.expression(array)?, key: self.expression(key)?, ty,
                    membership: matches!(function, query::Function::ArrayMember),
                }
            }
            Expr::Call { function: query::Function::Field(slot), operands, return_type: result, .. } => {
                let [input] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Field { input: self.expression(input)?, slot: *slot, ty: result.clone() }
            }
            Expr::Call {
                function: query::Function::Record | query::Function::RecordLiteral | query::Function::WholeRow(_), operands, ..
            } => PhysicalExprKind::Record {
                inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                types: operands
                    .iter()
                    .map(|v| v.sql_type().unwrap_or(sql_types::postgres::Oid::TEXT.sql_type()))
                    .collect(),
            },
            Expr::Call { function: query::Function::Extremum { greatest }, operands, .. } =>
                PhysicalExprKind::Extremum {
                    inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                    greatest: *greatest,
                },
            Expr::Call { function, operands, return_type, .. } => {
                use sql_types::postgres::routines::Implementation;
                match (function.implementation().ok_or(LoweringError::Unsupported)?, operands.as_ref()) {
                    (Implementation::Sleep, [seconds]) => PhysicalExprKind::Sleep(self.expression(seconds)?),
                    (Implementation::ClockTimestamp, []) => PhysicalExprKind::ClockTimestamp,
                    (Implementation::RandomUuid, []) => PhysicalExprKind::RandomUuid,
                    (Implementation::Random, []) => PhysicalExprKind::Random,
                    (Implementation::Random, [min, max]) => PhysicalExprKind::Binary(
                        BinaryOp::RandomInteger,
                        self.expression(min)?,
                        self.expression(max)?,
                    ),
                    (Implementation::JsonbContains, [document, query])
                    | (Implementation::JsonbContained, [query, document]) => PhysicalExprKind::Binary(
                        BinaryOp::JsonbContains, self.expression(document)?, self.expression(query)?),
                    (Implementation::ConvertTo, [data, encoding]) => PhysicalExprKind::Binary(
                        BinaryOp::ConvertTo, self.expression(data)?, self.expression(encoding)?),
                    (Implementation::Decode, [data, format]) => PhysicalExprKind::Binary(
                        BinaryOp::Decode, self.expression(data)?, self.expression(format)?),
                    (Implementation::BitOr, [a, b]) => PhysicalExprKind::Binary(
                        BinaryOp::BitOr, self.expression(a)?, self.expression(b)?),
                    (Implementation::ShiftLeft(ty), [a, b]) => PhysicalExprKind::Binary(
                        BinaryOp::ShiftLeft(ty), self.expression(a)?, self.expression(b)?),
                    (Implementation::GetByte, [data, index]) => PhysicalExprKind::Binary(
                        BinaryOp::GetByte, self.expression(data)?, self.expression(index)?),
                    (Implementation::Encode, [data, format]) => PhysicalExprKind::Binary(
                        BinaryOp::Encode, self.expression(data)?, self.expression(format)?),
                    (Implementation::Md5, [value]) => PhysicalExprKind::Md5(self.expression(value)?),
                    (Implementation::HashText, [value]) => PhysicalExprKind::HashText(self.expression(value)?),
                    (Implementation::HashTextExtended, [value, seed]) => PhysicalExprKind::Binary(
                        BinaryOp::HashTextExtended, self.expression(value)?, self.expression(seed)?),
                    (Implementation::JsonbConcat, [left, right]) => PhysicalExprKind::Binary(
                        BinaryOp::JsonbConcat, self.expression(left)?, self.expression(right)?),
                    (Implementation::JsonbExists, [document, key]) => PhysicalExprKind::Binary(
                        BinaryOp::JsonbExists, self.expression(document)?, self.expression(key)?),
                    (Implementation::JsonField { subscript, text, jsonb }, [document, key]) => PhysicalExprKind::Binary(
                        BinaryOp::JsonField { subscript, text, jsonb },
                        self.expression(document)?,
                        self.expression(key)?,
                    ),
                    (Implementation::ArrayPredicate(op), [a, b]) => {
                        let ty =
                            a.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                        PhysicalExprKind::Binary(
                            BinaryOp::ArrayPredicate(ty, op),
                            self.expression(a)?,
                            self.expression(b)?,
                        )
                    }
                    (Implementation::ArrayPush { prepend }, [a, b]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayPush(return_type.builtin().ok_or(LoweringError::Unsupported)?, prepend),
                        self.expression(a)?,
                        self.expression(b)?,
                    ),
                    (Implementation::ArrayConcat, [a, b]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayConcat(return_type.builtin().ok_or(LoweringError::Unsupported)?),
                        self.expression(a)?,
                        self.expression(b)?,
                    ),
                    (Implementation::Session(function @ (SessionFunction::JsonBuildObject | SessionFunction::JsonBuildArray | SessionFunction::ConcatWs)), arguments) => {
                        // Each variadic argument needs its own type output function.
                        let arguments = arguments.iter().enumerate().map(|(i, arg)| {
                            let ty = arg.sql_type().map_or(Oid::TEXT, |t| t.base_type().oid());
                            let conversion = if function == SessionFunction::ConcatWs {
                                SessionFunction::TypeOutput(ty)
                            } else if function == SessionFunction::JsonBuildObject && i % 2 == 0 {
                                SessionFunction::JsonKey(ty)
                            } else {
                                SessionFunction::ToJson(Some(ty))
                            };
                            Self::build(PhysicalExprKind::SessionCall {
                                function: conversion,
                                arguments: vec![self.expression(arg)?],
                            }, Oid::TEXT.sql_type())
                        }).collect::<Result<_, _>>()?;
                        PhysicalExprKind::SessionCall { function, arguments }
                    }
                    (Implementation::Session(function), arguments) => PhysicalExprKind::SessionCall {
                        function: match function {
                            SessionFunction::ToJsonb(_) => {
                                SessionFunction::ToJsonb(arguments[0].sql_type().map(|t| t.base_type().oid()))
                            }
                            sql_types::postgres::routines::SessionFunction::ToJson(_) => {
                                sql_types::postgres::routines::SessionFunction::ToJson(
                                    arguments[0].sql_type().map(|t| t.base_type().oid()),
                                )
                            }
                            SessionFunction::ArrayPosition(_) => SessionFunction::ArrayPosition(
                                arguments[0].sql_type().and_then(|ty| ty.builtin())
                                    .ok_or(LoweringError::Unsupported)?,
                            ),
                            sql_types::postgres::routines::SessionFunction::Unnest(_) => {
                                sql_types::postgres::routines::SessionFunction::Unnest(
                                    arguments[0]
                                        .sql_type()
                                        .and_then(|ty| ty.builtin())
                                        .ok_or(LoweringError::Unsupported)?,
                                )
                            }
                            _ => function,
                        },
                        arguments: arguments
                            .iter()
                            .map(|arg| self.expression(arg))
                            .collect::<Result<_, _>>()?,
                    },
                    (kind @ (Implementation::DateTrunc | Implementation::DateTruncZoned), [unit, time]) =>
                        PhysicalExprKind::Binary(BinaryOp::DateTrunc { zoned: matches!(kind, Implementation::DateTruncZoned) },
                            self.expression(unit)?, self.expression(time)?),
                    (kind @ (Implementation::TimezoneLocal | Implementation::TimezoneUtc), [zone, time]) =>
                        PhysicalExprKind::Binary(BinaryOp::TimeZone { to_local: matches!(kind, Implementation::TimezoneLocal) },
                            self.expression(zone)?, self.expression(time)?),
                    (Implementation::Power, [base, exponent]) =>
                        PhysicalExprKind::Binary(BinaryOp::Power, self.expression(base)?, self.expression(exponent)?),
                    (Implementation::IntervalScale { reversed, divide }, [left, right]) => {
                        let (span, factor) = if reversed { (right, left) } else { (left, right) };
                        PhysicalExprKind::Binary(BinaryOp::IntervalScale { divide },
                            self.expression(span)?, self.expression(factor)?)
                    }
                    (Implementation::TimestampDifference, [left, right]) =>
                        PhysicalExprKind::Binary(BinaryOp::TimestampDifference, self.expression(left)?, self.expression(right)?),
                    (Implementation::Extract | Implementation::ExtractZoned, [unit, value]) => {
                        let source = value.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                        PhysicalExprKind::Binary(BinaryOp::Extract(source), self.expression(unit)?, self.expression(value)?)
                    }
                    (Implementation::DateShift { subtract, reversed }, [left, right]) => {
                        let (date, days) = if reversed { (right, left) } else { (left, right) };
                        PhysicalExprKind::Binary(BinaryOp::DateShift { subtract }, self.expression(date)?, self.expression(days)?)
                    }
                    (Implementation::TimestampShift { zoned, subtract, reversed }, [left, right]) => {
                        let (ts, interval) = if reversed { (right, left) } else { (left, right) };
                        let mut input = self.expression(ts)?;
                        if ts.sql_type().and_then(|ty| ty.builtin()) == Some(Oid::DATE) {
                            // Date + interval starts at local midnight and returns
                            // a timestamp, unlike date + integer which returns a date.
                            input = Self::build(
                                PhysicalExprKind::Unary {
                                    input, function: Implementation::Convert,
                                    source: Oid::DATE, result: return_type.clone(),
                                },
                                return_type.clone(),
                            )?;
                        }
                        PhysicalExprKind::Binary(BinaryOp::TimestampShift { zoned, subtract },
                            input, self.expression(interval)?)
                    }
                    (Implementation::Arithmetic(op), [left, right]) => {
                        let ty = return_type.builtin().ok_or(LoweringError::Unsupported)?;
                        let mut lhs = self.expression(left)?;
                        let mut rhs = self.expression(right)?;
                        if ty == Oid::FLOAT8 {
                            for (expr, slot) in [(left, &mut lhs), (right, &mut rhs)] {
                                if expr.sql_type().and_then(|t| t.builtin()) == Some(Oid::FLOAT4) {
                                    *slot = Self::build(
                                        PhysicalExprKind::Unary {
                                            input: slot.clone(),
                                            function: Implementation::Convert,
                                            source: Oid::FLOAT4,
                                            result: return_type.clone(),
                                        },
                                        return_type.clone(),
                                    )?;
                                }
                            }
                        }
                        PhysicalExprKind::Binary(arithmetic(op, ty)?, lhs, rhs)
                    }
                    (Implementation::SerialSequence, [table, column]) => PhysicalExprKind::SerialSequence {
                        table: self.expression(table)?,
                        column: self.expression(column)?,
                    },
                    (Implementation::ViewDefinition, [key, options @ ..]) => {
                        PhysicalExprKind::ViewDefinition {
                            input: self.expression(key)?,
                            pretty: options.first().map(|option| self.expression(option)).transpose()?,
                        }
                    }
                    (Implementation::Regex { insensitive, negate }, [left, right]) => {
                        PhysicalExprKind::Regex {
                            input: self.expression(left)?,
                            pattern: self.expression(right)?,
                            insensitive,
                            negate,
                            mode: scalar::PatternMode::Single,
                            cache: Default::default(),
                        }
                    }
                    (Implementation::FormatInteger, [value, template]) => PhysicalExprKind::Binary(
                        BinaryOp::FormatInteger,
                        self.expression(value)?,
                        self.expression(template)?,
                    ),
                    (Implementation::ArrayToString, [array, separator]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayToString(
                            array.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?,
                        ),
                        self.expression(array)?,
                        self.expression(separator)?,
                    ),
                    (op @ (Implementation::ArrayUpper | Implementation::ArrayLength), [array, dim]) => {
                        let ty =
                            array.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                        let op = if matches!(op, Implementation::ArrayLength) {
                            BinaryOp::ArrayLength(ty)
                        } else {
                            BinaryOp::ArrayUpper(ty)
                        };
                        PhysicalExprKind::Binary(op, self.expression(array)?, self.expression(dim)?)
                    }
                    (Implementation::Substring, [input, position, length @ ..]) if length.len() <= 1 => {
                        PhysicalExprKind::Substring {
                            input: self.expression(input)?,
                            position: self.expression(position)?,
                            length: length.first().map(|value| self.expression(value)).transpose()?,
                            text_type: Some(TextCollation::C),
                            standard: true,
                        }
                    }
                    (Implementation::Concat | Implementation::ConcatWithCast, [left, right]) => {
                        PhysicalExprKind::Concat {
                            inputs: vec![self.expression(left)?, self.expression(right)?],
                            text_type: Some(TextCollation::C),
                            max_bytes: i32::MAX as usize,
                        }
                    }
                    (Implementation::Trunc, [number, places]) => PhysicalExprKind::Binary(
                        BinaryOp::TruncateDecimal,
                        self.expression(number)?,
                        self.expression(places)?,
                    ),
                    (Implementation::Round, [number, places]) => PhysicalExprKind::Binary(
                        BinaryOp::RoundDecimal,
                        self.expression(number)?,
                        self.expression(places)?,
                    ),
                    (Implementation::NullIf(op), [left, right]) => PhysicalExprKind::Binary(
                        BinaryOp::NullIf(op),
                        self.expression(left)?,
                        self.expression(right)?,
                    ),
                    (Implementation::Compare(op), [l, r]) => PhysicalExprKind::Binary(
                        BinaryOp::Compare(op),
                        self.expression(l)?,
                        self.expression(r)?,
                    ),
                    (Implementation::Convert, [input])
                        if matches!(return_type.builtin(), Some(Oid::REGNAMESPACE | Oid::REGPROC))
                            && input
                                .sql_type()
                                .and_then(|ty| ty.builtin())
                                .is_none_or(|ty| ty.category() == "S") =>
                    {
                        PhysicalExprKind::SessionCall {
                            function: sql_types::postgres::routines::SessionFunction::ObjectId(
                                return_type.builtin().unwrap(),
                            ),
                            arguments: vec![self.expression(input)?],
                        }
                    }
                    (Implementation::Convert, [input])
                        if return_type.builtin() == Some(Oid::TEXT)
                            && matches!(
                                input.sql_type().and_then(|ty| ty.builtin()),
                                Some(Oid::REGNAMESPACE | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGTYPE)
                            ) =>
                    {
                        PhysicalExprKind::SessionCall {
                            function: sql_types::postgres::routines::SessionFunction::ObjectName(
                                input.sql_type().unwrap().builtin().unwrap(),
                            ),
                            arguments: vec![self.expression(input)?],
                        }
                    }
                    (function, [input]) => PhysicalExprKind::Unary {
                        input: self.expression(input)?,
                        function: match (function, input) {
                            (Implementation::ColumnSize, Expr::Column(_) | Expr::OuterColumn { .. }) =>
                                Implementation::StoredColumnSize,
                            _ => function,
                        },
                        source: input.sql_type().map_or(Oid::UNKNOWN, |ty| ty.oid()),
                        result: return_type.clone(),
                    },
                    _ => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Arithmetic(operation) if result_type.is_signed_integer() => {
                let operator = match operation.operator {
                    ArithmeticOperator::Add => BinaryOp::AddSigned,
                    ArithmeticOperator::Subtract => BinaryOp::SubSigned,
                    ArithmeticOperator::Multiply => BinaryOp::MulSigned,
                    ArithmeticOperator::Divide => BinaryOp::DivSigned(DivisionByZero::Error),
                    ArithmeticOperator::IntegerDivide => BinaryOp::DivSigned(DivisionByZero::Statement),
                    ArithmeticOperator::Modulo => BinaryOp::ModSigned(DivisionByZero::Error),
                };
                let left = self.expression(&operation.left)?;
                let right = self.expression(&operation.right)?;
                PhysicalExprKind::Binary(operator, left, right)
            }
            Expr::Negate(operand) => match operand.as_ref() {
                Expr::UnsignedInteger { value, .. } if *value == i64::MIN.unsigned_abs() => {
                    PhysicalExprKind::Constant(ScalarValue::bigint(i64::MIN))
                }
                Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(
                    ScalarValue::decimal(Decimal::from_integer(-i128::from(*value)))
                        .map_err(scalar::Error::from)?,
                ),
                Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                    decimal_literal(literal, true)?
                }
                _ => {
                    let zero = PhysicalExpr::constant(ScalarValue::bigint(0), Oid::INT8.sql_type());
                    let operand = self.expression(operand)?;
                    PhysicalExprKind::Binary(BinaryOp::SubSigned, zero, operand)
                }
            },
            Expr::Numeric { function: NumericFunction::Abs, operands, .. } => {
                let [input] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Absolute {
                    input: self.expression(input)?,
                    result: numeric_function_result(expression)?,
                }
            }
            Expr::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Round {
                    input: self.expression(input)?,
                    places,
                    result: numeric_function_result(expression)?,
                }
            }
            Expr::Collate { value, .. } => {
                let input = self.expression(value)?;
                let target = resolved_type(expression)?;
                let collation = target.text_collation().ok_or(LoweringError::Unsupported)?;
                if value.try_return_type().and_then(SqlType::text_collation)
                    .is_some_and(|source| source.charset() != collation.charset()) {
                    return Err(LoweringError::Unsupported);
                }
                PhysicalExprKind::Collate { input, target }
            }
            Expr::ConvertCharset { value, return_type } => PhysicalExprKind::ConvertCharset {
                input: self.expression(value)?,
                target: return_type.text_collation().ok_or(LoweringError::Unsupported)?,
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
                        return Err(LoweringError::Unsupported);
                    }
                    let input = self.expression(subject)?;
                    let comparisons = arms.iter().zip(&case.comparisons)
                        .map(|((condition, _), &operator)| prepare_subject_comparison(
                            operator, ComparisonType::Value, &input, condition,
                        )).collect::<Result<_, _>>()?;
                    Some(scalar::CaseSelector { input, comparisons })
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
            _ => return Err(LoweringError::Unsupported),
        };
        Self::build(node, result_type)
    }

    pub(crate) fn first_integer(
        &mut self,
        predicates: &[Predicate],
        target: &Expr,
        width: usize,
    ) -> Option<executor::plan::ProbeKind> {
        use sql_types::postgres::routines::Volatility;
        let [Predicate::Compare { operator, left, right, .. }] = predicates else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(scalar::Comparison::Eq) { return None; }
        if ![left, right, target].iter().all(|expr| {
            matches!(expr.sql_type().and_then(|t| t.builtin()), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        }) {
            return None;
        }
        let (key, column) = if left.references_outer() { (left, right) } else { (right, left) };
        if !key.references_outer() || key.exceeds_volatility(Volatility::Immutable) {
            return None;
        }
        let local = |slot: scalar::InputSlot| slot.0.checked_sub(width).map(scalar::InputSlot);
        let inner = local(self.expression(column).ok()?.input_slot()?)?;
        let output = local(self.expression(target).ok()?.input_slot()?)?;
        let key = self.expression(key).ok()?;
        let mut outside = true;
        key.visit_inputs(&mut |slot| outside &= slot.0 < width);
        outside.then_some(executor::plan::ProbeKind::FirstInteger { key, inner, output })
    }

    pub(crate) fn integer_correlation(
        &self,
        predicates: &[Predicate],
        width: usize,
    ) -> Option<(scalar::InputSlot, scalar::InputSlot)> {
        let [Predicate::Compare { operator, left, right, .. }] = predicates else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(scalar::Comparison::Eq) { return None; }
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
        (outer.0 < width && inner.0 >= width).then(|| (outer, scalar::InputSlot(inner.0 - width)))
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<Arc<PhysicalExpr>, LoweringError> {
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
                    .or_else(|| members.first()).ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::In {
                    operator: prepare_comparison(*operator, *comparison_type, &input, member)?,
                    input, members, all: *negated,
                }
            }
            Predicate::NullTest { operand, negated } => {
                let input = self.expression(operand)?;
                if *negated {
                    PhysicalExprKind::IsNotNull(input)
                } else {
                    PhysicalExprKind::IsNull(input)
                }
            }
            Predicate::Logical { operator, operands } => {
                let inputs = operands
                    .iter()
                    .map(|operand| self.expression(operand))
                    .collect::<Result<_, _>>()?;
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
            Predicate::Like { operands: [value, pattern, escape], insensitive } => {
                let pattern = self.expression(pattern)?;
                let escape = self.expression(escape)?;
                PhysicalExprKind::Regex {
                    input: self.expression(value)?,
                    pattern: Self::build(
                        PhysicalExprKind::Binary(BinaryOp::LikePattern, pattern, escape),
                        Oid::TEXT.sql_type(),
                    )?,
                    insensitive: *insensitive,
                    negate: false,
                    mode: scalar::PatternMode::Single,
                    cache: Default::default(),
                }
            }
            Predicate::Not(expression) => PhysicalExprKind::Not(self.expression(expression)?),
            Predicate::Truth(expression) => PhysicalExprKind::Truth(self.expression(expression)?),
            _ => return Err(LoweringError::Unsupported),
        };
        Self::build(node, Oid::BOOL.sql_type())
    }

    pub fn assignment(
        &mut self,
        expression: &Expr,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(expression)?;
        self.assign_input(input, target)
    }

    pub(crate) fn constant_assignment(
        &mut self,
        value: ScalarValue,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = PhysicalExpr::constant(value, target.clone());
        self.assign_input(input, target)
    }

    fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        super::check_declaration(&target)?;
        let target = target.base_type().clone();
        if target.is_composite() || target.record_element().is_some() || target.is_named_enum() || target.is_blob() {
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
            .ok_or(LoweringError::Unsupported)?;
        Self::build(assignment, target)
    }
}

fn prepare(
    procedure: query::ProcedureRef, argument_types: Box<[SqlType]>, return_type: SqlType, input_collation: Option<Oid>,
) -> Result<Arc<FunctionInfo>, LoweringError> {
    let description = CallDescription {
        function_oid: procedure.oid,
        operator_oid: procedure.operator,
        argument_types,
        return_type,
        input_collation,
        null_behavior: procedure.null_behavior,
    };
    FunctionManager::prepare(description).map(Arc::new).map_err(|_| LoweringError::Unsupported)
}

fn prepare_subject_comparison(
    bound: query::SubjectComparison,
    comparison: ComparisonType,
    left: &PhysicalExpr,
    right: &PhysicalExpr,
) -> Result<scalar::PreparedSubjectComparison, LoweringError> {
    let Some(cast) = bound.cast else {
        return prepare_comparison(bound.operator, comparison, left, right).map(Into::into);
    };
    let source = left.result_type();
    let mut target = cast.target.sql_type();
    let collation = source.collation_oid();
    if collation != Oid::INVALID && target.collation_oid() != Oid::INVALID {
        target = target.with_collation_oid(collation).ok_or(LoweringError::Unsupported)?;
    }
    let function = if cast.function == Oid::INVALID {
        None
    } else {
        let signature = routine(cast.function).ok_or(LoweringError::Unsupported)?;
        Some(prepare(
            signature.into(), Box::new([source.clone()]), target.clone(),
            (collation != Oid::INVALID).then_some(collation),
        )?)
    };
    let comparison = prepare_comparison_types(bound.operator, comparison, &target, right.result_type())?;
    Ok(scalar::PreparedSubjectComparison {
        comparison,
        cast: Some(Arc::new(scalar::SubjectCast { target, function })),
    })
}

fn prepare_comparison(
    operator: query::ComparisonOperator, comparison: ComparisonType, left: &PhysicalExpr, right: &PhysicalExpr,
) -> Result<PreparedComparison, LoweringError> {
    prepare_comparison_types(operator, comparison, left.result_type(), right.result_type())
}

fn prepare_comparison_types(
    operator: query::ComparisonOperator, comparison: ComparisonType, left: &SqlType, right: &SqlType,
) -> Result<PreparedComparison, LoweringError> {
    match operator {
        query::ComparisonOperator::Catalog(procedure) => {
            let mut types = [left.clone(), right.clone()];
            for (index, argument) in types.iter_mut().enumerate() {
                if *argument == SqlType::NULL {
                    *argument = routine(procedure.oid).and_then(|signature| signature.args.get(index))
                        .ok_or(LoweringError::Unsupported)?.sql_type();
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

fn resolved_type(expression: &Expr) -> Result<SqlType, LoweringError> {
    expression
        .try_return_type()
        .cloned()
        .ok_or(LoweringError::Unsupported)
}

#[test]
fn postgres_concat_uses_type_output_and_stays_distinct_from_textcat() {
    scalar::with_test_context(|context| {
        use charset::TextCollation;
        use sql_types::postgres::{builtins::procedure, routines::routine};
        use executor::plan::{Projection, ProjectionItem};

        let compile = |oid, types: &[Oid]| {
            let operands = types.iter().enumerate().map(|(index, ty)| {
                Expr::Parameter(BoundParameter::Prepare { index, sql_type: Some(ty.sql_type()) })
            }).collect();
            Lowering::new(&[]).expression(&Expr::Call {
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
        let Projection::Expressions { items, memo_slots } = super::share_projection(calls.into(), &columns).unwrap()
        else { panic!("expected expression projection") };
        let expressions = items.into_iter().map(|item| match item {
            ProjectionItem::Compute { expr, .. } => expr,
            _ => panic!("expected computed call"),
        }).collect::<Vec<_>>();
        for (value, expected) in [(text("A"), text("A")), (ScalarValue::NULL, text(""))] {
            let results = PhysicalExpr::evaluate_projection(
                &expressions, memo_slots, |_, _| unreachable!(), &[value, ScalarValue::NULL], context,
            ).unwrap();
            assert_eq!(results, [ScalarValue::NULL, expected.clone(), ScalarValue::NULL, expected]);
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
        Lowering::new(&[]).expression(&Expr::Call {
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
    scalar::with_test_context(|context| {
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

    scalar::with_test_context(|context| {
        for oid in [Oid::VARCHAR, Oid::BPCHAR] {
            let cast = *CASTS.iter().find(|cast| cast.source == oid && cast.target == oid).unwrap();
            let coerce = |value: &str, assignment| {
                let expr = Expr::Call {
                    sql: None,
                    function: query::Function::CatalogCast { cast, assignment },
                    operands: Box::new([Expr::Parameter(BoundParameter::Prepare {
                        index: 0, sql_type: Some(oid.sql_type()),
                    })]),
                    return_type: oid.declared(1).unwrap(),
                    nullable: false,
                };
                let value = ScalarValue::from_bytes(&oid.sql_type(), value.as_bytes()).unwrap();
                Lowering::new(&[]).expression(&expr).unwrap().evaluate_without_row(&[value], context)
            };
            let expected = ScalarValue::from_bytes(&oid.sql_type(), "海".as_bytes()).unwrap();
            assert_eq!(coerce("海星", true), Err(scalar::Error::StringTooLong));
            assert_eq!(coerce("海 ", true), Ok(expected.clone()));
            assert_eq!(coerce("海星", false), Ok(expected));
        }
    });
}

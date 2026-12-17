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
use sql_types::{IntegerWidth, Oid, SqlType};

use query::{
    ArithmeticOperator, BoundParameter, ColumnRef, ComparisonType, ConcatSyntax, Expr, Literal, LiteralForm,
    LogicalOperator, NumericFunction, Predicate, StringEditFunction, StringLengthKind,
};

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
}

pub(crate) struct Lowering<'a> {
    grouped: Option<GroupProjection>,
    inputs: Vec<&'a [u64]>,
    outer_count: usize,
    scalar_count: usize,
    parameter_types: BTreeMap<usize, sql_types::SqlType>,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self { inputs, grouped: None, outer_count: 0, scalar_count: 0, parameter_types: BTreeMap::new() }
    }

    pub(crate) fn correlated(inputs: Vec<&'a [u64]>, outer_count: usize) -> Self {
        let mut lower = Self::join(inputs);
        lower.outer_count = outer_count;
        lower
    }

    pub(crate) fn with_scalars(mut self, count: usize) -> Self {
        self.scalar_count = count;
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
        self.outer_count = 1;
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
                    && *operator == scalar::Comparison::Eq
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
                    PhysicalExprKind::Binary(BinaryOp::Compare(*operator), left, right),
                    Oid::BOOL.sql_type(),
                )?;
                SubqueryTest::Quantified { comparison, any: *any, membership }
            }
        };
        self.inputs.pop();
        self.outer_count = 0;
        Ok((predicates, test))
    }

    pub fn parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    fn build(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        Ok(PhysicalExpr::try_new(kind, result_type)?)
    }

    /// Lower scalar operations above the aggregate, replacing each group
    /// key or aggregate call by a reference to the corresponding output.
    pub(super) fn group_projection(
        &mut self,
        keys: Vec<Expr>,
        targets: &[&Expr],
    ) -> Result<(Vec<Expr>, Vec<Arc<PhysicalExpr>>), LoweringError> {
        self.grouped = Some(GroupProjection { keys, inputs: Vec::new() });
        let expressions = targets.iter().map(|t| self.expression(t)).collect::<Result<_, _>>()?;
        let group = self.grouped.take().ok_or(LoweringError::Unsupported)?;
        Ok((group.inputs, expressions))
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
            if matches!(expression, Expr::Column(_)) {
                return Err(LoweringError::Unsupported);
            }
        }
        let node = match expression {
            Expr::StatementTimestamp { utc, precision, .. } => {
                PhysicalExprKind::StatementTimestamp { utc: *utc, precision: *precision }
            }
            Expr::Null => PhysicalExprKind::Constant(ScalarValue::NULL),
            Expr::Parameter(BoundParameter::Prepare { index, sql_type }) => {
                if let Some(declaration) = sql_type {
                    self.parameter_types.insert(*index, declaration.clone());
                }
                PhysicalExprKind::Parameter { slot: *index }
            }
            Expr::Parameter(BoundParameter::Value { index, .. }) => {
                PhysicalExprKind::Parameter { slot: *index }
            }
            Expr::Boolean(value) => PhysicalExprKind::Constant(ScalarValue::boolean(*value)),
            Expr::SignedInteger { value, .. } => {
                let width = result_type.integer_width().ok_or(LoweringError::Unsupported)?;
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
            Expr::Literal(literal) if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) => {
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
                decimal_literal(literal, false)?
            }
            Expr::Subquery { index, width: 1, .. } if *index < self.scalar_count => PhysicalExprKind::Input(
                scalar::InputSlot(self.inputs.iter().map(|v| v.len()).sum::<usize>() + index),
            ),
            Expr::Call { function: query::Function::Sql { .. }, sql: Some(def), operands, .. } => {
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
            | Expr::OuterColumn { levels: 1, value: ColumnRef::Column(column) } => {
                let outer = matches!(expression, Expr::OuterColumn { .. });
                if outer && self.outer_count == 0 {
                    return Err(LoweringError::Unsupported);
                }
                let relation = column.relation.0 + if outer { 0 } else { self.outer_count };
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
                use sql_types::postgres::routines::Implementation;
                let [input, pattern] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let Some(Implementation::Regex { insensitive, negate }) =
                    query::Function::Procedure(*procedure).implementation()
                else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Regex {
                    input: self.expression(input)?,
                    pattern: self.expression(pattern)?,
                    insensitive,
                    negate,
                    mode: if *all { scalar::PatternMode::All } else { scalar::PatternMode::Any },
                    cache: Default::default(),
                }
            }
            Expr::Call {
                function: function @ (query::Function::ArrayElement | query::Function::ArrayMember),
                operands,
                ..
            } => {
                let [array, key] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let ty = array.sql_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                let op = if matches!(function, query::Function::ArrayMember) {
                    BinaryOp::ArrayMember(ty)
                } else {
                    BinaryOp::ArrayElement(ty)
                };
                PhysicalExprKind::Binary(op, self.expression(array)?, self.expression(key)?)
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
            Expr::Call { function, operands, return_type, .. } => {
                use sql_types::postgres::routines::Implementation;
                match (function.implementation().ok_or(LoweringError::Unsupported)?, operands.as_ref()) {
                    (Implementation::Random, []) => PhysicalExprKind::Random,
                    (Implementation::Random, [min, max]) => PhysicalExprKind::Binary(
                        BinaryOp::RandomInteger,
                        self.expression(min)?,
                        self.expression(max)?,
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
                    (Implementation::ArrayRemove, [array, element]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayRemove(return_type.builtin().ok_or(LoweringError::Unsupported)?),
                        self.expression(array)?,
                        self.expression(element)?,
                    ),
                    (Implementation::ArrayConcat, [a, b]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayConcat(return_type.builtin().ok_or(LoweringError::Unsupported)?),
                        self.expression(a)?,
                        self.expression(b)?,
                    ),
                    (Implementation::Session(function), arguments) => PhysicalExprKind::SessionCall {
                        function: match function {
                            sql_types::postgres::routines::SessionFunction::ToJson(_) => {
                                sql_types::postgres::routines::SessionFunction::ToJson(
                                    arguments[0].sql_type().map(|t| t.base_type().oid()),
                                )
                            }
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
                        arguments: arguments.iter().enumerate().map(|(index, arg)| {
                            if function.variadic_start().is_some_and(|start| index >= start) {
                                self.variadic_output(arg)
                            } else {
                                self.expression(arg)
                            }
                        }).collect::<Result<_, _>>()?,
                    },
                    (Implementation::BitAnd, [left, right]) => PhysicalExprKind::Binary(
                        BinaryOp::BitAndSigned, self.expression(left)?, self.expression(right)?,
                    ),
                    (Implementation::BitOr, [left, right]) => PhysicalExprKind::Binary(
                        BinaryOp::BitOrSigned, self.expression(left)?, self.expression(right)?,
                    ),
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
                        if matches!(return_type.builtin(), Some(Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC))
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
                                Some(Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGTYPE)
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
                        function,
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
                if value
                    .try_return_type()
                    .and_then(SqlType::text_collation)
                    .is_some_and(|source| source.charset() != collation.charset())
                {
                    return Err(LoweringError::Unsupported);
                }
                PhysicalExprKind::Collate { input, target }
            }
            Expr::StringEdit {
                function: function @ (StringEditFunction::Charset | StringEditFunction::CollationName),
                operands,
                ..
            } => {
                let [arg] = operands.as_ref() else {
                    return Err(LoweringError::Unsupported);
                };
                let collation = arg.try_return_type().and_then(SqlType::text_collation);
                let name = match (collation, *function) {
                    (None, StringEditFunction::Charset) => None,
                    (None, _) => Some("binary"),
                    (Some(rule), StringEditFunction::Charset) => Some(rule.charset().sql_name()),
                    (Some(rule), _) => Some(rule.sql_name()),
                };
                let text_type = string_type(expression)?.0.ok_or(LoweringError::Unsupported)?;
                let label = name
                    .map(|name| ScalarValue::text(Arc::from(name.as_bytes()), text_type))
                    .transpose()
                    .map_err(|_| LoweringError::Unsupported)?
                    .unwrap_or(ScalarValue::NULL);
                PhysicalExprKind::CollationLabel { input: self.expression(arg)?, label }
            }
            Expr::StringEdit { function: StringEditFunction::ConvertCharset, operands, .. } => {
                let [input, _] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let input = self.expression(input)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ConvertCharset { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            Expr::StringEdit { function: StringEditFunction::Replace, operands, .. } => {
                PhysicalExprKind::SessionCall {
                    function: sql_types::postgres::routines::SessionFunction::Replace,
                    arguments: operands.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?,
                }
            }
            Expr::StringEdit { function: StringEditFunction::Substring, operands, .. } => {
                let (input, position, length) = match operands.as_ref() {
                    [input, position] => (input, position, None),
                    [input, position, length] => (input, position, Some(self.integer_operand(length)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                let (text_type, _) = string_type(expression)?;
                PhysicalExprKind::Substring {
                    standard: false,
                    input: self.string_operand(input, text_type)?,
                    position: self.integer_operand(position)?,
                    length,
                    text_type,
                }
            }
            Expr::Concat { syntax: ConcatSyntax::Function(_), operands, .. } => {
                let (text_type, max_bytes) = string_type(expression)?;
                let inputs = operands
                    .iter()
                    .map(|input| self.string_operand(input, text_type))
                    .collect::<Result<_, _>>()?;
                PhysicalExprKind::Concat { inputs, text_type, max_bytes }
            }
            Expr::Coalesce { operands, .. } => PhysicalExprKind::FirstNonNull {
                inputs: operands.iter().map(|v| self.expression(v)).collect::<Result<_, _>>()?,
                text_type: None,
            },
            Expr::Case(case) => {
                let selector = case
                    .operand
                    .as_ref()
                    .map(|operand| {
                        self.expression(operand).map(|input| scalar::CaseSelector {
                            input,
                            collation: case.comparison_type.collation(),
                        })
                    })
                    .transpose()?;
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
                PhysicalExprKind::Case { selector, arms, otherwise, text_type: None }
            }
            Expr::StringLength { kind, operands, .. } => {
                let [operand] = operands.as_ref() else {
                    return Err(LoweringError::Unsupported);
                };
                match kind {
                    StringLengthKind::Bytes => PhysicalExprKind::ByteLength(self.expression(operand)?),
                    StringLengthKind::Characters => {
                        PhysicalExprKind::CharacterLength(self.expression(operand)?)
                    }
                    StringLengthKind::Bits => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(LoweringError::Unsupported),
        };
        // The evaluator shares a signed i64 implementation. Check a narrower
        // result here, before another expression can consume the wide value.
        if matches!(
            expression,
            Expr::Arithmetic(_) | Expr::Negate(_) | Expr::Numeric { function: NumericFunction::Abs, .. }
        ) || matches!(expression, Expr::Call { function, .. }
                if matches!(function.implementation(), Some(::sql_types::postgres::routines::Implementation::Arithmetic(_))))
        {
            if let Some(target @ (IntegerWidth::I16 | IntegerWidth::I32)) = result_type.integer_width() {
                let input = Self::build(node, Oid::INT8.sql_type())?;
                return Self::build(
                    PhysicalExprKind::CastInteger { input, target, overflow: OverflowPolicy::Error },
                    result_type,
                );
            }
        }
        Self::build(node, result_type)
    }

    fn variadic_output(&mut self, argument: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        use sql_types::postgres::routines::{Implementation, SessionFunction};
        let source = argument.sql_type().and_then(|ty| ty.base_type().builtin())
            .ok_or(LoweringError::Unsupported)?;
        let input = self.expression(argument)?;
        let result = Oid::TEXT.sql_type();
        let node = match source {
            Oid::TEXT => return Ok(input),
            Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC | Oid::REGPROCEDURE
            | Oid::REGOPERATOR | Oid::REGTYPE => PhysicalExprKind::SessionCall {
                function: SessionFunction::ObjectName(source),
                arguments: vec![input],
            },
            _ => PhysicalExprKind::Unary {
                input,
                source,
                function: if source == Oid::BOOL { Implementation::BooleanOutput } else { Implementation::Convert },
                result: result.clone(),
            },
        };
        Self::build(node, result)
    }

    fn integer_operand(&mut self, operand: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        self.assignment(operand, Oid::INT8.sql_type())
    }

    fn string_operand(
        &mut self,
        operand: &Expr,
        target: Option<TextCollation>,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(operand)?;
        match target {
            Some(target) => Self::build(PhysicalExprKind::ToText { input, target }, Oid::TEXT.sql_type()),
            None => Self::build(PhysicalExprKind::ToBinary(input), Oid::BYTEA.sql_type()),
        }
    }

    pub(crate) fn first_integer(
        &mut self,
        predicates: &[Predicate],
        target: &Expr,
        width: usize,
    ) -> Option<executor::plan::ProbeKind> {
        use sql_types::postgres::routines::Volatility;
        let [Predicate::Compare { operator: scalar::Comparison::Eq, left, right, .. }] = predicates else {
            return None;
        };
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
        let [Predicate::Compare { operator: scalar::Comparison::Eq, left, right, .. }] = predicates else {
            return None;
        };
        if ![left, right].iter().all(|expr| {
            matches!(expr.sql_type().and_then(|t| t.builtin()), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        }) {
            return None;
        }
        let mut check = Self::correlated(self.inputs.clone(), self.outer_count);
        let l = check.expression(left).ok()?.input_slot()?;
        let r = check.expression(right).ok()?.input_slot()?;
        let (outer, inner) = if l.0 < width { (l, r) } else { (r, l) };
        (outer.0 < width && inner.0 >= width).then(|| (outer, scalar::InputSlot(inner.0 - width)))
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let compare = |op, ty| match ty {
            ComparisonType::Value => BinaryOp::Compare(op),
            ComparisonType::Text(collation) => BinaryOp::CompareText(op, collation),
        };
        let node = match predicate {
            Predicate::Compare { operator, comparison_type, left, right } => PhysicalExprKind::Binary(
                compare(*operator, *comparison_type),
                self.expression(left)?,
                self.expression(right)?,
            ),
            // PostgreSQL evaluates BETWEEN as two comparisons joined by AND.
            // Share the plan node, not the value of a volatile subject.
            Predicate::Between { subject, lower, upper, comparison_types, operators, negated } => {
                let subject = self.expression(subject)?;
                let lower = self.expression(lower)?;
                let upper = self.expression(upper)?;
                let bounds = PhysicalExprKind::And(vec![
                    Self::build(
                        PhysicalExprKind::Binary(
                            compare(operators[0], comparison_types[0]),
                            subject.clone(),
                            lower,
                        ),
                        Oid::BOOL.sql_type(),
                    )?,
                    Self::build(
                        PhysicalExprKind::Binary(compare(operators[1], comparison_types[1]), subject, upper),
                        Oid::BOOL.sql_type(),
                    )?,
                ]);
                if *negated {
                    PhysicalExprKind::Not(Self::build(bounds, Oid::BOOL.sql_type())?)
                } else {
                    bounds
                }
            }
            Predicate::Membership { subject, values, comparison_type, operator, negated } => {
                PhysicalExprKind::In {
                    operator: *operator,
                    input: self.expression(subject)?,
                    members: values.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?,
                    collation: comparison_type.collation(),
                    all: *negated,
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
                let inputs =
                    operands.iter().map(|operand| self.expression(operand)).collect::<Result<_, _>>()?;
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
            Predicate::Like([value, pattern, escape]) => {
                let pattern = self.expression(pattern)?;
                let escape = self.expression(escape)?;
                PhysicalExprKind::Regex {
                    input: self.expression(value)?,
                    pattern: Self::build(
                        PhysicalExprKind::Binary(BinaryOp::LikePattern, pattern, escape),
                        Oid::TEXT.sql_type(),
                    )?,
                    insensitive: false,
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

    fn assign_input(
        &mut self,
        mut input: Arc<PhysicalExpr>,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        super::check_declaration(&target)?;
        let target = target.base_type().clone();
        if target.is_composite() || target.record_element().is_some() || target.is_named_enum() || target.is_blob() {
            return Self::build(PhysicalExprKind::AssignSqlValue { input, target: target.clone() }, target);
        }
        if target.is_varbinary() {
            input = Self::build(PhysicalExprKind::ToBinary(input), Oid::BYTEA.sql_type())?;
        }
        if target.is_integer() || target.is_varchar() || target.is_char() || target.is_varbinary() {
            return Self::build(PhysicalExprKind::AssignSqlValue { input, target: target.clone() }, target);
        }
        let assignment = PhysicalExprKind::assignment(input, &target, OverflowPolicy::Error)
            .ok_or(LoweringError::Unsupported)?;
        Self::build(assignment, target)
    }
}

fn arithmetic(op: ::sql_types::postgres::routines::Arithmetic, ty: Oid) -> Result<BinaryOp, LoweringError> {
    use ::sql_types::postgres::routines::Arithmetic::*;
    use scalar::FloatingOperation;
    Ok(match ty {
        Oid::INT2 | Oid::INT4 | Oid::INT8 => match op {
            Add => BinaryOp::AddSigned,
            Subtract => BinaryOp::SubSigned,
            Multiply => BinaryOp::MulSigned,
            Divide => BinaryOp::DivSigned(DivisionByZero::Error),
            Modulo => BinaryOp::ModSigned(DivisionByZero::Error),
        },
        Oid::FLOAT4 | Oid::FLOAT8 => BinaryOp::Floating(
            match op {
                Add => FloatingOperation::Add,
                Subtract => FloatingOperation::Sub,
                Multiply => FloatingOperation::Mul,
                Divide => FloatingOperation::Div,
                Modulo => return Err(LoweringError::Unsupported),
            },
            DivisionByZero::Error,
        ),
        Oid::NUMERIC => BinaryOp::Numeric(op),
        _ => return Err(LoweringError::Unsupported),
    })
}

// ABS and ROUND use exact arithmetic for these expression forms.
fn numeric_function_result(expression: &Expr) -> Result<SqlType, LoweringError> {
    let result = resolved_type(expression)?;
    if result.is_integer() || result.decimal_parts().is_some() || result == SqlType::NULL {
        Ok(result)
    } else {
        Err(LoweringError::Unsupported)
    }
}

fn resolved_type(expression: &Expr) -> Result<SqlType, LoweringError> {
    expression.try_return_type().cloned().ok_or(LoweringError::Unsupported)
}

fn string_type(expression: &Expr) -> Result<(Option<TextCollation>, usize), LoweringError> {
    match resolved_type(expression)? {
        t if t.max_chars().is_some() || t.binary_width().is_some() => {
            let bytes = t.max_bytes().ok_or(LoweringError::Unsupported)?;
            Ok((t.text_collation(), bytes as usize))
        }
        _ => Err(LoweringError::Unsupported),
    }
}

fn decimal_literal(literal: &Literal, negative: bool) -> Result<PhysicalExprKind, LoweringError> {
    let decimal_type = &literal.return_type;
    let signed;
    let bytes = if negative {
        signed = [b"-".as_slice(), literal.bytes.as_ref()].concat();
        &signed
    } else {
        literal.bytes.as_ref()
    };
    let value = Decimal::parse_literal(bytes, decimal_type).map_err(scalar::Error::Decimal)?;
    Ok(PhysicalExprKind::Constant(
        ScalarValue::decimal_with_type(decimal_type, value).map_err(scalar::Error::from)?,
    ))
}

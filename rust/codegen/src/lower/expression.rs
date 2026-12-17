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

use query::{
    BoundParameter, ColumnRef, ComparisonType, Expr, LiteralForm, LogicalOperator, Predicate,
    RelationIndex,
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

pub(crate) struct Lowering<'a> {
    inputs: Vec<&'a [u64]>,
    inner_scope: bool,
    inline_width: Option<usize>,
    parameter_types: BTreeMap<usize, SqlType>,
    next_site: usize,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self {
            inputs,
            inner_scope: false,
            inline_width: None,
            parameter_types: BTreeMap::new(),
            next_site: 0,
        }
    }

    pub(crate) fn inline(width: usize) -> Self {
        Self { inline_width: Some(width), ..Self::new(&[]) }
    }

    pub(crate) fn subquery(
        &mut self, columns: &'a [u64], predicates: &[Predicate], test: &optimizer::SubqueryTest,
    ) -> Result<(Vec<Arc<PhysicalExpr>>, executor::plan::SubqueryTest), LoweringError> {
        use executor::plan::SubqueryTest;
        let left = match test {
            optimizer::SubqueryTest::Quantified { left, .. } => Some(self.expression(left)?),
            _ => None,
        };
        self.inputs.push(columns);
        self.inner_scope = true;
        let predicates = predicates.iter().map(|p| self.predicate(p)).collect::<Result<_, _>>()?;
        let test = match test {
            optimizer::SubqueryTest::Exists { negated } => SubqueryTest::Exists { negated: *negated },
            optimizer::SubqueryTest::Quantified { operator, right, any, .. } => {
                let right = self.expression(right)?;
                let node = self.compare(*operator, ComparisonType::Value, left.ok_or(LoweringError::Unsupported)?, right)?;
                let comparison = Self::build(node, Oid::BOOL.sql_type())?;
                SubqueryTest::Quantified { comparison, any: *any }
            }
        };
        self.inputs.pop();
        self.inner_scope = false;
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
            (NullIf(operator), [left, right]) => {
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let comparison = prepare_comparison(operator, ComparisonType::Value, &left, &right)?;
                return Ok(PhysicalExprKind::NullIf(comparison, left, right));
            }
            (CatalogCast(cast), [value]) if cast.function != Oid::INVALID => {
                let signature = routine(cast.function).ok_or(LoweringError::Unsupported)?;
                let mut arguments = vec![self.expression(value)?];
                // pg_cast support functions may take a destination typmod
                // and an explicit-cast flag in addition to the source.
                match signature.args {
                    [_] => {}
                    [_, Oid::INT4] | [_, Oid::INT4, Oid::BOOL] => {
                        arguments.push(PhysicalExpr::constant(ScalarValue::integer(result.typmod()), Oid::INT4.sql_type()));
                        if signature.args.len() == 3 {
                            arguments.push(PhysicalExpr::constant(ScalarValue::boolean(true), Oid::BOOL.sql_type()));
                        }
                    }
                    _ => return Err(LoweringError::Unsupported),
                }
                let types = arguments.iter().map(|value| value.result_type().clone()).collect();
                (signature.into(), arguments.into_boxed_slice(), types)
            }
            (Cast | CatalogCast(_), [value]) => return Ok(PhysicalExprKind::Convert { input: self.expression(value)? }),
            _ => return Err(LoweringError::Unsupported),
        };
        let function = prepare(procedure, types, result.clone(), query::input_collation(operands))?;
        Ok(self.call(function, procedure.volatility, arguments))
    }

    pub fn expression(
        &mut self,
        expression: &Expr,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let result_type = match expression.try_return_type() {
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
        let node = match expression {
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
            Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                let ty = &literal.return_type;
                let value = Decimal::parse_literal(&literal.bytes, ty).map_err(scalar::Error::Decimal)?;
                PhysicalExprKind::Constant(
                    ScalarValue::decimal_with_type(ty, value).map_err(scalar::Error::from)?,
                )
            }
            Expr::InsertSelectColumn { index, inserted_value: false, .. }
                if self.inline_width.is_some_and(|width| *index < width) =>
                PhysicalExprKind::Input(scalar::InputSlot(*index)),
            Expr::Column(ColumnRef::Column(query::Var {
                relation: RelationIndex(0), identity: query::ColumnIdentity::Output(query::OutputOrdinal(index)), ..
            })) if self.inline_width.is_some_and(|width| *index < width) => PhysicalExprKind::Input(scalar::InputSlot(*index)),
            Expr::Column(ColumnRef::Column(column))
            | Expr::OuterColumn { levels: 1, value: ColumnRef::Column(column) } => {
                let outer = matches!(expression, Expr::OuterColumn { .. });
                if outer && !self.inner_scope { return Err(LoweringError::Unsupported); }
                let relation = column.relation.0 + usize::from(self.inner_scope && !outer);
                let ids = self.inputs.get(relation).ok_or(LoweringError::Unsupported)?;
                let offset: usize = self.inputs[..relation].iter().map(|c| c.len()).sum();
                let column_id = column.catalog_id().ok_or(LoweringError::Unsupported)?;
                let index = ids
                    .iter()
                    .position(|&id| id == column_id.0)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(offset + index))
            }
            Expr::Call { function, operands, return_type, .. } => self.function(*function, operands, return_type)?,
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

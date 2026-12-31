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

//! Conditions evaluate only unresolved positions. Each comparison receives
//! the subject once, plus the member selected by that particular test.

use super::*;
use crate::{evaluate::text_result, IntegerMembership, SubjectCast};
use charset::TextCollation;
use sql_types::{postgres::Comparison, Oid};
use std::cmp::Ordering;

const BOOLEAN: SqlType = Oid::BOOL.sql_type();

impl<'a> ColumnEvaluation<'a> {
    fn compare(
        &self,
        rows: &RowSet,
        operator: &PreparedComparison,
        left: (&Vector, &SqlType),
        right: (&Vector, &SqlType),
    ) -> Result<Vector, Error> {
        let arguments = [left, right];
        match operator {
            PreparedComparison::UserComparison(procedure) => self.invoke(
                &BOOLEAN,
                rows,
                arguments,
                &SessionFunction::UserComparison {
                    procedure: *procedure,
                    operator: None,
                },
            ),
            PreparedComparison::Catalog(function) => {
                self.invoke(&BOOLEAN, rows, arguments, function.as_ref())
            }
            PreparedComparison::Native(operation, collation) => {
                let strings =
                    column_batch::has_raw_bytes(left.1) && column_batch::has_raw_bytes(right.1);
                self.collect(&BOOLEAN, rows, |position| {
                    let left_null = left.0.is_null(position)?;
                    let right_null = right.0.is_null(position)?;
                    if left_null || right_null {
                        return Ok(if *operation == Comparison::NullSafeEq {
                            ScalarValue::boolean(left_null && right_null)
                        } else {
                            ScalarValue::NULL
                        });
                    }
                    let order = if strings {
                        evaluate::compare_choice(
                            Self::byte_view(left.0, left.1, position)?,
                            Self::byte_view(right.0, right.1, position)?,
                            *collation,
                        )?
                    } else {
                        evaluate::native_order(
                            *collation,
                            &left.0.read(left.1, position)?,
                            &right.0.read(right.1, position)?,
                            left.1,
                            right.1,
                            self.at(position),
                        )?
                    };
                    Ok(ScalarValue::boolean(operation.test(order)))
                })
            }
        }
    }

    /// A simple CASE or BETWEEN can cast the subject differently at
    /// each test. Perform the cast before evaluating the right operand.
    fn subject<'t>(
        &self,
        rows: &RowSet,
        value: &Vector,
        source: &'t SqlType,
        cast: Option<&'t SubjectCast>,
    ) -> Result<(Vector, &'t SqlType), Error> {
        let Some(cast) = cast else {
            return Ok((value.clone(), source));
        };
        let converted = match &cast.function {
            Some(function) => {
                self.invoke(&cast.target, rows, [(value, source)], function.as_ref())?
            }
            None => self.collect(&cast.target, rows, |position| {
                Ok(sql_function::conversion::convert_value(
                    &self.at(position).functions,
                    value.read(source, position)?,
                    source,
                    &cast.target,
                )?)
            })?,
        };
        Ok((converted, &cast.target))
    }

    pub(super) fn native_compare(
        &self,
        operation: Comparison,
        collation: Option<TextCollation>,
        left: &'a PhysicalExpr,
        right: &'a PhysicalExpr,
        rows: &RowSet,
    ) -> Result<Vector, Error> {
        use PhysicalExprKind::Record;
        if let (Record { inputs: a, .. }, Record { inputs: b, .. }) = (left.kind(), right.kind()) {
            let anonymous = left.result_type().record_fields().is_some()
                && right.result_type().record_fields().is_some();
            let named = left.result_type().is_composite()
                && left.result_type() == right.result_type()
                && matches!(operation, Comparison::Eq | Comparison::Ne);
            if anonymous || named {
                // ROW comparison must not fetch a later field once the
                // answer is known. Named composites equate two NULL fields.
                let test = if named {
                    Comparison::NullSafeEq
                } else {
                    operation
                };
                return self.collect(&BOOLEAN, rows, |position| {
                    let active = RowSet::Range(position..position + 1);
                    let result = record::compare(test, a, b, |field| {
                        let declaration = field.result_type();
                        Ok((
                            self.operand(field, &active)?.read(declaration, position)?,
                            declaration,
                        ))
                    })?;
                    Ok(if named && operation == Comparison::Ne {
                        result.truth()?.negated().into()
                    } else {
                        result
                    })
                });
            }
        }
        let lhs = self.operand(left, rows)?;
        let selected = if operation == Comparison::NullSafeEq {
            rows.clone()
        } else {
            rows.filter(self.length(), &self.cache, |position| {
                Ok::<_, Error>(!lhs.is_null(position)?)
            })?
        };
        if selected.len(self.length()) == 0 {
            return Ok(Vector::Constant(ScalarValue::NULL));
        }
        let rhs = self.operand(right, &selected)?;
        self.compare(
            &selected,
            &PreparedComparison::Native(operation, collation),
            (&lhs, left.result_type()),
            (&rhs, right.result_type()),
        )
    }

    pub(super) fn null_if(
        &self,
        result: &SqlType,
        comparison: &PreparedComparison,
        left: &'a PhysicalExpr,
        right: &'a PhysicalExpr,
        rows: &RowSet,
    ) -> Result<Vector, Error> {
        // Both operands run. A non-strict operator must not see a NULL.
        let lhs = self.operand(left, rows)?;
        let rhs = self.operand(right, rows)?;
        let selected = rows.filter(self.length(), &self.cache, |position| {
            Ok::<_, Error>(!lhs.is_null(position)? && !rhs.is_null(position)?)
        })?;
        let equal = self.compare(
            &selected,
            comparison,
            (&lhs, left.result_type()),
            (&rhs, right.result_type()),
        )?;
        let is_equal = |position| -> Result<bool, Error> {
            Ok(equal.read(&BOOLEAN, position)?.truth()? == Truth::True)
        };
        if rows.len(self.length()) == 1 && left.result_type() == result {
            let position = rows.iter(self.length()).next().ok_or(Error::InvalidRow)?;
            return Ok(if is_equal(position)? {
                Vector::Constant(ScalarValue::NULL)
            } else {
                lhs
            });
        }
        self.write_rows(result, rows, |output, position| {
            if is_equal(position)? {
                output.append(&ScalarValue::NULL)?;
            } else if left.result_type() == result {
                output.append_from(&lhs, position)?;
            } else {
                output.append(&lhs.read(left.result_type(), position)?)?;
            }
            Ok(())
        })
    }

    /// UNKNOWN remains undecided until an OR finds TRUE or an AND finds FALSE.
    pub(super) fn compare_members(
        &self,
        rows: &RowSet,
        input: &'a PhysicalExpr,
        members: impl Iterator<
                Item = (
                    &'a Arc<PhysicalExpr>,
                    &'a PreparedComparison,
                    Option<&'a SubjectCast>,
                ),
            > + Clone,
        all: bool,
        strict_input: bool,
        evaluate_list: bool,
    ) -> Result<Vector, Error> {
        let length = self.length();
        let subject = self.operand(input, rows)?;
        // Scalar-array expressions construct the whole list before the
        // first comparison, even if the subject is NULL or matches early.
        let mut evaluated = if evaluate_list {
            let mut values = Vec::new();
            for (offset, (member, _, _)) in members.clone().enumerate() {
                self.context.check_iteration(offset)?;
                values.push(self.operand(member, rows)?);
            }
            Some(values.into_iter())
        } else {
            None
        };
        let mut result = vec![Truth::from(all); length];
        let mut pending = rows.clone();
        if strict_input {
            pending = pending.filter(length, &self.cache, |position| {
                let null = subject.is_null(position)?;
                if null {
                    result[position] = Truth::Unknown;
                }
                Ok::<_, Error>(!null)
            })?;
        }
        for (step, (member, operator, cast)) in members.enumerate() {
            if pending.len(length) == 0 {
                break;
            }
            self.context.check_iteration(step)?;
            let (converted, declaration) =
                self.subject(&pending, &subject, input.result_type(), cast)?;
            let column = match &mut evaluated {
                Some(values) => values.next().ok_or(Error::InvalidProgram)?,
                None => self.operand(member, &pending)?,
            };
            let matched = self.compare(
                &pending,
                operator,
                (&converted, declaration),
                (&column, member.result_type()),
            )?;
            pending = pending.filter(length, &self.cache, |position| {
                let current = matched.read(&BOOLEAN, position)?.truth()?;
                if current != Truth::from(all) {
                    result[position] = current;
                }
                Ok::<_, Error>(current != Truth::from(!all))
            })?;
        }
        self.collect(&BOOLEAN, rows, |position| Ok(result[position].into()))
    }

    pub(super) fn hashed_members(
        &self,
        rows: &RowSet,
        input: &'a PhysicalExpr,
        index: &IntegerMembership,
        operator: &PreparedComparison,
        members: &'a [Arc<PhysicalExpr>],
        all: bool,
    ) -> Result<Vector, Error> {
        let subject = self.operand(input, rows)?;
        let equality = PreparedComparison::UserComparison(index.equality);
        self.collect(&BOOLEAN, rows, |position| {
            let value = subject.read(input.result_type(), position)?;
            // Non-strict equality can match a NULL subject to any key.
            let candidates = if value.is_null() {
                if !matches!(operator, PreparedComparison::UserComparison(_)) {
                    return Ok(ScalarValue::NULL);
                }
                None
            } else {
                let word = i32::try_from(value.as_i64()?.ok_or(Error::TypeMismatch)?)
                    .map_err(|_| Error::TypeMismatch)?;
                Some((
                    index.buckets.get(&sql_types::postgres::hash_int4(word)),
                    index.null,
                ))
            };
            let linear = if candidates.is_none() {
                0..members.len()
            } else {
                0..0
            };
            let (bucket, null) = candidates.unwrap_or_default();
            let active = RowSet::Range(position..position + 1);
            let mut result = Truth::from(all);
            for (step, offset) in linear
                .chain(bucket.into_iter().flatten().copied())
                .chain(null)
                .enumerate()
            {
                self.context.check_iteration(step)?;
                let member = members.get(offset).ok_or(Error::InvalidProgram)?;
                let column = self.operand(member, &active)?;
                let matches = self.compare(
                    &active,
                    &equality,
                    (&subject, input.result_type()),
                    (&column, member.result_type()),
                )?;
                match matches.read(&BOOLEAN, position)?.truth()? {
                    Truth::True => return Ok(Truth::from(!all).into()),
                    Truth::Unknown => result = Truth::Unknown,
                    Truth::False => {}
                }
            }
            Ok(result.into())
        })
    }

    pub(super) fn minmax(
        &self,
        result: &SqlType,
        rows: &RowSet,
        inputs: &'a [Arc<PhysicalExpr>],
        greatest: bool,
        collation: Option<TextCollation>,
    ) -> Result<Vector, Error> {
        let prefer = if greatest {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        let choose = |best: &mut Option<(ScalarValue, &'a SqlType)>,
                      value: ScalarValue,
                      declaration: &'a SqlType|
         -> Result<(), Error> {
            if !value.is_null() {
                if let Some((prior, prior_type)) = best {
                    if evaluate::minmax_order(
                        result,
                        (&value, declaration),
                        (prior, prior_type),
                        collation,
                    )? != prefer
                    {
                        return Ok(());
                    }
                }
                *best = Some((value, declaration));
            }
            Ok(())
        };
        if rows.len(self.length()) == 1 {
            // Release wide operands immediately after comparison.
            let position = rows.iter(self.length()).next().ok_or(Error::InvalidRow)?;
            let mut best = None;
            for input in inputs {
                let value = self
                    .operand(input, rows)?
                    .read(input.result_type(), position)?;
                choose(&mut best, value, input.result_type())?;
            }
            return self.collect(result, rows, |_| {
                Ok(best.take().map_or(ScalarValue::NULL, |(value, _)| value))
            });
        }
        let columns = inputs
            .iter()
            .map(|input| self.operand(input, rows))
            .collect::<Result<Vec<_>, _>>()?;
        self.collect(result, rows, |position| {
            let mut best = None;
            for (input, column) in inputs.iter().zip(&columns) {
                choose(
                    &mut best,
                    column.read(input.result_type(), position)?,
                    input.result_type(),
                )?;
            }
            Ok(best.map_or(ScalarValue::NULL, |(value, _)| value))
        })
    }

    pub(super) fn logic(
        &self,
        expr: &'a PhysicalExpr,
        rows: &RowSet,
        inputs: &'a [Arc<PhysicalExpr>],
    ) -> Result<Vector, Error> {
        let length = self.length();
        let conjunction = matches!(expr.kind(), PhysicalExprKind::And(_));
        let xor = matches!(expr.kind(), PhysicalExprKind::Xor(_));
        let mut pending = rows.clone();
        let mut unknown = [0u64; column_batch::MAX_ROWS / 64];
        let mut truth = [if conjunction { u64::MAX } else { 0 }; column_batch::MAX_ROWS / 64];
        for input in inputs {
            if pending.len(length) == 0 {
                break;
            }
            let values = self.operand(input, &pending)?;
            pending = pending.filter(length, &self.cache, |i| {
                let bit = 1 << (i % 64);
                let word = i / 64;
                let value = values.read(input.result_type(), i)?.truth()?;
                if value == Truth::Unknown {
                    unknown[word] |= bit;
                    return Ok::<_, Error>(!xor);
                }
                if xor {
                    if value == Truth::True {
                        truth[word] ^= bit;
                    }
                    return Ok(true);
                }
                if value == Truth::from(!conjunction) {
                    unknown[word] &= !bit;
                    truth[word] ^= bit;
                    return Ok(false);
                }
                Ok(true)
            })?;
        }
        self.collect(expr.result_type(), rows, |i| {
            let bit = 1 << (i % 64);
            Ok(if unknown[i / 64] & bit != 0 {
                ScalarValue::NULL
            } else {
                ScalarValue::boolean(truth[i / 64] & bit != 0)
            })
        })
    }

    pub(super) fn branches(&self, expr: &'a PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        let length = self.length();
        // At most one non-empty arm per physical position. Store the winning
        // column number instead of scattering variable-width payloads.
        let mut winners = vec![u16::MAX; length];
        let mut columns = Vec::new();
        let mut pending = rows.clone();
        let text_type = match expr.kind() {
            PhysicalExprKind::Case {
                selector,
                arms,
                otherwise,
                text_type,
            } => {
                let subject = selector
                    .as_ref()
                    .map(|selector| self.operand(&selector.input, &pending))
                    .transpose()?;
                for (index, (condition, result)) in arms.iter().enumerate() {
                    if pending.len(length) == 0 {
                        break;
                    }
                    self.context.check_iteration(index)?;
                    let tests = match selector.as_ref().zip(subject.as_ref()) {
                        None => self.operand(condition, &pending)?,
                        Some((selector, subject)) => {
                            let test = selector
                                .comparisons
                                .get(index)
                                .ok_or(Error::InvalidProgram)?;
                            let (converted, declaration) = self.subject(
                                &pending,
                                subject,
                                selector.input.result_type(),
                                test.cast.as_deref(),
                            )?;
                            let member = self.operand(condition, &pending)?;
                            self.compare(
                                &pending,
                                &test.comparison,
                                (&converted, declaration),
                                (&member, condition.result_type()),
                            )?
                        }
                    };
                    let chosen = pending.filter(length, &self.cache, |position| {
                        let declaration = if selector.is_some() {
                            &BOOLEAN
                        } else {
                            condition.result_type()
                        };
                        Ok::<_, Error>(tests.read(declaration, position)?.truth()? == Truth::True)
                    })?;
                    if chosen.len(length) != 0 {
                        let column = self.operand(result, &chosen)?;
                        for position in chosen.iter(length) {
                            winners[position] = columns.len() as u16;
                        }
                        columns.push((column, result.result_type()));
                        pending = pending.filter(length, &self.cache, |i| {
                            Ok::<_, Error>(winners[i] == u16::MAX)
                        })?;
                    }
                }
                if let Some(result) = otherwise {
                    if pending.len(length) != 0 {
                        let column = self.operand(result, &pending)?;
                        for position in pending.iter(length) {
                            winners[position] = columns.len() as u16;
                        }
                        columns.push((column, result.result_type()));
                    }
                }
                *text_type
            }
            PhysicalExprKind::FirstNonNull { inputs, text_type } => {
                for input in inputs {
                    if pending.len(length) == 0 {
                        break;
                    }
                    let column = self.operand(input, &pending)?;
                    let before = pending.len(length);
                    pending = pending.filter(length, &self.cache, |position| {
                        if column.is_null(position)? {
                            return Ok::<_, Error>(true);
                        }
                        winners[position] = columns.len() as u16;
                        Ok(false)
                    })?;
                    if pending.len(length) != before {
                        columns.push((column, input.result_type()));
                    }
                }
                *text_type
            }
            _ => return Err(Error::InvalidProgram),
        };
        let direct = |declaration: &SqlType| {
            declaration == expr.result_type()
                && text_type.is_none_or(|target| {
                    declaration
                        .text_collation()
                        .is_some_and(|source| source.charset() == target.charset())
                })
        };
        if let [(column, declaration)] = columns.as_slice() {
            if direct(declaration) && rows.iter(length).all(|position| winners[position] == 0) {
                return Ok(column.clone());
            }
        }
        self.write_rows(expr.result_type(), rows, |output, position| {
            match columns.get(winners[position] as usize) {
                None => output.append(&ScalarValue::NULL)?,
                Some((column, declaration))
                    if column_batch::has_raw_bytes(declaration) && direct(declaration) =>
                {
                    output.append_from(column, position)?;
                }
                Some((column, declaration)) => {
                    let value =
                        text_result(column.read(declaration, position)?, declaration, text_type)?;
                    output.append(&value)?;
                }
            }
            Ok(())
        })
    }
}

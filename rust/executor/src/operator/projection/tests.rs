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

use crate::operator::projection::ProjectionExt;
use sql_types::{postgres::{builtins::procedure, routines::Arithmetic}, Oid};
use crate::expression::{test_call, PhysicalExpr};
use super::*;
use crate::expression::{ColumnDesc, InputSlot, SqlType};

fn double(reversed: bool) -> Projection {
    let bigint = Oid::INT8.sql_type();
    let number = PhysicalExpr::input(InputSlot(0), bigint.clone());
    let two = PhysicalExpr::constant(ScalarValue::bigint(2), bigint.clone());
    let (l, r) = if reversed {
        (two, number)
    } else {
        (number, two)
    };
    let e = PhysicalExpr::try_new(
        test_call(procedure::INT8MUL, [l, r]),
        bigint.clone(),
    )
    .unwrap();
    Projection::bind(
        vec![e],
        &[ColumnDesc {
            sql_type: bigint,
            nullable: true,
        }],
        0,
    )
    .unwrap()
}

#[test]
fn numeric_batches_preserve_value_scales_until_the_explicit_cast() {
    crate::expression::with_test_context(|context| {
        use crate::expression::Decimal;
        let numeric = Oid::NUMERIC.sql_type();
        let total = SqlType::numeric(10, 2).unwrap();
        let number = |text: &str| {
            ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap()
        };
        let product = PhysicalExpr::try_new(
            test_call(procedure::NUMERIC_MUL, [
                PhysicalExpr::input(InputSlot(0), numeric.clone()),
                PhysicalExpr::constant(number("2"), numeric.clone()),
            ]),
            numeric.clone(),
        )
        .unwrap();
        let cast = PhysicalExpr::try_new(
            PhysicalExprKind::Convert {
                input: product.clone(),
            },
            total.clone(),
        )
        .unwrap();
        let types = [numeric.clone(), total.clone()];
        let projection = Projection::bind(
            vec![product, cast.clone()],
            &types.clone().map(|ty| ColumnDesc::new(ty, true)),
            0,
        )
        .unwrap();
        let inputs = [
            number("123.45"),
            number("8"),
            number("1.2375"),
            ScalarValue::NULL,
        ];
        let expected = [
            [Some("246.90"), Some("246.90")],
            [Some("16"), Some("16.00")],
            [Some("2.4750"), Some("2.48")],
            [None, None],
        ];
        for rows in [1, 8, 1024] {
            let data = (0..rows)
                .map(|i| vec![inputs[i % inputs.len()].clone()])
                .collect();
            let output = projection
                .apply(data, &[], context)
                .unwrap();
            assert_eq!(output.len(), rows);
            for (index, row) in output.into_iter().enumerate() {
                assert_eq!(row.len(), types.len());
                for (slot, (value, ty)) in row.iter().zip(&types).enumerate() {
                    assert!(value.validate_type(ty).is_ok());
                    let text = value.as_decimal().unwrap().map(Decimal::to_sql_text);
                    assert_eq!(text.as_deref(), expected[index % expected.len()][slot]);
                }
            }
        }
        let bad = number("50000000");
        let data = vec![vec![number("1")], vec![bad.clone()]];
        assert_eq!(
            projection.apply(data, &[], context).unwrap_err(),
            cast.evaluate_with_context(&[bad], context).unwrap_err()
        );
    })
}

#[test]
fn collate_preserves_source_identity_and_selected_rows() {
    crate::expression::with_test_context(|context| {
        use sql_types::Oid;
        let source = Oid::VARCHAR.declared(20).unwrap();
        let target = source.with_collation_oid(Oid::C_COLLATION).unwrap();
        let input = PhysicalExpr::input(InputSlot(0), source.clone());
        let collate = PhysicalExpr::try_new(
            PhysicalExprKind::Collate {
                input: input.clone(),
                target: target.clone(),
            },
            target.clone(),
        )
        .unwrap();
        let projection = Projection::bind(
            vec![input, collate],
            &[source.clone(), target.clone()].map(|ty| ColumnDesc::new(ty, true)),
            0,
        )
        .unwrap();
        let value = ScalarValue::from_bytes(&source, b"alpha").unwrap();
        let rows = vec![
            vec![ScalarValue::NULL],
            vec![value.clone()],
            vec![value],
        ];
        let output = projection
            .apply(rows, &[], context)
            .unwrap();
        for (slot, ty) in [source, target].iter().enumerate() {
            assert_eq!(output[0][slot], ScalarValue::NULL);
            for row in &output[1..] {
                assert_eq!(row[slot].as_bytes().unwrap(), Some(b"alpha".as_slice()));
                assert!(row[slot].validate_type(ty).is_ok());
            }
        }
    })
}

#[test]
fn multiply_reports_first_overflow_and_keeps_nulls() {
    crate::expression::with_test_context(|context| {
        let mut rows = vec![vec![ScalarValue::bigint(3)]; 1026];
        rows[1024][0] = ScalarValue::bigint(i64::MIN);
        rows[1025][0] = ScalarValue::bigint(i64::MAX);
        let batch = rows;
        for reversed in [false, true] {
            let projection = double(reversed);
            let (left, right) = if reversed {
                (2, i64::MIN)
            } else {
                (i64::MIN, 2)
            };
            assert_eq!(
                projection.apply(batch.clone(), &[], context).unwrap_err(),
                Error::Overflow {
                    operation: Arithmetic::Multiply,
                    left,
                    right
                }
            );
            let selected = [0, 63, 1023]
                .into_iter()
                .map(|i| batch[i].clone())
                .collect();
            assert_eq!(
                projection.apply(selected, &[], context)
                    .unwrap(),
                vec![vec![ScalarValue::bigint(6)]; 3]
            );
            let nullable = vec![
                vec![ScalarValue::bigint(-3)],
                vec![ScalarValue::NULL],
            ];
            assert_eq!(
                projection.apply(nullable, &[], context)
                    .unwrap(),
                [
                    vec![ScalarValue::bigint(-6)],
                    vec![ScalarValue::NULL]
                ]
            );
        }
    })
}

#[test]
fn row_projection_preserves_order_for_forwarded_computed_and_constant_values() {
    crate::expression::with_test_context(|context| {
        let bigint = Oid::INT8.sql_type();
        let input = [
            vec![ScalarValue::bigint(1), ScalarValue::bigint(10)],
            vec![ScalarValue::bigint(2), ScalarValue::bigint(i64::MAX)],
            vec![ScalarValue::bigint(3), ScalarValue::NULL],
            vec![ScalarValue::bigint(4), ScalarValue::bigint(30)],
        ];
        let total = PhysicalExpr::try_new(
            test_call(procedure::INT8MUL, [
                PhysicalExpr::input(InputSlot(1), bigint.clone()),
                PhysicalExpr::constant(ScalarValue::bigint(2), bigint.clone()),
            ]),
            bigint.clone(),
        )
        .unwrap();
        let projection = Projection::bind(
            vec![
                PhysicalExpr::input(InputSlot(0), bigint.clone()),
                total,
                PhysicalExpr::constant(ScalarValue::bigint(100), bigint.clone()),
            ],
            &[false, true, false].map(|nullable| ColumnDesc {
                sql_type: bigint.clone(),
                nullable,
            }),
            0,
        )
        .unwrap();
        let evaluate = |indices: &[usize]| {
            let selected = indices.iter().map(|&index| input[index].clone()).collect();
            projection.apply(selected, &[], context)
        };
        let result = evaluate(&[3, 0, 3, 2]).unwrap();
        let expected = [(4, Some(60)), (1, Some(20)), (4, Some(60)), (3, None)];
        assert_eq!(result.len(), expected.len());
        for (row, (id, total)) in result.iter().zip(expected) {
            assert_eq!(row[0].as_i64(), Ok(Some(id)));
            assert_eq!(row[1].as_i64(), Ok(total));
            assert_eq!(row[2].as_i64(), Ok(Some(100)));
        }
        assert_eq!(
            evaluate(&[3, 2, 1, 1, 0]).unwrap_err(),
            Error::Overflow {
                operation: Arithmetic::Multiply,
                left: i64::MAX,
                right: 2,
            }
        );
        assert!(evaluate(&[]).unwrap().is_empty());
    })
}

#[test]
fn forwarding_checks_slot_types_when_binding() {
    crate::expression::with_test_context(|context| {
        let output = [ColumnDesc::new(Oid::INT8.sql_type(), true)];
        let integer = PhysicalExpr::input(InputSlot(0), Oid::INT4.sql_type());
        assert!(matches!(
            Projection::bind(vec![integer], &output, 0),
            Err(Error::TypeMismatch)
        ));

        let unknown = PhysicalExpr::input(InputSlot(0), SqlType::NULL);
        let projection = Projection::bind(vec![unknown], &output, 0).unwrap();
        assert_eq!(
            projection
                .apply(vec![vec![ScalarValue::NULL]], &[], context)
                .unwrap(),
            [vec![ScalarValue::NULL]]
        );
    })
}

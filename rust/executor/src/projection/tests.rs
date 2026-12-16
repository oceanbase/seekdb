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

use super::*;
use scalar::{ColumnDesc, InputSlot, IntegerOperation, SqlType};

fn double(reversed: bool) -> Projection {
    let number = PhysicalExpr::input(InputSlot(0));
    let two = PhysicalExpr::constant(ScalarValue::bigint(2));
    let (l, r) = if reversed {
        (two, number)
    } else {
        (number, two)
    };
    let e = PhysicalExpr::try_new(PhysicalExprKind::Binary(BinaryOp::MulSigned, l, r)).unwrap();
    Projection::bind(
        vec![e],
        &[ColumnDesc {
            logical_type: SqlType::I64,
            nullable: true,
        }],
        0,
    )
    .unwrap()
}

#[test]
fn record_projection_preserves_fields_and_present_null_rows() {
    let amount = SqlType::numeric(9, 2).unwrap();
    let inner = SqlType::row([amount.clone()]);
    let empty = SqlType::row([]);
    let record = SqlType::row([SqlType::I32, inner.clone(), empty.clone()]);
    let projection = Projection::AssembleRecords(vec![record.clone(), SqlType::I64]);
    let input = [2, 0, 2]
        .into_iter()
        .map(|i| {
            vec![
                ScalarValue::integer(i),
                ScalarValue::null(amount.clone()),
                ScalarValue::bigint(i64::from(i) + 1),
            ]
        })
        .collect();
    let output = Project::new(&projection)
        .apply(input, &[], Default::default())
        .unwrap();
    assert_eq!(output.len(), 3);
    for (row, n) in [2, 0, 2].into_iter().enumerate() {
        let outer = output[row][0].view();
        assert_eq!(outer.to_logical_type(), record);
        assert_eq!(outer.field(0).unwrap(), ScalarValue::integer(n).view());
        let child = outer.field(1).unwrap();
        assert_eq!(child.to_logical_type(), inner);
        assert!(!child.is_null());
        let value = child.field(0).unwrap();
        assert!(value.is_null());
        assert_eq!(value.to_logical_type(), amount);
        assert_eq!(outer.field(2).unwrap().to_logical_type(), empty);
        assert_eq!(
            output[row][1].view(),
            ScalarValue::bigint(i64::from(n) + 1).view()
        );
    }
    let projection = Projection::AssembleRecords(vec![empty]);
    let rows = Project::new(&projection)
        .apply(vec![vec![]; 8], &[], Default::default())
        .unwrap();
    assert_eq!(rows.len(), 8);
    assert!(!rows[7][0].is_null());
}

#[test]
fn record_projection_rejects_mismatched_nested_declarations() {
    let record = SqlType::row([SqlType::row([SqlType::numeric(9, 2).unwrap()])]);
    let projection = Projection::AssembleRecords(vec![record]);
    let value = ScalarValue::null(SqlType::numeric(9, 3).unwrap());
    let input = vec![vec![value]];
    assert!(matches!(
        Project::new(&projection).apply(input, &[], Default::default()),
        Err(Error::TypeMismatch)
    ));
}

#[test]
fn numeric_batches_preserve_value_scales_until_the_explicit_cast() {
    use scalar::Decimal;
    use types::postgres::{
        routines::{Arithmetic, Implementation},
        Oid,
    };

    let numeric = SqlType::NUMERIC;
    let total = SqlType::numeric(10, 2).unwrap();
    let number = |text: &str| {
        ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap()
    };
    let product = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::Numeric(Arithmetic::Multiply),
        PhysicalExpr::input(InputSlot(0)),
        PhysicalExpr::constant(number("2")),
    ))
    .unwrap();
    let cast = PhysicalExpr::try_new(PhysicalExprKind::Unary {
        function: Implementation::Convert,
        source: Oid::NUMERIC,
        result: total.clone(),
        input: product.clone(),
    })
    .unwrap();
    let types = [numeric.clone(), total.clone()];
    let projection = Projection::bind(
        vec![product, cast.clone()],
        &types.clone().map(|ty| ColumnDesc::new(ty, true)),
        0,
    )
    .unwrap();
    let project = Project::new(&projection);
    let inputs = [
        number("123.45"),
        number("8"),
        number("1.2375"),
        ScalarValue::null(numeric),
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
        let output = project
            .apply(data, &[], Default::default())
            .unwrap();
        assert_eq!(output.len(), rows);
        for (index, row) in output.into_iter().enumerate() {
            assert_eq!(row.len(), types.len());
            for (slot, (value, ty)) in row.iter().zip(&types).enumerate() {
                assert_eq!(&value.to_logical_type(), ty);
                let text = value.as_decimal().unwrap().map(Decimal::to_sql_text);
                assert_eq!(text.as_deref(), expected[index % expected.len()][slot]);
            }
        }
    }
    let bad = number("50000000");
    let data = vec![vec![number("1")], vec![bad.clone()]];
    assert_eq!(
        project.apply(data, &[], Default::default()).unwrap_err(),
        cast.evaluate(&[bad]).unwrap_err()
    );
}

#[test]
fn collate_preserves_source_identity_and_selected_rows() {
    use types::Oid;
    let source = Oid::VARCHAR.declared(20).unwrap();
    let target = source.with_collation_oid(Oid::C_COLLATION).unwrap();
    let input = PhysicalExpr::input(InputSlot(0));
    let collate = PhysicalExpr::try_new(PhysicalExprKind::Collate {
        input: input.clone(),
        target: target.clone(),
    })
    .unwrap();
    let projection = Projection::bind(
        vec![input, collate],
        &[source.clone(), target.clone()].map(|ty| ColumnDesc::new(ty, true)),
        0,
    )
    .unwrap();
    let value = ScalarValue::from_bytes(&source, b"alpha").unwrap();
    let rows = vec![
        vec![ScalarValue::null(source.clone())],
        vec![value.clone()],
        vec![value],
    ];
    let output = Project::new(&projection)
        .apply(rows, &[], Default::default())
        .unwrap();
    for (slot, ty) in [source, target].iter().enumerate() {
        assert_eq!(output[0][slot], ScalarValue::null(ty.clone()));
        for row in &output[1..] {
            assert_eq!(row[slot].as_bytes().unwrap(), Some(b"alpha".as_slice()));
            assert_eq!(&row[slot].to_logical_type(), ty);
            assert_eq!(row[slot].to_logical_type().typmod(), 24);
        }
    }
}

#[test]
fn multiply_reports_first_overflow_and_keeps_typed_nulls() {
    let mut rows = vec![vec![ScalarValue::bigint(3)]; 1026];
    rows[1024][0] = ScalarValue::bigint(i64::MIN);
    rows[1025][0] = ScalarValue::bigint(i64::MAX);
    let batch = rows;
    for reversed in [false, true] {
        let projection = double(reversed);
        let p = Project::new(&projection);
        let (left, right) = if reversed {
            (2, i64::MIN)
        } else {
            (i64::MIN, 2)
        };
        assert_eq!(
            p.apply(batch.clone(), &[], Default::default()).unwrap_err(),
            Error::Overflow {
                operation: IntegerOperation::Mul,
                left,
                right
            }
        );
        let selected = [0, 63, 1023]
            .into_iter()
            .map(|i| batch[i].clone())
            .collect();
        assert_eq!(
            p.apply(selected, &[], Default::default())
                .unwrap(),
            vec![vec![ScalarValue::bigint(6)]; 3]
        );
        let nullable = vec![
            vec![ScalarValue::bigint(-3)],
            vec![ScalarValue::null(SqlType::I64)],
        ];
        assert_eq!(
            p.apply(nullable, &[], Default::default())
                .unwrap(),
            [
                vec![ScalarValue::bigint(-6)],
                vec![ScalarValue::null(scalar::SqlType::I64)]
            ]
        );
    }
}

#[test]
fn row_projection_preserves_order_for_forwarded_computed_and_constant_values() {
    let input = [
        vec![ScalarValue::bigint(1), ScalarValue::bigint(10)],
        vec![ScalarValue::bigint(2), ScalarValue::bigint(i64::MAX)],
        vec![ScalarValue::bigint(3), ScalarValue::null(SqlType::I64)],
        vec![ScalarValue::bigint(4), ScalarValue::bigint(30)],
    ];
    let total = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::MulSigned,
        PhysicalExpr::input(InputSlot(1)),
        PhysicalExpr::constant(ScalarValue::bigint(2)),
    ))
    .unwrap();
    let projection = Projection::bind(
        vec![
            PhysicalExpr::input(InputSlot(0)),
            total,
            PhysicalExpr::constant(ScalarValue::bigint(100)),
        ],
        &[false, true, false].map(|nullable| ColumnDesc {
            logical_type: SqlType::I64,
            nullable,
        }),
        0,
    )
    .unwrap();
    let project = Project::new(&projection);
    let evaluate = |indices: &[usize]| {
        let selected = indices.iter().map(|&index| input[index].clone()).collect();
        project.apply(selected, &[], Default::default())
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
            operation: IntegerOperation::Mul,
            left: i64::MAX,
            right: 2,
        }
    );
    assert!(evaluate(&[]).unwrap().is_empty());
}

#[test]
fn forwarded_values_keep_their_bound_type() {
    let input = PhysicalExpr::input(InputSlot(0));
    let projection =
        Projection::bind(vec![input], &[ColumnDesc::new(SqlType::I64, true)], 0).unwrap();
    let project = Project::new(&projection);
    for value in [ScalarValue::integer(5), ScalarValue::null(SqlType::I32)] {
        assert_eq!(
            project.apply(vec![vec![value]], &[], Default::default()),
            Err(Error::TypeMismatch)
        );
    }
    assert_eq!(
        project
            .apply(vec![vec![ScalarValue::NULL]], &[], Default::default())
            .unwrap(),
        [vec![ScalarValue::null(SqlType::I64)]]
    );
}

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
use scalar::{ColumnDesc, InputSlot, IntegerOperation, LogicalType};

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
            logical_type: LogicalType::I64,
            nullable: true,
        }],
        0,
    )
    .unwrap()
}

#[test]
fn record_projection_preserves_selected_fields_and_present_null_rows() {
    let amount = LogicalType::numeric(9, 2).unwrap();
    let inner = LogicalType::row([amount.clone()]);
    let empty = LogicalType::row([]);
    let record = LogicalType::row([LogicalType::I32, inner.clone(), empty.clone()]);
    let projection = Projection::AssembleRecords(vec![record.clone(), LogicalType::I64]);
    let rows = (0..3)
        .map(|i| {
            vec![
                ScalarValue::integer(i),
                ScalarValue::null(amount.clone()),
                ScalarValue::bigint(i64::from(i) + 1),
            ]
        })
        .collect();
    let input = DataChunk::from_rows(rows)
        .unwrap()
        .select(vec![2, 0, 2])
        .unwrap();
    let output = Project::new(&projection)
        .apply(input, &[], Default::default())
        .unwrap();
    assert_eq!(output.row_count(), 3);
    for (row, n) in [2, 0, 2].into_iter().enumerate() {
        let outer = output.column(0).unwrap().get(row).unwrap();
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
            output.column(1).unwrap().get(row).unwrap(),
            ScalarValue::bigint(i64::from(n) + 1).view()
        );
    }
    let projection = Projection::AssembleRecords(vec![empty]);
    let rows = Project::new(&projection)
        .apply(DataChunk::empty_columns(8), &[], Default::default())
        .unwrap();
    assert_eq!(rows.row_count(), 8);
    assert!(!rows.column(0).unwrap().get(7).unwrap().is_null());
}

#[test]
fn record_projection_rejects_mismatched_nested_declarations() {
    let record = LogicalType::row([LogicalType::row([LogicalType::numeric(9, 2).unwrap()])]);
    let projection = Projection::AssembleRecords(vec![record]);
    let value = ScalarValue::null(LogicalType::numeric(9, 3).unwrap());
    let input = DataChunk::from_rows(vec![vec![value]]).unwrap();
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
        Builtin,
    };

    let numeric = Builtin::Numeric.logical_type();
    let total = LogicalType::numeric(10, 2).unwrap();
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
        source: Builtin::Numeric,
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
            .apply(DataChunk::from_rows(data).unwrap(), &[], Default::default())
            .unwrap();
        assert_eq!(output.row_count(), rows);
        for (slot, ty) in types.iter().enumerate() {
            let column = output.column(slot).unwrap();
            assert_eq!(column.logical_type(), ty);
            for row in 0..rows {
                let result = column.get_value(row).unwrap();
                assert_eq!(&result.to_logical_type(), ty);
                let text = result.as_decimal().unwrap().map(Decimal::to_sql_text);
                assert_eq!(text.as_deref(), expected[row % expected.len()][slot]);
            }
        }
    }
    let bad = number("50000000");
    let data = DataChunk::from_rows(vec![vec![number("1")], vec![bad.clone()]]).unwrap();
    assert_eq!(
        project.apply(data, &[], Default::default()).unwrap_err(),
        cast.evaluate(&[bad]).unwrap_err()
    );
}

#[test]
fn collate_preserves_source_identity_and_selected_rows() {
    use types::{Builtin, Oid};
    let source = Builtin::Varchar.declared(20).unwrap();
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
    let values = DataChunk::from_rows(vec![
        vec![ScalarValue::from_bytes(&source, b"alpha").unwrap()],
        vec![ScalarValue::null(source.clone())],
    ])
    .unwrap()
    .select(vec![1, 0, 0])
    .unwrap();
    let output = Project::new(&projection)
        .apply(values, &[], Default::default())
        .unwrap();
    for (slot, ty) in [source, target].iter().enumerate() {
        let column = output.column(slot).unwrap();
        assert_eq!(column.logical_type(), ty);
        assert_eq!(column.logical_type().typmod(), 24);
        assert_eq!(column.get_value(0).unwrap(), ScalarValue::null(ty.clone()));
        for row in [1, 2] {
            assert_eq!(column.read_bytes(row).unwrap(), Some(b"alpha".as_slice()));
            assert_eq!(&column.get_value(row).unwrap().to_logical_type(), ty);
        }
    }
}

#[test]
fn dense_and_selected_multiply_report_the_correct_rows_and_operands() {
    let mut rows = vec![vec![ScalarValue::bigint(3)]; 1026];
    rows[1024][0] = ScalarValue::bigint(i64::MIN);
    rows[1025][0] = ScalarValue::bigint(i64::MAX);
    let batch = DataChunk::from_rows(rows).unwrap();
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
        let selected = batch.clone().select(vec![0, 63, 1023]).unwrap();
        assert_eq!(
            p.apply(selected, &[], Default::default())
                .unwrap()
                .into_rows(),
            vec![vec![ScalarValue::bigint(6)]; 3]
        );
        let nullable =
            DataChunk::from_rows(vec![vec![ScalarValue::bigint(-3)], vec![ScalarValue::NULL]])
                .unwrap();
        assert_eq!(
            p.apply(nullable, &[], Default::default())
                .unwrap()
                .into_rows(),
            [
                vec![ScalarValue::bigint(-6)],
                vec![ScalarValue::null(scalar::LogicalType::I64)]
            ]
        );
    }
}

#[test]
fn reselecting_mixed_projected_columns_preserves_logical_order() {
    let input = DataChunk::from_rows(vec![
        vec![ScalarValue::bigint(1), ScalarValue::bigint(10)],
        vec![ScalarValue::bigint(2), ScalarValue::bigint(i64::MAX)],
        vec![ScalarValue::bigint(3), ScalarValue::null(LogicalType::I64)],
        vec![ScalarValue::bigint(4), ScalarValue::bigint(30)],
    ])
    .unwrap();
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
            logical_type: LogicalType::I64,
            nullable,
        }),
        0,
    )
    .unwrap();
    let project = Project::new(&projection);
    let evaluate = |indices| {
        let selected = input.clone().select(indices).unwrap();
        project.apply(selected, &[], Default::default())
    };

    let result = evaluate(vec![0, 2, 3])
        .unwrap()
        .select(vec![2, 0, 2, 1])
        .unwrap();
    let expected = [(4, Some(60)), (1, Some(20)), (4, Some(60)), (3, None)];
    for (index, (id, total)) in expected.into_iter().enumerate() {
        assert_eq!(result.column(0).unwrap().read_i64(index), Ok(Some(id)));
        assert_eq!(result.column(1).unwrap().read_i64(index), Ok(total));
        assert_eq!(result.column(2).unwrap().read_i64(index), Ok(Some(100)));
    }
    assert_eq!(
        evaluate(vec![3, 2, 1, 1, 0]).unwrap_err(),
        Error::Overflow {
            operation: IntegerOperation::Mul,
            left: i64::MAX,
            right: 2,
        }
    );
    let empty = evaluate(vec![]).unwrap();
    assert_eq!((empty.row_count(), empty.column_count()), (0, 3));
    for column in 0..3 {
        assert_eq!(
            empty.column(column).unwrap().logical_type(),
            &LogicalType::I64
        );
    }
}

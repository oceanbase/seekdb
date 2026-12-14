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
    let two = PhysicalExpr::constant(TypedValue::bigint(2));
    let (l, r) = if reversed {
        (two, number)
    } else {
        (number, two)
    };
    let e = PhysicalExpr::try_new(PhysicalExprKind::Binary(BinaryOp::MulSigned, l, r)).unwrap();
    Projection::bind(
        vec![e],
        &[ColumnDesc {
            logical_type: LogicalType::BIGINT,
            nullable: true,
        }],
        0,
    )
    .unwrap()
}

#[test]
fn dense_and_selected_multiply_report_the_correct_rows_and_operands() {
    let mut rows = vec![vec![TypedValue::bigint(3)]; 1026];
    rows[1024][0] = TypedValue::bigint(i64::MIN);
    rows[1025][0] = TypedValue::bigint(i64::MAX);
    let batch = ColumnarBatch::from_rows(rows).unwrap();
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
            vec![vec![TypedValue::bigint(6)]; 3]
        );
        let nullable =
            ColumnarBatch::from_rows(vec![vec![TypedValue::bigint(-3)], vec![TypedValue::NULL]])
                .unwrap();
        assert_eq!(
            p.apply(nullable, &[], Default::default())
                .unwrap()
                .into_rows(),
            [
                vec![TypedValue::bigint(-6)],
                vec![TypedValue::null(scalar::LogicalType::BIGINT)]
            ]
        );
    }
}

#[test]
fn reselecting_mixed_projected_columns_preserves_logical_order() {
    let input = ColumnarBatch::from_rows(vec![
        vec![TypedValue::bigint(1), TypedValue::bigint(10)],
        vec![TypedValue::bigint(2), TypedValue::bigint(i64::MAX)],
        vec![TypedValue::bigint(3), TypedValue::null(LogicalType::BIGINT)],
        vec![TypedValue::bigint(4), TypedValue::bigint(30)],
    ])
    .unwrap();
    let total = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::MulSigned,
        PhysicalExpr::input(InputSlot(1)),
        PhysicalExpr::constant(TypedValue::bigint(2)),
    ))
    .unwrap();
    let projection = Projection::bind(
        vec![
            PhysicalExpr::input(InputSlot(0)),
            total,
            PhysicalExpr::constant(TypedValue::bigint(100)),
        ],
        &[false, true, false].map(|nullable| ColumnDesc {
            logical_type: LogicalType::BIGINT,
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
            &LogicalType::BIGINT
        );
    }
}

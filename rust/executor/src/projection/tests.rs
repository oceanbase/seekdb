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
    let batch = ColumnBatch::from_rows(rows).unwrap();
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
            ColumnBatch::from_rows(vec![vec![TypedValue::bigint(-3)], vec![TypedValue::NULL]])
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

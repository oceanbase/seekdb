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

use crate::logical_optimizer::PruneRanges;
use crate::LogicalPlan;
use query::{
    CatalogColumnId, ColumnIdentity, ColumnRef, ComparisonOperator, ComparisonType, RelationIndex,
    Var,
};
use query::{Comparison, Expr, Predicate};

fn bound(relation: usize, op: Comparison, value: i64) -> Predicate {
    Predicate::Compare {
        operator: ComparisonOperator::Native(op),
        comparison_type: ComparisonType::Value,
        left: Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(relation),
            identity: ColumnIdentity::Catalog(CatalogColumnId(1)),
            column_type: sql_types::ColumnDesc::new(sql_types::Oid::INT8.sql_type(), true),
            generated: false,
            width: Default::default(),
        })),
        right: Expr::SignedInteger {
            value,
            precision: 19,
            length: 20,
        },
    }
}

#[test]
fn prune_ranges_keeps_strict_extremes_and_distinct_relations() {
    use Comparison::*;
    let strict_lower = bound(0, Gt, i64::MAX);
    let strict_upper = bound(1, Lt, i64::MIN);
    let other = bound(1, Ge, 5);
    let mut node = LogicalPlan::Filter {
        input: Box::new(LogicalPlan::OneRow),
        predicates: vec![
            bound(0, Ge, i64::MAX),
            strict_lower.clone(),
            strict_upper.clone(),
            bound(1, Le, i64::MIN),
            other.clone(),
        ],
    };
    node.apply_rule(&PruneRanges).unwrap();
    let LogicalPlan::Filter { predicates, .. } = node else {
        panic!()
    };
    assert!(predicates == [strict_lower, strict_upper, other]);
}

#[test]
fn join_filters_wait_for_their_inputs_and_respect_null_extension() {
    use crate::physical_planner::join::placement::JoinPrefix;
    let early = bound(0, Comparison::Gt, 2);
    let late = bound(1, Comparison::Eq, 3);
    let mut filters = vec![early.clone(), late.clone()];
    let mut prefix = JoinPrefix {
        width: 1,
        kind: query::JoinKind::Left,
        nullable: true,
    };
    assert!(prefix.take_filters(&mut filters, false, false).is_empty());
    prefix.nullable = false;
    assert!(prefix.take_filters(&mut filters, false, false) == [early]);
    assert!(prefix.take_lateral_filters(&mut filters, 1).is_empty());
    assert!(filters == [late]);
}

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

use super::{query, Config, Instance, ScalarValue, Session};
use std::sync::Arc;

fn with_tables(test: impl FnOnce(&mut Session)) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    for sql in [
        "CREATE TABLE buyers(id INT PRIMARY KEY, region INT)",
        "CREATE TABLE orders(id INT PRIMARY KEY, region INT, buyer INT)",
        "CREATE INDEX orders_buyer ON orders(buyer)",
        "INSERT INTO buyers VALUES(1,8),(2,9),(3,7)",
        "INSERT INTO orders VALUES(1,8,1),(2,8,1),(3,9,1),(4,NULL,1),(5,9,2),(6,8,NULL)",
    ] {
        query(&mut session, sql).unwrap();
    }
    test(&mut session);
}

pub(super) fn explain(session: &mut Session, sql: &str) -> String {
    let parsed = super::super::parse(sql.as_bytes(), session.compile_settings()).unwrap();
    let crate::Statement::Select { query: source, .. } = parsed.classify().ok().unwrap() else {
        panic!("expected SELECT")
    };
    let access = session.read_access().unwrap();
    let plan =
        super::super::compile_read(&access, source, crate::catalog::Parameters::Simple).unwrap();
    let bindings = access.bindings.borrow();
    plan.explain_extended(
        |id| {
            bindings
                .iter()
                .find(|b| b.table.version() == id.version)
                .map_or(&b"virtual"[..], |b| b.table.name.as_bytes())
        },
        |oid| {
            bindings
                .iter()
                .flat_map(|b| b.table.indexes())
                .find(|i| i.oid == *oid)
                .map_or(&b"idx"[..], |i| i.name.as_slice())
        },
    )
}

fn check(session: &mut Session, sql: &str, expected: &[i32]) {
    let rows = query(session, sql).unwrap_or_else(|e| panic!("{sql} failed: {e:?}"));
    assert_eq!(
        rows,
        expected
            .iter()
            .map(|&n| vec![ScalarValue::integer(n)])
            .collect::<Vec<_>>(),
        "{sql}"
    );
}

#[test]
fn integer_key_conditions_restrict_scans() {
    with_tables(|s| {
        for (condition, expected, path) in [
            ("id = 1 + 2 * 2", &[5][..], "PRIMARY KEY LOOKUP"),
            (
                "1 < id AND 6 > id AND id >= 3",
                &[3, 4, 5],
                "PRIMARY KEY RANGE SCAN",
            ),
            ("id > 5", &[6], "PRIMARY KEY RANGE SCAN"),
            ("id < 2", &[1], "PRIMARY KEY RANGE SCAN"),
            ("id > 4 AND id < 3", &[], "PRIMARY KEY RANGE SCAN"),
            (
                "id BETWEEN 1 AND 5 AND id > 3",
                &[4, 5],
                "PRIMARY KEY RANGE SCAN",
            ),
        ] {
            let sql = format!("SELECT id FROM orders WHERE {condition} ORDER BY id");
            let plan = explain(s, &sql);
            assert!(plan.contains(path), "{sql}\n{plan}");
            check(s, &sql, expected);
        }
    });
}

#[test]
fn sort_elision_requires_a_single_row() {
    with_tables(|s| {
        let single = "SELECT buyer FROM orders WHERE id=2 ORDER BY region DESC";
        let plan = explain(s, single);
        assert!(!plan.contains("Sort"), "{plan}");
        check(s, single, &[1]);
        let exact = "SELECT id FROM orders WHERE id > 3 AND id < 5 ORDER BY buyer DESC";
        let plan = explain(s, exact);
        assert!(
            plan.contains("PRIMARY KEY LOOKUP") && !plan.contains("Sort"),
            "{plan}"
        );
        check(s, exact, &[4]);
        let multi = "SELECT id FROM orders WHERE buyer=1 ORDER BY id DESC LIMIT 2";
        assert!(explain(s, multi).contains("Sort"));
        check(s, multi, &[4, 3]);
    });
}

#[test]
fn inner_join_uses_the_indexed_key_in_either_order() {
    with_tables(|s| {
        for on in [
            "b.region=o.region AND b.id=o.buyer",
            "o.buyer=b.id AND o.region=b.region",
        ] {
            let sql = format!(
                "SELECT o.id FROM buyers b JOIN orders o ON {on} WHERE b.id=1 ORDER BY o.id"
            );
            let plan = explain(s, &sql);
            assert!(
                plan.contains("INDEX PROBE") && plan.contains("PRIMARY KEY LOOKUP"),
                "{plan}"
            );
            check(s, &sql, &[1, 2]);
        }
        // Both tables have a local id column. A filter on the inner key
        // must never be applied to the driving scan.
        check(
            s,
            "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer WHERE o.id=5",
            &[2],
        );
        check(
            s,
            "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer WHERE o.id IS NULL",
            &[3],
        );
    });
}

#[test]
fn unique_equality_beats_a_non_unique_probe_and_a_broad_primary_range() {
    with_tables(|s| {
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY, grp INT, code INT)",
            "CREATE INDEX items_grp ON items(grp)",
            "CREATE UNIQUE INDEX items_code ON items(code)",
            "INSERT INTO items VALUES (1,1,10),(2,1,11),(3,2,12)",
        ] {
            query(s, sql).unwrap();
        }
        for condition in [
            "grp=1 AND code=11",
            "code=11 AND grp=1",
            "id BETWEEN 1 AND 10000 AND code=11",
        ] {
            let sql = format!("SELECT id FROM items WHERE {condition}");
            let plan = explain(s, &sql);
            assert!(plan.contains("items_code"), "{sql}\n{plan}");
            check(s, &sql, &[2]);
        }
        check(s, "SELECT id FROM items WHERE grp=2 AND code=11", &[]);
        let point = "SELECT id FROM items WHERE id=2 AND code=11";
        assert!(explain(s, point).contains("PRIMARY KEY LOOKUP"));
        check(s, point, &[2]);
    });
}

#[test]
fn strict_bounds_at_integer_limits_keep_the_residual() {
    with_tables(|s| {
        query(s, "CREATE TABLE edges(id BIGINT PRIMARY KEY, v INT)").unwrap();
        query(
            s,
            "INSERT INTO edges VALUES (-9223372036854775808,1),(0,2),(9223372036854775807,3)",
        )
        .unwrap();
        for filter in [
            "id >= 9223372036854775807 AND id > 9223372036854775807",
            "id <= -9223372036854775808 AND id < -9223372036854775808",
        ] {
            check(s, &format!("SELECT v FROM edges WHERE {filter}"), &[]);
        }
        check(s, "SELECT v FROM edges WHERE id > 9223372036854775807", &[]);
        check(
            s,
            "SELECT v FROM edges WHERE id < -9223372036854775808",
            &[],
        );
        check(
            s,
            "SELECT v FROM edges WHERE id > -9223372036854775808 AND id < 9223372036854775807",
            &[2],
        );
    });
}

#[test]
fn analyze_changes_scan_cost_without_changing_results() {
    with_tables(|s| {
        let sql = "SELECT id FROM orders WHERE buyer=2";
        assert!(explain(s, sql).contains("orders_buyer"));
        query(s, "ANALYZE orders").unwrap();
        let tiny = explain(s, sql);
        assert!(tiny.contains("TABLE SCAN"), "{tiny}");
        check(s, sql, &[5]);
        query(s, "SET enable_seqscan = off").unwrap();
        assert!(explain(s, sql).contains("orders_buyer"));
        query(s, "SET enable_seqscan = on").unwrap();
        let rows = (7..=128)
            .map(|i| format!("({i},8,1)"))
            .collect::<Vec<_>>()
            .join(",");
        query(s, &format!("INSERT INTO orders VALUES {rows}")).unwrap();
        query(s, "ANALYZE orders").unwrap();
        let large = explain(s, sql);
        assert!(large.contains("orders_buyer"), "{large}");
        check(s, sql, &[5]);
        let narrow = "SELECT id FROM orders WHERE buyer=2 AND id BETWEEN 4 AND 6";
        assert!(explain(s, narrow).contains("PRIMARY KEY RANGE SCAN"));
        check(s, narrow, &[5]);
    });
}

#[test]
fn inner_join_can_start_from_the_last_table() {
    with_tables(|s| {
        let sql = "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer WHERE o.id=5";
        let plan = explain(s, sql);
        assert!(
            plan.contains("PRIMARY KEY LOOKUP") && !plan.contains("INDEX PROBE"),
            "{plan}"
        );
        check(s, sql, &[2]);
        query(s, "CREATE TABLE shipments(id INT PRIMARY KEY, item INT)").unwrap();
        query(s, "INSERT INTO shipments VALUES (11,5),(12,2),(13,6)").unwrap();
        let sql = "SELECT b.id,o.id,s.id FROM buyers b JOIN orders o ON b.id=o.buyer JOIN shipments s ON o.id=s.item WHERE s.id=11 AND o.region=9 ORDER BY b.region";
        let plan = explain(s, sql);
        assert!(plan.contains("PRIMARY KEY LOOKUP"), "{plan}");
        assert_eq!(
            query(s, sql).unwrap(),
            [vec![
                ScalarValue::integer(2),
                ScalarValue::integer(5),
                ScalarValue::integer(11)
            ]]
        );
        check(s, "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer JOIN shipments s ON o.id=s.item WHERE s.id=13", &[]);
    });
}

#[test]
fn analyzed_join_uses_the_smaller_driver_and_preserves_outer_joins() {
    with_tables(|s| {
        let sql = "SELECT b.region FROM orders o JOIN buyers b ON o.id=b.id ORDER BY o.id";
        assert!(explain(s, sql).contains("TABLE SCAN on orders"));
        check(s, sql, &[8, 9, 7]);
        query(s, "ANALYZE orders").unwrap();
        assert!(explain(s, sql).contains("TABLE SCAN on orders"));
        check(s, sql, &[8, 9, 7]);
        query(s, "ANALYZE buyers").unwrap();
        let plan = explain(s, sql);
        assert!(
            plan.contains("TABLE SCAN on buyers") && plan.contains("PRIMARY KEY PROBE on orders"),
            "{plan}"
        );
        check(s, sql, &[8, 9, 7]);
        let outer = "SELECT o.id FROM orders o LEFT JOIN buyers b ON o.id=b.id WHERE b.id IS NULL ORDER BY o.id";
        assert!(explain(s, outer).contains("TABLE SCAN on orders"));
        check(s, outer, &[4, 5, 6]);
        let same =
            "SELECT a.id FROM orders a JOIN orders b ON a.buyer=b.buyer WHERE b.id=2 ORDER BY a.id";
        assert!(explain(s, same).contains("TABLE SCAN on orders"));
        check(s, same, &[1, 2, 3, 4]);
    });
}

#[test]
fn reordered_slots_retain_residuals_and_output_identity() {
    with_tables(|s| {
        query(s, "CREATE TABLE shipments(id INT PRIMARY KEY, item INT)").unwrap();
        query(s, "INSERT INTO shipments VALUES (11,5),(12,2)").unwrap();
        // Physical order is s,o,b, not its inverse b,s,o.
        let sql = "SELECT o.id,b.region,s.id FROM orders o JOIN buyers b ON o.buyer=b.id JOIN shipments s ON o.id=s.item AND 10+1=s.id WHERE b.region=9 ORDER BY o.region";
        let mut origins = Vec::new();
        s.query(sql.as_bytes(), None, false, |columns, _, _| {
            origins = columns
                .iter()
                .map(|c| (c.original_table.clone(), c.primary_key))
                .collect();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            origins,
            [
                (b"orders".to_vec(), true),
                (b"buyers".to_vec(), false),
                (b"shipments".to_vec(), true)
            ]
        );
        let plan = explain(s, sql);
        assert!(plan.contains("PRIMARY KEY LOOKUP on shipments"), "{plan}");
        assert_eq!(
            query(s, sql).unwrap(),
            [vec![
                ScalarValue::integer(5),
                ScalarValue::integer(9),
                ScalarValue::integer(11)
            ]]
        );
        assert!(query(s, &sql.replace("b.region=9", "b.region=8"))
            .unwrap()
            .is_empty());
    });
}

#[test]
fn inner_on_filter_reaches_the_original_driver() {
    with_tables(|s| {
        for filter in ["AND b.id=1", "WHERE b.id=1"] {
            let sql = format!(
                "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer {filter} ORDER BY o.id"
            );
            let plan = explain(s, &sql);
            assert!(
                plan.contains("PRIMARY KEY LOOKUP on buyers") && plan.contains("INDEX PROBE"),
                "{plan}"
            );
            check(s, &sql, &[1, 2, 3, 4]);
        }
        check(s, "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer AND b.id=1 WHERE o.id IS NULL ORDER BY b.id", &[2, 3]);
    });
}

#[test]
fn included_columns_do_not_weaken_unique_lookups() {
    with_tables(|s| {
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY, grp INT, code INT, extra INT)",
            "CREATE INDEX items_grp ON items(grp)",
            "CREATE UNIQUE INDEX items_cover ON items(code) INCLUDE(extra)",
            "INSERT INTO items VALUES(1,1,10,3),(2,1,11,4)",
        ] {
            query(s, sql).unwrap();
        }
        let sql = "SELECT id FROM items WHERE grp=1 AND code=11";
        let plan = explain(s, sql);
        assert!(plan.contains("items_cover"), "{plan}");
        check(s, sql, &[2]);
    });
}

#[test]
fn signed_lookup_covers_keys_in_primary_order() {
    with_tables(|s| {
        for sql in [
            "CREATE TABLE events(payload INT, grp INT, id INT PRIMARY KEY)",
            "CREATE INDEX events_grp ON events(grp)",
            "INSERT INTO events VALUES(8,7,2),(9,7,-3),(10,NULL,1),(11,7,0),(12,8,4)",
        ] {
            query(s, sql).unwrap();
        }
        let sql = "SELECT id AS k FROM events WHERE grp=7 ORDER BY k";
        let plan = explain(s, sql);
        assert!(
            plan.contains("INDEX ONLY LOOKUP") && !plan.contains("Sort"),
            "{plan}"
        );
        check(s, sql, &[-3, 0, 2]);
        check(
            s,
            "SELECT grp FROM events WHERE grp=7 AND id<2 ORDER BY id",
            &[7, 7],
        );
        check(
            s,
            "SELECT id FROM events WHERE grp=7 ORDER BY id DESC LIMIT 2",
            &[2, 0],
        );
        let other = "SELECT payload FROM events WHERE grp=7 ORDER BY id";
        assert!(explain(s, other).contains("SECONDARY INDEX LOOKUP"));
        check(s, other, &[9, 11, 8]);
        let residual = "SELECT id FROM events WHERE grp=7 AND payload=9";
        assert!(!explain(s, residual).contains("INDEX ONLY"));
        check(s, residual, &[-3]);
        query(s, "UPDATE events SET grp=7 WHERE id=1").unwrap();
        query(s, "DELETE FROM events WHERE id=0").unwrap();
        check(s, sql, &[-3, 1, 2]);
    });
}

#[test]
fn folded_integer_comparisons_are_normalized_once() {
    use crate::select::OPTIMIZER;
    use ::query::{
        CatalogColumnId, ColumnIdentity, ColumnRef, Comparison, ComparisonType, Expr, Predicate,
        RelationIndex, Var,
    };
    let column = Expr::Column(ColumnRef::Column(Var {
        relation: RelationIndex(0),
        identity: ColumnIdentity::Catalog(CatalogColumnId(1)),
        column_type: sql_types::ColumnDesc::new(sql_types::Oid::INT4.sql_type(), true),
        width: catalog_types::ColumnWidth::Default,
        generated: false,
    }));
    let mut filters = [Predicate::Compare {
        operator: ::query::ComparisonOperator::Native(Comparison::Lt),
        comparison_type: ComparisonType::Value,
        left: Expr::Call {
            function: ::query::Function::Procedure(::query::ProcedureRef::try_from((
                sql_types::postgres::builtins::procedure::INT4UM,
                Some(sql_types::Oid(558)),
            )).unwrap()),
            sql: None,
            operands: Box::new([Expr::SignedInteger { value: 2, precision: 1, length: 1 }]),
            return_type: sql_types::Oid::INT4.sql_type(),
            nullable: false,
        },
        right: column.clone(),
    }];
    OPTIMIZER.predicates.run(&mut filters);
    assert!(matches!(&filters[0], Predicate::Compare {
            operator: ::query::ComparisonOperator::Native(Comparison::Gt), left, right: Expr::SignedInteger { value: -2, .. }, ..
        } if left == &column));
    let once = filters.clone();
    OPTIMIZER.predicates.run(&mut filters);
    assert!(once == filters);
}

/// Check the production handoff directly, without generating an executable plan.
fn inspect(
    s: &mut Session,
    sql: &str,
    check: impl FnOnce(Plan<'_>),
) {
    inspect_with(s, sql, &crate::select::OPTIMIZER, check);
}

fn inspect_with(
    s: &mut Session,
    sql: &str,
    optimizer: &optimizer::Optimizer,
    check: impl FnOnce(Plan<'_>),
) {
    with_plan(s, sql, optimizer, |plan, _| check(plan));
}

type Plan<'a> = optimizer::plan::OptimizedPlan<'a, crate::rows::BindingId, ::catalog::Oid>;

use optimizer::plan::PlanNode;
type Node<'a> = PlanNode<'a, crate::rows::BindingId, ::catalog::Oid>;

fn nodes<'a, 'sql>(p: &'a Plan<'sql>) -> impl Iterator<Item = &'a Node<'sql>> {
    std::iter::successors(Some(&p.root), |n| match n {
        PlanNode::Source(_) => None,
        PlanNode::Filter { input, .. } | PlanNode::Having { input, .. }
        | PlanNode::Project { input, .. }
        | PlanNode::Limit { input, .. } | PlanNode::Sort { input, .. }
        | PlanNode::Distinct { input, .. } | PlanNode::Window { input, .. }
        | PlanNode::Aggregate { input, .. } => Some(input.as_ref()),
    })
}

fn source<'a, 'sql>(p: &'a Plan<'sql>) -> &'a optimizer::plan::Source<'sql, crate::rows::BindingId, ::catalog::Oid> {
    let Some(PlanNode::Source(source)) = nodes(p).last() else { panic!("missing source") };
    source
}

fn has_sort(p: &Plan<'_>) -> bool {
    nodes(p).any(|n| matches!(n, PlanNode::Sort { .. }))
}

fn has_distinct(p: &Plan<'_>) -> bool {
    nodes(p).any(|n| matches!(n, PlanNode::Distinct { .. }))
}

fn residuals(p: &Plan<'_>) -> usize {
    nodes(p).map(|n| match n {
        PlanNode::Filter { predicates, .. } => predicates.len(),
        _ => 0,
    }).sum()
}

fn join_root<'a, 'sql, T, I>(
    plan: &'a optimizer::plan::JoinPlan<'sql, T, I>,
) -> &'a optimizer::plan::Join<'sql, T, I> {
    let optimizer::plan::JoinPlan::Join(join) = plan else { panic!("expected a join node") };
    join
}

fn driver<T, I>(plan: &optimizer::plan::JoinPlan<'_, T, I>) -> optimizer::access::PrimaryKeySelection {
    use optimizer::plan::JoinPlan;
    let mut node = plan;
    loop {
        match node {
            JoinPlan::Driver { selection, .. } => return *selection,
            JoinPlan::Join(join) => node = &join.outer,
            JoinPlan::Filter { input, .. } | JoinPlan::BindOuter(input) => node = input,
            JoinPlan::OneRow => panic!("expected a driver"),
        }
    }
}

fn early_filters<T, I>(join: &optimizer::plan::Join<'_, T, I>) -> usize {
    match &join.outer {
        optimizer::plan::JoinPlan::Filter { predicates, .. } => predicates.len(),
        _ => 0,
    }
}

fn with_plan(
    s: &Session,
    sql: &str,
    optimizer: &optimizer::Optimizer,
    check: impl FnOnce(Plan<'_>, &crate::rows::Access<'_>),
) {
    use crate::select::{analyze_select, optimize_select, SelectPurpose};
    let parsed = super::super::parse(sql.as_bytes(), s.compile_settings()).unwrap();
    let crate::Statement::Select { query: source, .. } = parsed.classify().ok().unwrap() else {
        panic!("expected SELECT")
    };
    let access = s.read_access().unwrap();
    let bound = analyze_select(
        access.resolver().unwrap(),
        b"",
        source,
        SelectPurpose::Execute(crate::catalog::Parameters::Simple),
        || Ok(&access),
    )
    .unwrap();
    check(optimize_select(access.resolver().unwrap(), bound, optimizer, |_| Ok(())).unwrap().plan, &access);
}

/// Run the selected plan with the same table bindings used by analysis.
fn check_extension(s: &mut Session, sql: &str, optimizer: &optimizer::Optimizer) {
    let expected = query(s, sql).unwrap();
    with_plan(s, sql, optimizer, |plan, access| {
        let (physical, _) = codegen::generate::<_, _, codegen::LoweringError>(plan, &|_| unreachable!()).unwrap();
        let mut rows = Vec::new();
        scalar::with_test_context(|eval| {
            executor::execute(&physical.plan, &[], access, Default::default(), eval, |mut batches| {
                while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::MIN)? {
                    rows.extend(batch);
                }
                Ok(())
            })
            .unwrap();
        });
        assert_eq!(rows, expected, "{sql}");
    });
}

#[test]
fn ordinary_join_child_binds_its_columns_without_the_outer_prefix() {
    with_tables(|s| {
        let sql = "SELECT o.id FROM orders o \
                   LEFT JOIN (SELECT id FROM buyers WHERE id > 1) b ON o.buyer = b.id \
                   WHERE b.id IS NULL ORDER BY o.id";
        check(s, sql, &[1, 2, 3, 4, 6]);
    });
}

#[test]
fn operator_tree_preserves_hidden_sort_columns_until_after_limit() {
    use optimizer::plan::{Projection, Source};
    with_tables(|s| {
        let sql = "SELECT id FROM orders WHERE buyer=1 ORDER BY region DESC NULLS LAST, id LIMIT 2";
        inspect(s, sql, |p| {
            let nodes = nodes(&p).collect::<Vec<_>>();
            let [
                PlanNode::Project { projection: Projection::Final, .. },
                PlanNode::Limit { limit, .. },
                PlanNode::Sort { keys, .. },
                PlanNode::Project { projection: Projection::Inputs { hidden, .. }, .. },
                PlanNode::Filter { predicates, .. },
                PlanNode::Source(scan),
            ] = nodes.as_slice() else { panic!("expected hidden sort key below limit") };
            assert!(matches!(scan.as_ref(), Source::Scan { .. }));
            assert_eq!(limit.count, Some(2));
            assert_eq!(hidden.len(), 1);
            assert_eq!(predicates.len(), 1);
            assert_eq!(keys.len(), 2);
            assert!(keys[0].column == 1 && keys[0].descending && !keys[0].nulls_first);
            assert_eq!(keys[1].column, 0);
            assert_eq!(p.output.len(), 1);
        });
        check(s, sql, &[3, 1]);
    });
}

#[test]
fn operator_tree_separates_group_and_window_order_from_output_order() {
    with_tables(|s| {
        let grouped = "SELECT buyer, count(*) FROM orders GROUP BY buyer ORDER BY buyer DESC";
        inspect(s, grouped, |p| {
            assert!(matches!(nodes(&p).collect::<Vec<_>>().as_slice(), [
                PlanNode::Sort { keys: result, .. },
                PlanNode::Aggregate { keys: groups, .. },
                PlanNode::Sort { keys: input, .. },
                PlanNode::Project { .. },
                PlanNode::Source(_),
            ] if result[0].descending && !input[0].descending && groups[0].column == input[0].column));
        });
        assert_eq!(query(s, grouped).unwrap().len(), 3);

        let window = "SELECT id, row_number() OVER (PARTITION BY buyer ORDER BY id DESC) FROM orders ORDER BY id";
        inspect(s, window, |p| {
            assert!(matches!(nodes(&p).collect::<Vec<_>>().as_slice(), [
                PlanNode::Project { projection: optimizer::plan::Projection::Final, .. },
                PlanNode::Sort { keys: result, .. },
                PlanNode::Window { column: 1, partition, .. },
                PlanNode::Sort { keys: input, .. },
                PlanNode::Project { .. },
                PlanNode::Source(_),
            ] if !result[0].descending && input.len() == 2 && input[1].descending
                && partition[0].column == 2 && input[0].column == 2));
        });
        assert_eq!(query(s, window).unwrap().len(), 6);
    });
}

#[test]
fn scan_and_order_are_decided_before_codegen() {
    use optimizer::access::{IndexSearch, PrimaryKeySelection};
    use optimizer::plan::{AccessStrategy, Source};
    with_tables(|s| {
        inspect(
            s,
            "SELECT buyer FROM orders WHERE id=1+1 ORDER BY region",
            |p| {
                assert!(matches!(
                    source(&p),
                    Source::Scan {
                        access: AccessStrategy::Base(PrimaryKeySelection::Point(_)),
                        ..
                    }
                ));
                assert!(!has_sort(&p));
                assert!(nodes(&p).any(|n| matches!(n, PlanNode::Project {
                    projection: optimizer::plan::Projection::Inputs { hidden, .. }, ..
                } if hidden.len() == 1)), "retain hidden order expressions");
            },
        );
        for (direction, skip) in [("ASC", true), ("DESC", false)] {
            let sql = format!("SELECT id FROM orders WHERE buyer=1 ORDER BY id {direction}");
            inspect(s, &sql, |p| {
                assert!(matches!(
                    source(&p),
                    Source::Scan {
                        access: AccessStrategy::Index {
                            value: IndexSearch::CoveringPoint { .. },
                            ..
                        },
                        ..
                    }
                ));
                assert_eq!(!has_sort(&p), skip);
                assert_eq!(residuals(&p), 1);
            });
        }
        query(s, "ANALYZE orders").unwrap();
        inspect(s, "SELECT id FROM orders WHERE buyer=2", |p| {
            assert!(matches!(
                source(&p),
                Source::Scan {
                    access: AccessStrategy::Base(PrimaryKeySelection::Full),
                    ..
                }
            ));
        });
    });
}

#[test]
fn join_access_and_filter_placement_are_decided_before_codegen() {
    use optimizer::access::PrimaryKeySelection;
    use optimizer::plan::{JoinMethod, Source};
    with_tables(|s| {
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer AND b.id=1";
        inspect(s, sql, |p| {
            let Source::Join { plan, .. } = source(&p) else {
                panic!("expected join")
            };
            assert!(matches!(driver(plan), PrimaryKeySelection::Point(_)));
            let step = join_root(plan);
            assert!(matches!(step.method, JoinMethod::Index { .. }));
            assert_eq!(early_filters(step), 1);
            assert_eq!(step.conditions.len(), 1);
            assert!(residuals(&p) == 0);
        });
        let sql = "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer AND b.id=1";
        inspect(s, sql, |p| {
            let Source::Join { plan, .. } = source(&p) else {
                panic!("expected join")
            };
            assert!(matches!(driver(plan), PrimaryKeySelection::Full));
            assert_eq!(early_filters(join_root(plan)), 0);
            assert_eq!(join_root(plan).conditions.len(), 2);
        });
    });
}

#[test]
fn scan_extensions_compete_before_codegen_without_changing_the_default() {
    use optimizer::plan::{AccessStrategy, Source};
    with_tables(|s| {
        query(s, "CREATE INDEX orders_region ON orders(region)").unwrap();
        query(s, "ANALYZE orders").unwrap();
        let sql = "SELECT buyer FROM orders WHERE buyer=1 AND region=8";
        let mut config = crate::select::default_optimizer();
        let full = |plan: optimizer::plan::OptimizedPlan<'_, _, _>| {
            assert!(matches!(source(&plan), Source::Scan {access: AccessStrategy::Base(_), ..}));
        };
        inspect(s, sql, full);
        // Pick either eligible column by cost, regardless of index creation order.
        let mut chosen = Vec::new();
        for score in [0, 1] {
            config.scan_cost = if score == 0 {
                |e| e.column.map_or(f64::MAX, |c| c.id as f64)
            } else {
                |e| e.column.map_or(f64::MAX, |c| 1. / (c.id as f64 + 1.))
            };
            inspect_with(s, sql, &config, |plan| {
                let Source::Scan {access: AccessStrategy::Index {storage, ..}, ..} = source(&plan) else {
                    panic!("expected a secondary index")
                };
                chosen.push(*storage);
                assert_eq!(residuals(&plan), 2);
            });
        }
        assert_ne!(chosen[0], chosen[1]);
        config.index_rules.clear();
        inspect_with(s, sql, &config, full);
        inspect(s, sql, full);
    });
}

#[test]
fn only_the_winning_scan_can_remove_the_sort() {
    use optimizer::plan::{AccessStrategy, Source};
    with_tables(|s| {
        query(s, "ANALYZE orders").unwrap();
        let sql = "SELECT id FROM orders WHERE buyer=1 ORDER BY id LIMIT 2";
        let mut config = crate::select::default_optimizer();
        config.scan_cost = |e| if e.column.is_none() { 0. } else { 1. };
        inspect_with(s, sql, &config, |p| {
            assert!(matches!(source(&p), Source::Scan { access: AccessStrategy::Base(_), .. }));
            assert!(has_sort(&p));
        });
        check_extension(s, sql, &config);
        config.scan_cost = |e| if e.column.is_some() { 0. } else { 1. };
        inspect_with(s, sql, &config, |p| {
            assert!(matches!(source(&p), Source::Scan { access: AccessStrategy::Index { .. }, .. }));
            assert!(!has_sort(&p));
        });
        check_extension(s, sql, &config);
    });
}

#[test]
fn planner_fallback_keeps_written_order_and_outer_rows() {
    use optimizer::plan::Source;
    with_tables(|s| {
        let mut config = crate::select::default_optimizer();
        config.join_search = |_, _, _| panic!("fixed order reached join search");
        let sql = "SELECT STRAIGHT_JOIN o.id FROM buyers b JOIN orders o ON o.buyer=b.id \
                   WHERE b.id=1 ORDER BY o.id";
        check(s, sql, &[1, 2, 3, 4]);
        inspect_with(s, sql, &config, |p| {
            assert!(matches!(source(&p), Source::Join { positions: None, .. }));
        });
        let outer = "SELECT STRAIGHT_JOIN b.id FROM buyers b LEFT JOIN orders o \
                     ON o.buyer=b.id AND o.id=5 WHERE o.id IS NULL ORDER BY b.id";
        check(s, outer, &[1, 3]);
        let serial = "SELECT /*+ PARALLEL(2) */ o.id FROM orders o JOIN buyers b \
                      ON b.id=o.buyer WHERE b.region=9";
        check(s, serial, &[5]);
        let grouped = "SELECT buyer FROM orders USE INDEX() IGNORE INDEX(PRIMARY) \
                       GROUP BY buyer HAVING count(*) > 1 ORDER BY buyer";
        check(s, grouped, &[1]);
    });
}

#[test]
fn planner_fallback_is_local_to_the_constrained_input() {
    use optimizer::access::PrimaryKeySelection;
    use optimizer::plan::{AccessStrategy, JoinMethod, Source};
    with_tables(|s| {
        let sql = "SELECT id FROM orders USE INDEX(orders_buyer) IGNORE INDEX(PRIMARY) \
                   WHERE buyer=1 AND id>=2 ORDER BY id DESC LIMIT 2";
        check(s, sql, &[4, 3]);
        inspect(s, sql, |p| {
            assert!(has_sort(&p));
            assert!(matches!(source(&p), Source::Scan {
                access: AccessStrategy::Base(PrimaryKeySelection::Full), ..
            }));
        });
        let sql = "SELECT o.id FROM buyers b IGNORE INDEX(PRIMARY) JOIN orders o \
                   ON o.buyer=b.id WHERE b.id=2";
        check(s, sql, &[5]);
        inspect(s, sql, |p| {
            let Source::Join { plan, positions: None } = source(&p) else { panic!("expected SQL order") };
            assert!(matches!(driver(plan), PrimaryKeySelection::Full));
            assert!(matches!(join_root(plan).method, JoinMethod::Index { .. }));
        });
        let sql = "SELECT o.id FROM buyers b JOIN orders o IGNORE INDEX(orders_buyer) \
                   ON o.buyer=b.id WHERE b.id=2";
        check(s, sql, &[5]);
        inspect(s, sql, |p| {
            let Source::Join { plan, positions: None } = source(&p) else { panic!("expected SQL order") };
            assert!(matches!(driver(plan), PrimaryKeySelection::Point(_)));
            assert!(matches!(join_root(plan).method, JoinMethod::NestedLoop));
        });
    });
}

#[test]
fn planner_fallback_never_discards_required_semantics() {
    with_tables(|s| {
        for sql in [
            "SELECT id FROM orders IGNORE INDEX(PRIMARY) FORCE INDEX(orders_buyer) WHERE buyer=1",
            "SELECT id FROM orders FORCE INDEX(orders_buyer) IGNORE INDEX(PRIMARY) WHERE buyer=1",
            "SELECT b.id FROM buyers b JOIN orders o FORCE INDEX(orders_buyer) ON b.id=o.buyer",
            "SELECT id FROM orders SAMPLE(10)",
            "SELECT id FROM orders AS OF SNAPSHOT 1",
            "SELECT id FROM orders PARTITION(p0)",
            "SELECT buyer FROM orders GROUP BY buyer WITH ROLLUP",
            "SELECT id FROM buyers INTERSECT SELECT id FROM orders",
            "SELECT SQL_CALC_FOUND_ROWS id FROM orders LIMIT 1",
        ] {
            let error = crate::into_diagnostic(query(s, sql).unwrap_err()).unwrap();
            assert_eq!(error.state, sql_error::SqlState::FEATURE_NOT_SUPPORTED, "{sql}");
        }
    });
}

#[test]
fn join_extensions_change_only_legal_alternatives() {
    use optimizer::{cost::ProbeKind, plan::{JoinMethod, Source}};
    with_tables(|s| {
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer";
        let mut config = crate::select::default_optimizer();
        config.join_search = |_, _, _| Some(vec![1, 0]);
        inspect_with(s, sql, &config, |p| {
            let Source::Join {plan, positions} = source(&p) else { panic!("expected join") };
            assert!(positions.is_some());
            assert!(matches!(join_root(plan).method, JoinMethod::Primary(_)));
        });
        config.join_search = |_, _, _| Some(vec![0, 0]);
        config.probe_cost = |kind, _| if kind == ProbeKind::Lookup { 0. } else { 1. };
        inspect_with(s, sql, &config, |p| {
            let Source::Join {plan, positions} = source(&p) else { panic!("expected join") };
            assert!(positions.is_none());
            assert!(matches!(join_root(plan).method, JoinMethod::Lookup {..}));
        });
        check_extension(s, &format!("{sql} ORDER BY o.id"), &config);

        // An additional non-equality edge makes the entire graph ineligible.
        config.join_search = |_, _, _| panic!("unsafe join reached the search hook");
        let residual = format!("{sql} AND o.id>b.id ORDER BY o.id");
        check(s, &residual, &[2, 3, 4, 5]);
        check_extension(s, &residual, &config);
    });
}

#[test]
fn pushdown_policy_can_keep_a_safe_filter_above_the_join() {
    use optimizer::plan::Source;
    with_tables(|s| {
        let mut config = crate::select::default_optimizer();
        config.pushdown = |_, _| false;
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer WHERE b.id=1";
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, .. } = source(&p) else {
                panic!("expected join")
            };
            assert_eq!(early_filters(join_root(plan)), 0);
            assert_eq!(residuals(&p), 1);
        });
    });
}

#[test]
fn cost_includes_required_order_and_only_safe_early_stops() {
    with_tables(|s| {
        query(s, "ANALYZE orders").unwrap();
        let sql = "SELECT id AS k FROM orders WHERE buyer=1 ORDER BY k";
        let first = format!("{sql} LIMIT 1");
        let offset = format!("{sql} LIMIT 1 OFFSET 2");
        let desc = format!("{sql} DESC LIMIT 1");
        let residual = "SELECT id FROM orders WHERE buyer=1 AND id<>1 ORDER BY id LIMIT 1";
        assert!(explain(s, sql).contains("TABLE SCAN"));
        let plan = explain(s, &first);
        assert!(plan.contains("INDEX ONLY LOOKUP") && !plan.contains("Sort"), "{plan}");
        check(s, &first, &[1]);
        for (statement, result) in [(&offset[..], 3), (&desc[..], 4), (residual, 2)] {
            let plan = explain(s, statement);
            assert!(plan.contains("TABLE SCAN") && plan.contains("Sort"), "{plan}");
            check(s, statement, &[result]);
        }

        // With seven rows the sort alone is enough to change the winner.
        query(s, "INSERT INTO orders VALUES(7,1,2)").unwrap();
        query(s, "ANALYZE orders").unwrap();
        assert!(explain(s, "SELECT id FROM orders WHERE buyer=1").contains("TABLE SCAN"));
        assert!(explain(s, sql).contains("INDEX ONLY LOOKUP"));
        check(s, sql, &[1, 2, 3, 4]);
    });
}

#[test]
fn inner_equality_can_supply_a_point_driver_without_losing_residuals() {
    with_tables(|s| {
        for clause in [
            "b.id=o.buyer WHERE o.buyer=2",
            "o.buyer=b.id AND o.buyer=1+1",
            "b.id=o.buyer WHERE 2=o.buyer AND b.region=9",
        ] {
            let sql = format!("SELECT o.id FROM orders o JOIN buyers b ON {clause}");
            let plan = explain(s, &sql);
            assert!(plan.contains("PRIMARY KEY LOOKUP on buyers") && plan.contains("INDEX PROBE"), "{plan}");
            check(s, &sql, &[5]);
        }
        check(s, "SELECT o.id FROM orders o JOIN buyers b ON b.id=o.buyer WHERE o.buyer=1 AND b.id=2", &[]);
        let left = "SELECT o.id FROM orders o LEFT JOIN buyers b ON b.id=o.buyer AND o.buyer=2 ORDER BY o.id";
        check(s, left, &[1, 2, 3, 4, 5, 6]);
        assert!(!explain(s, left).contains("PRIMARY KEY LOOKUP on buyers"));
    });
}

#[test]
fn inner_filters_follow_their_scan_across_join_orders() {
    use optimizer::plan::Source;
    with_tables(|s| {
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer                    WHERE 1+0=b.id AND o.region=8 ORDER BY o.id";
        check(s, sql, &[1, 2]);
        let mut config = crate::select::default_optimizer();
        for reverse in [false, true] {
            config.join_search = if reverse { |_, _, _| Some(vec![1, 0]) } else { |_, _, _| None };
            inspect_with(s, sql, &config, |p| {
                let Source::Join { plan, positions } = source(&p) else { panic!("expected join") };
                assert_eq!(positions.is_some(), reverse);
                assert_eq!(early_filters(join_root(plan)), 1);
                assert_eq!(join_root(plan).conditions.len(), 2);
                assert!(residuals(&p) == 0);
            });
            check_extension(s, sql, &config);
        }

        // A physical veto must preserve both residuals with their SQL identities.
        config.pushdown = |_, _| false;
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
            assert_eq!(early_filters(join_root(plan)), 0);
            assert_eq!(join_root(plan).conditions.len(), 1);
            assert_eq!(residuals(&p), 2);
        });
        check_extension(s, sql, &config);
    });
}

#[test]
fn pushdown_preserves_join_boundaries_and_cross_table_filters() {
    use optimizer::plan::Source;
    with_tables(|s| {
        let left = "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer WHERE o.region=8";
        check(s, left, &[1, 1]);
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer                    WHERE o.region=9 AND b.region=o.region ORDER BY o.id";
        check(s, sql, &[5]);
        let mut config = crate::select::default_optimizer();
        config.join_search = |_, _, _| None;
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
            assert_eq!(join_root(plan).conditions.len(), 2);
            assert_eq!(residuals(&p), 1);
        });
        config.plan_rules.clear();
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
            assert_eq!(join_root(plan).conditions.len(), 1);
            assert_eq!(residuals(&p), 2);
        });
        check_extension(s, sql, &config);
    });
}

#[test]
fn rule_can_place_stacked_filters_on_a_join_input_before_search() {
    use optimizer::access::PrimaryKeySelection;
    use optimizer::{logical_optimizer::PlanRule, plan::Source, LogicalPlan, Unsupported};
    struct FilterOrders;
    impl PlanRule for FilterOrders {
        fn rewrite(&self, node: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
            use LogicalPlan::{Filter, Join, OneRow};
            let Filter { input, predicates } = node else { return Ok(()) };
            let Join { right, .. } = input.as_mut() else { return Ok(()) };
            for predicate in std::mem::take(predicates) {
                let scan = std::mem::replace(right.as_mut(), OneRow);
                **right = Filter {input: Box::new(scan), predicates: vec![predicate]};
            }
            Ok(())
        }
    }
    with_tables(|s| {
        let mut config = crate::select::default_optimizer();
        config.plan_rules.insert(0, &FilterOrders);
        let sql = "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer WHERE o.id=5 AND o.region=9";
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, positions } = source(&p) else { panic!("expected join") };
            assert_eq!(*positions, Some(vec![1, 0]));
            assert!(matches!(driver(plan), PrimaryKeySelection::Point(_)));
            assert_eq!(early_filters(join_root(plan)), 2);
            assert!(residuals(&p) == 0);
        });
        for target in ["b.id", "b.id, (SELECT 1)", "b.id, (SELECT b.id)"] {
            check_extension(s, &sql.replace("b.id FROM", &format!("{target} FROM")), &config);
        }
    });
}

#[test]
fn join_order_and_method_share_one_probe_estimate() {
    use optimizer::{cost::ProbeKind, plan::{JoinMethod, Source}};
    with_tables(|s| {
        query(s, "ANALYZE buyers").unwrap();
        query(s, "ANALYZE orders").unwrap();
        let sql = "SELECT o.id FROM orders o JOIN buyers b ON o.buyer=b.region";
        inspect(s, sql, |p| {
            let Source::Join { plan, positions } = source(&p) else { panic!("expected join") };
            assert_eq!(*positions, Some(vec![1, 0]));
            assert!(matches!(join_root(plan).method, JoinMethod::Index { .. }));
        });
        let mut config = crate::select::default_optimizer();
        config.probe_cost = |kind, rows| {
            let rows = rows.expect("both sides analyzed");
            if kind == ProbeKind::NestedLoop && rows.outer == 6. && rows.inner == 3. {
                1.
            } else {
                100.
            }
        };
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, positions } = source(&p) else { panic!("expected join") };
            assert_eq!(*positions, None);
            assert!(matches!(join_root(plan).method, JoinMethod::NestedLoop));
        });
    });
}

#[test]
fn index_rules_cannot_drop_columns_needed_by_the_query() {
    use optimizer::access::IndexSearch;
    use optimizer::plan::{AccessStrategy, Source};
    with_tables(|s| {
        let mut config = crate::select::default_optimizer();
        config.index_rules.insert(0, |filter, column| {
            let (rank, IndexSearch::Point(value)) = optimizer::path::equality(filter, column)? else {
                return None;
            };
            Some((rank, IndexSearch::CoveringPoint { column: column.id, value }))
        });
        for (sql, covered) in [
            ("SELECT id FROM orders WHERE buyer=2", true),
            ("SELECT region FROM orders WHERE buyer=2", false),
            ("SELECT id FROM orders WHERE buyer=2 AND region=9", false),
            ("SELECT id FROM orders WHERE buyer=1 ORDER BY region, id", false),
        ] {
            inspect_with(s, sql, &config, |p| {
                let Source::Scan { access: AccessStrategy::Index { value, .. }, .. } = source(&p) else {
                    panic!("expected a secondary lookup")
                };
                assert_eq!(matches!(value, IndexSearch::CoveringPoint { .. }), covered, "{sql}");
            });
            check_extension(s, sql, &config);
        }
    });
}

#[test]
fn secondary_ranges_compete_even_with_primary_bounds() {
    use optimizer::access::IndexSearch;
    use optimizer::{access::Rank, plan::{AccessStrategy, Source}};
    with_tables(|s| {
        query(s, "ANALYZE orders").unwrap();
        let mut config = crate::select::default_optimizer();
        config.index_rules = vec![|filter, column| {
            if !column.signed {
                return None;
            }
            let (lower, upper) = optimizer::access::signed_range(filter, column.id)?;
            Some((Rank::IndexRange, IndexSearch::SignedRange { lower, upper }))
        }];
        config.scan_cost = |e| if e.column.is_some() { 0. } else { 10. };
        for filter in ["buyer>1", "buyer>1 AND id>0", "buyer>1 AND id BETWEEN 1 AND 6"] {
            let sql = format!("SELECT id FROM orders WHERE {filter}");
            inspect_with(s, &sql, &config, |p| {
                assert!(matches!(source(&p), Source::Scan {
                    access: AccessStrategy::Index { value: IndexSearch::SignedRange { .. }, .. }, ..
                }), "{sql}");
            });
            check_extension(s, &sql, &config);
        }
    });
}

#[test]
fn pushdown_policy_controls_driver_estimates_and_probe_choice() {
    use optimizer::access::PrimaryKeySelection;
    use optimizer::{cost::ProbeKind, plan::{JoinMethod, Source}};
    with_tables(|s| {
        query(s, "ANALYZE buyers").unwrap();
        query(s, "ANALYZE orders").unwrap();
        let mut config = crate::select::default_optimizer();
        config.pushdown = |_, _| false;
        config.join_search = |inputs, _, _| {
            assert!(inputs.iter().all(|t| !t.point));
            Some(vec![1, 0])
        };
        config.probe_cost = |kind, rows| {
            let single = rows.unwrap().outer == 1.;
            match (kind, single) {
                (ProbeKind::NestedLoop, true) | (ProbeKind::Lookup, false) => 0.,
                _ => 10.,
            }
        };
        let sql = "SELECT o.id FROM buyers b JOIN orders o ON b.region=o.region WHERE o.id=5";
        inspect_with(s, sql, &config, |p| {
            let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
            assert!(matches!(driver(plan), PrimaryKeySelection::Full));
            assert_eq!(early_filters(join_root(plan)), 0);
            assert!(matches!(join_root(plan).method, JoinMethod::Lookup { .. }));
            assert_eq!(residuals(&p), 1);
        });
        check_extension(s, sql, &config);
        // The same veto applies to b.id=2 inferred through o.buyer=b.id.
        check_extension(s, "SELECT o.id FROM orders o JOIN buyers b ON o.buyer=b.id WHERE o.buyer=2", &config);

        // A driver is always physical relation zero, even when it was second in SQL.
        config.pushdown = |p, width| matches!(p, ::query::Predicate::Compare {
            left: ::query::Expr::Column(::query::ColumnRef::Column(v)), ..
        } if width == 1 && v.relation.0 == 0);
        config.join_search = |inputs, _, _| {
            assert!(inputs[1].point);
            Some(vec![1, 0])
        };
        let check_point = |p: Plan<'_>| {
            let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
            assert!(matches!(driver(plan), PrimaryKeySelection::Point(_)));
            assert!(matches!(join_root(plan).method, JoinMethod::NestedLoop));
        };
        inspect_with(s, sql, &config, check_point);
        config.join_search = |_, _, _| Some(vec![1, 0]);
        inspect_with(s, &sql.replace("o.id=5", "o.id>4 AND o.id<6"), &config, check_point);
    });
}

#[test]
fn tighter_integer_bounds_keep_strictness_and_null_semantics() {
    with_tables(|s| {
        for filter in [
            "buyer >= 1 AND buyer > 1 AND buyer <= 4 AND buyer < 3",
            "3 > buyer AND buyer <= 4 AND 1 < buyer AND buyer >= 1",
            "buyer > 0 AND buyer >= 2 AND buyer < 4 AND buyer <= 2",
        ] {
            let sql = format!("SELECT id FROM orders WHERE {filter}");
            inspect(s, &sql, |p| assert_eq!(residuals(&p), 2, "{sql}"));
            check(s, &sql, &[5]);
        }
        let sql = "SELECT id FROM orders WHERE id > 1 AND buyer > 1 AND id >= 1";
        inspect(s, sql, |p| assert_eq!(residuals(&p), 2));
        check(s, sql, &[5]);
        check(s, "SELECT id FROM orders WHERE id >= 2 AND id > 2 AND id <= 2", &[]);
    });
}

#[test]
fn equality_follows_inner_join_chains_in_either_direction() {
    use optimizer::{access::PrimaryKeySelection, plan::Source};
    with_tables(|s| {
        query(s, "CREATE TABLE shipments(id INT PRIMARY KEY, buyer INT)").unwrap();
        query(s, "INSERT INTO shipments VALUES (10,2),(11,3),(12,NULL)").unwrap();
        for sql in [
            "SELECT o.id FROM buyers b JOIN orders o ON b.id=o.buyer JOIN shipments s ON o.buyer=s.buyer WHERE s.buyer=2",
            "SELECT o.id FROM shipments s JOIN orders o ON o.buyer=s.buyer JOIN buyers b ON o.buyer=b.id WHERE 2=s.buyer",
        ] {
            inspect(s, sql, |p| {
                let Source::Join { plan, .. } = source(&p) else { panic!("expected join") };
                assert!(matches!(driver(plan), PrimaryKeySelection::Point(_)), "{sql}");
            });
            check(s, sql, &[5]);
        }
        let cycle = "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer
                     JOIN shipments s ON o.buyer=s.buyer AND s.buyer=b.id WHERE s.buyer=2";
        check(s, cycle, &[2]);
        check(s, "SELECT b.id FROM buyers b JOIN orders o ON b.id=o.buyer JOIN shipments s ON o.buyer=s.buyer WHERE s.buyer=2 AND b.id=1", &[]);
        check(s, "SELECT b.id FROM buyers b LEFT JOIN orders o ON b.id=o.buyer LEFT JOIN shipments s ON o.buyer=s.buyer AND s.buyer=2 WHERE o.id IS NULL", &[3]);
    });
}

#[test]
fn unique_point_skips_sort_only_for_a_complete_key() {
    with_tables(|s| {
        query(s, "CREATE UNIQUE INDEX order_pair ON orders(region, id)").unwrap();
        let many = "SELECT id FROM orders WHERE region=9 ORDER BY id DESC";
        inspect(s, many, |p| assert!(has_sort(&p)));
        check(s, many, &[5, 3]);
        query(s, "CREATE UNIQUE INDEX buyer_region ON buyers(region)").unwrap();
        let one = "SELECT id FROM buyers WHERE region=9 ORDER BY id DESC";
        let plan = explain(s, one);
        assert!(
            plan.contains("buyer_region") && !plan.contains("Sort"),
            "{plan}"
        );
        check(s, one, &[2]);
        check(
            s,
            "SELECT id FROM buyers WHERE region=11 ORDER BY id DESC",
            &[],
        );
        let range = "SELECT id FROM buyers WHERE region>=8 ORDER BY id DESC";
        inspect(s, range, |p| assert!(has_sort(&p)));
        check(s, range, &[2, 1]);

        // Sorting by a column outside the index forces a base row fetch.
        query(s, "CREATE TABLE items(id INT PRIMARY KEY, code INT, tag INT)").unwrap();
        query(s, "CREATE UNIQUE INDEX item_code ON items(code)").unwrap();
        query(s, "INSERT INTO items VALUES (2,12,NULL)").unwrap();
        let lookup = "SELECT id FROM items WHERE code=12 ORDER BY tag DESC";
        let plan = explain(s, lookup);
        assert!(
            plan.contains("item_code") && !plan.contains("Sort"),
            "{plan}"
        );
        check(s, lookup, &[2]);
    });
}

#[test]
fn distinct_requires_a_non_null_projected_key() {
    with_tables(|s| {
        query(
            s,
            "CREATE TABLE items(id INT PRIMARY KEY, code INT NOT NULL, tag INT, bucket INT NOT NULL)",
        )
        .unwrap();
        query(s, "CREATE UNIQUE INDEX item_code ON items(code)").unwrap();
        query(s, "CREATE UNIQUE INDEX item_tag ON items(tag)").unwrap();
        query(
            s,
            "INSERT INTO items VALUES (3,11,NULL,1),(2,12,NULL,1),(1,13,9,2)",
        )
        .unwrap();
        query(s, "CREATE UNIQUE INDEX item_bucket ON items(bucket) WHERE id=1").unwrap();
        check(s, "SELECT DISTINCT bucket FROM items ORDER BY bucket", &[1, 2]);
        for key in ["id", "code"] {
            let sql = format!("SELECT DISTINCT {key} FROM items");
            inspect(s, &sql, |p| assert!(!has_distinct(&p), "{sql}"));
            assert!(!explain(s, &sql).contains("Sort"));
        }
        let ordered = "SELECT DISTINCT code FROM items ORDER BY code DESC";
        inspect(s, ordered, |p| {
            assert!(!has_distinct(&p) && has_sort(&p))
        });
        check(s, ordered, &[13, 12, 11]);
        let nullable = "SELECT DISTINCT tag FROM items";
        inspect(s, nullable, |p| assert!(has_distinct(&p)));
        assert_eq!(query(s, nullable).unwrap().len(), 2);
        // NOT VALID leaves both old NULLs in place.
        query(
            s,
            "ALTER TABLE items ADD CONSTRAINT required_tag NOT NULL tag NOT VALID",
        )
        .unwrap();
        assert_eq!(query(s, nullable).unwrap().len(), 2);
        inspect(s, nullable, |p| assert!(has_distinct(&p)));
        let joined =
            "SELECT DISTINCT b.id FROM buyers b JOIN orders o ON o.buyer=b.id ORDER BY b.id";
        inspect(s, joined, |p| assert!(has_distinct(&p)));
        check(s, joined, &[1, 2]);
    });
}

#[test]
fn covering_cost_can_change_the_winner_without_pricing_a_heap_fetch() {
    with_tables(|s| {
        query(s, "INSERT INTO orders VALUES (7,9,1),(8,9,1),(9,9,1)").unwrap();
        query(s, "ANALYZE orders").unwrap();
        let covered = "SELECT id FROM orders WHERE buyer=2";
        let heap = "SELECT region FROM orders WHERE buyer=2";
        assert!(explain(s, covered).contains("INDEX ONLY LOOKUP"));
        assert!(explain(s, heap).contains("TABLE SCAN"));
        check(s, covered, &[5]);
        check(s, heap, &[9]);
    });
}

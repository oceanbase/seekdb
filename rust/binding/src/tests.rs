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

use sql_types::{
    IntegerType::{Signed, Unsigned},
    IntegerWidth::{Bits8, Bits24, Bits32, Bits64},
};
use super::*;
use crate::catalog::{Column, Table};
use crate::types::ScalarType;
use sql_types::cast::CastTarget;
use parser::{parse, ParseMode, Parsed, SqlMode, StackBounds};

use crate::namespace::LookupError;
use sql_error::{Diagnostic, SqlState};

fn diagnostic(error: &error::Error) -> &Diagnostic {
    error.downcast_ref().expect("expected SQL diagnostic")
}

fn missing_column(error: &error::Error, expected: &[u8], scope: ColumnScope) -> bool {
    matches!(error.downcast_ref(), Some(LookupError::UnknownColumn(name, at, _))
        if name == expected && *at == scope)
}

struct TestCatalog;

#[test]
fn native_binding_preserves_catalog_failures_for_reads_and_writes() {
    struct FailingCatalog;
    impl CatalogSnapshot for FailingCatalog {
        fn resolve_comparison(&self, op: Comparison, _: [sql_types::postgres::Builtin; 2]) -> error::Result<Comparison> {
            Ok(op)
        }

        fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
            names.iter().map(|_| Err(std::io::Error::other("catalog read failed").into())).collect()
        }
    }

    impl ParameterFacts for FailingCatalog {
        fn parameter(&self, index: usize) -> ParameterLookup { TestCatalog.parameter(index) }
        fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> { None }
    }

    let context = BindingContext::default();
    for sql in [b"SELECT id FROM db.tab".as_slice(), b"UPDATE db.tab SET id = 1"] {
        let parsed = parse_query(sql);
        let node = parsed.root();
        let error = if let Some(target) = write_target(node) {
            let settings = StatementContext { query: context, safe_updates: false };
            target.bind(node, sql, settings, &FailingCatalog).err()
        } else {
            bind_native_read(node, sql, context, &FailingCatalog).err()
        }.expect("catalog failure must stop binding");
        let cause = error.downcast::<std::io::Error>().expect("original catalog error");
        assert_eq!(cause.to_string(), "catalog read failed");
    }
}

#[test]
fn round_binds_scientific_literals_and_floating_division() {
    for sql in [
        b"SELECT ROUND(1e0/(1e0+id),8) FROM db.tab".as_slice(),
        b"SELECT round(1e0/(1e0+id),8) FROM db.tab",
    ] {
        let parsed = parse_query(sql);
        let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
            .unwrap()
            .expect("ROUND binds for both spellings");
        let Expr::Round { ty: Some(ty), .. } = &query.projection[0].expression else {
            panic!("expected ROUND expression");
        };
        assert!(ty.scalar == ScalarType::Float64);
        assert_eq!((ty.precision, ty.scale), (25, 8));
    }
}

#[test]
fn bound_table_retains_selected_leaf_ids_and_name_order() {
    let sql = b"SELECT id FROM tab PARTITION (PARENT,leaf,PARENT)";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let RangeTableEntry::Table(table) = &bound.relations[0] else {
        panic!("expected a base table");
    };
    let selection = table.partitions.as_deref().unwrap();
    assert_eq!(selection.ids, [81, 82]);
    assert_eq!(selection.names, [b"parent".to_vec(), b"leaf".to_vec(), b"parent".to_vec()]);
}

#[test]
fn accepts_generated_query_hint_after_the_host_enables_the_rowid() {
    const GENERATED: &[u8] = b"SELECT /*+ opt_param('hidden_column_visible', 'true') */`Id`, `body`, (`body` = _utf8mb4 X'7365636F6E64') as `_score` FROM `db`.`tab` WHERE `body` = _utf8mb4 X'7365636F6E64' ORDER BY `_score` DESC, `__pk_increment` LIMIT 10";
    struct Heap;
    impl CatalogSnapshot for Heap {
        fn resolve_comparison(&self, op: Comparison, _: [sql_types::postgres::Builtin; 2]) -> error::Result<Comparison> {
            Ok(op)
        }

        fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
            names.iter().map(|&name| {
                let RelationLookup::Table(mut table) = test_table(name) else {
                    return Ok(RelationLookup::Missing);
                };
                let mut body = table.columns[0].clone();
                body.id = 21;
                body.name = b"body".to_vec();
                body.ty.scalar = ScalarType::Varchar;
                body.ty.collation = 45;
                table.columns.push(body);
                table.columns[1].name = b"__pk_increment".to_vec();
                table.columns[1].visibility = ColumnVisibility::Hidden;
                Ok(RelationLookup::Table(table))
            }).collect()
        }

        fn generate_hybrid_query(&self, _: &Node) -> Option<Vec<u8>> {
            Some(GENERATED.to_vec())
        }
    }
    impl ParameterFacts for Heap {
        fn parameter(&self, index: usize) -> ParameterLookup { TestCatalog.parameter(index) }
        fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> { None }
    }
    let parsed = parse_query(GENERATED);
    let bind = |hidden_rowid_visible| {
        bind_query(
            parsed.root(), GENERATED,
            BindingContext { hidden_rowid_visible, ..BindingContext::default() },
            &Heap,
        ).unwrap()
    };
    assert!(bind(false).is_none());
    assert!(bind(true).is_some());
    let sql = b"SELECT h._score FROM HYBRID_SEARCH('db.tab', '{}') h";
    let parsed = parse_query(sql);
    let definitions = ViewDefinitions::new(SqlMode::default(), StackBounds { low: 0, high: usize::MAX });
    let context = BindingContext { view_definitions: Some(&definitions), ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &Heap).unwrap().unwrap();
    assert_eq!(query.projection[0].display_name.as_ref(), b"_score");
}

#[test]
fn snapshot_binding_keeps_each_explicit_source_expression() {
    let sql = b"SELECT v.id FROM (SELECT id FROM tab AS OF SNAPSHOT (@inner_scn + 1)) AS OF SNAPSHOT @outer_scn v";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let RangeTableEntry::Derived { snapshot, query, .. } = &query.relations[0] else {
        panic!("expected a derived source");
    };
    assert!(matches!(snapshot.as_deref(), Some(Expr::UserVariable(name)) if name == b"outer_scn"));
    let RangeTableEntry::Table(table) = &query.relations[0] else {
        panic!("expected an inner table");
    };
    let Some(Expr::Arithmetic(expression)) = table.snapshot.as_deref() else {
        panic!("expected the inner arithmetic expression");
    };
    assert!(matches!(&expression.left, Expr::UserVariable(name) if name == b"inner_scn"));
    assert!(matches!(expression.right, Expr::SignedInteger { value: 1, .. }));
}

#[test]
fn query_hints_preserve_name_conflicts_and_timeout_order() {
    let bind = |sql| {
        let parsed = parse_query(sql);
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
            .unwrap().map(|query| {
                (query.hints.name, query.hints.items.into_iter().filter_map(|hint| match hint {
                    options::QueryHint::Timeout(timeout) => Some(timeout),
                    options::QueryHint::AccessPath(_) => None,
                }).collect::<Vec<_>>())
            })
    };
    let (name, timeouts) = bind(
        b"SELECT /*+ QB_NAME(abcdefghijklmnopqrstuvwxyz) QUERY_TIMEOUT(400000) QB_NAME(q) QUERY_TIMEOUT(200000) */ 1",
    ).unwrap();
    assert_eq!(name, b"Q");
    assert_eq!(timeouts, [400000, 200000]);
    let (name, _) = bind(b"SELECT /*+ QB_NAME(q) QB_NAME(q) */ 1").unwrap();
    assert!(name.is_empty());
    assert!(bind(b"SELECT /*+ QB_NAME(q) LEADING(tab) */ 1 FROM tab").is_none());
}

#[test]
fn access_path_hints_preserve_qualified_names_prefix_and_order() {
    use options::QueryHint::{AccessPath, Timeout};
    let sql = b"SELECT /*+ QB_NAME(q) INDEX_DESC(@q db.s@inner n_idx -2) QUERY_TIMEOUT(400000) NO_USE_DAS(@abcdefghijklmnopqrstuvwxyz s) */ id FROM tab s";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let [AccessPath(index), Timeout(400000), AccessPath(das)] = query.hints.items.as_slice() else {
        panic!("expected the hints in source order");
    };
    assert!(index.kind == query::AccessPathKind::IndexDesc);
    assert_eq!(index.query_block, Some(b"Q".as_slice()));
    assert_eq!(index.table_query_block, Some(b"INNER".as_slice()));
    assert_eq!(index.schema, Some(b"db".as_slice()));
    assert_eq!(index.table, b"s");
    assert_eq!(index.index, Some((b"n_idx".as_slice(), -2)));
    assert!(das.kind == query::AccessPathKind::NoUseDas);
    assert_eq!(das.query_block, None);
    assert_eq!(das.index, None);
}

#[test]
fn table_index_hint_uses_the_first_clause_even_when_it_is_empty() {
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    for (sql, exclude, names) in [
        (b"SELECT id FROM tab FORCE INDEX(first_key) IGNORE INDEX(second_key)".as_slice(), false,
            [b"first_key".as_slice()].as_slice()),
        (b"SELECT id FROM tab IGNORE INDEX(first_key) USE INDEX(second_key)".as_slice(), true,
            [b"first_key".as_slice()].as_slice()),
        (b"SELECT id FROM tab USE INDEX() FORCE INDEX(second_key)".as_slice(), false, &[]),
    ] {
        let parsed = parse_query(sql);
        let query = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
        let RangeTableEntry::Table(table) = &query.relations[0] else {
            panic!("expected a named table");
        };
        let hints = table.index_hints.as_ref().unwrap();
        assert_eq!(hints.exclude, exclude);
        assert_eq!(hints.names, names);
    }
}

#[test]
fn vector_properties_preserve_numeric_array_elements_and_result_types() {
    use crate::types::ArrayElement;
    use crate::types::collection_column_type;

    let signed = collection_column_type(b"ARRAY(INT)");
    let unsigned = collection_column_type(b"ARRAY(INT UNSIGNED)");
    assert!(matches!(signed, Some(ScalarType::Array { element: ArrayElement::Integer(Signed(Bits32)), depth: 1 })));
    assert!(matches!(unsigned, Some(ScalarType::Array { element: ArrayElement::Integer(Unsigned(Bits32)), depth: 1 })));
    assert!(signed != unsigned);
    assert!(matches!(collection_column_type(b"ARRAY(ARRAY(FLOAT))"), Some(ScalarType::Array { element: ArrayElement::Float32, depth: 2 })));

    let sql = b"SELECT vector_dims(a) AS d,vector_norm(a) AS n FROM array_tab";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let dims = bound.projection[0].expression.scalar_type().unwrap();
    assert!(matches!(dims.scalar, ScalarType::Integer(Signed(Bits64))));
    assert_eq!((dims.nullable, dims.precision, dims.scale), (true, 20, 0));
    let norm = bound.projection[1].expression.scalar_type().unwrap();
    assert!(matches!(norm.scalar, ScalarType::Float64) && norm.nullable);
}

#[test]
fn array_calls_preserve_nested_shapes_and_bind_scalar_metadata() {
    use crate::types::ArrayElement;
    use crate::ArrayFunction;

    let sql = b"SELECT [[1,2],[3]] AS nested, array_length([[1,2],[3]]), \
        cardinality([[1,2],[3]]), array_sum(ARRAY(1,NULL,3)), array_sum(a), array_max(a) \
        FROM array_tab";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let ty = |index: usize| bound.projection[index].expression.scalar_type().unwrap();
    assert!(matches!(ty(0).scalar, ScalarType::Array {
        element: ArrayElement::Integer(Signed(Bits64)), depth: 2
    }));
    assert!(matches!(bound.projection[1].expression, Expr::ArrayCall {
        function: ArrayFunction::Length, ..
    }));
    assert!(matches!(bound.projection[2].expression, Expr::ArrayCall {
        function: ArrayFunction::Cardinality, ..
    }));
    assert!(matches!(ty(1).scalar, ScalarType::Integer(Unsigned(Bits32))));
    assert!(ty(1) == ty(2));
    assert!(matches!(ty(3).scalar, ScalarType::Integer(Signed(Bits64))));
    assert!(matches!(ty(4).scalar, ScalarType::Float64));
    assert!(matches!(ty(5).scalar, ScalarType::Float32));
    assert!(matches!(
        crate::types::collection_column_type(b"ARRAY(ARRAY(VARCHAR(10)))"),
        Some(ScalarType::Array { element: ArrayElement::Varchar(10), depth: 2 })
    ));
}

#[test]
fn array_access_binds_the_child_type_and_preserves_membership_order() {
    use crate::ArrayFunction;
    use crate::types::ArrayElement;

    let sql = b"SELECT element_at([[1,2],[3]],1) AS child, \
        element_at(element_at([[1,2],[3]],1),2) AS value_at, 3 = ANY([1,2,3])";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().unwrap();
    assert!(matches!(
        bound.projection[0].expression.scalar_type().unwrap().scalar,
        ScalarType::Array { element: ArrayElement::Integer(Signed(Bits64)), depth: 1 }
    ));
    assert!(matches!(
        bound.projection[1].expression.scalar_type().unwrap().scalar,
        ScalarType::Integer(Signed(Bits64))
    ));
    let Expr::ArrayCall { function: ArrayFunction::Membership, operands, .. } =
        &bound.projection[2].expression
    else {
        panic!("expected array membership");
    };
    assert!(matches!(operands.as_ref(), [
        Expr::SignedInteger { value: 3, .. },
        Expr::ArrayCall { function: ArrayFunction::Construct, .. },
    ]));
}

#[test]
fn nested_array_lambdas_bind_inner_body_and_outer_input_separately() {
    let sql = b"SELECT array_map((x,y) -> (array_map(y -> (y+1), x)), [[1],[2,3]], [4,5])";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().unwrap();
    let Expr::ArrayLambda { function: crate::LambdaFunction::Map, operands, .. } =
        &bound.projection[0].expression
    else {
        panic!("expected a bound outer array lambda");
    };
    let Expr::ArrayLambda { operands: inner, .. } = &operands[0] else {
        panic!("expected a bound inner array lambda");
    };
    let [Expr::Arithmetic(body), Expr::LambdaParameter(0)] = inner.as_ref() else {
        panic!("expected the enclosing array argument and the inner body");
    };
    assert!(matches!(body.left, Expr::LambdaParameter(0)));
    assert!(matches!(body.right, Expr::SignedInteger { value: 1, .. }));
}

#[test]
fn lambda_parameter_names_are_case_sensitive_and_duplicates_precede_arity() {
    let bind = |sql: &'static [u8]| {
        let syntax = parse_query(sql);
        bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog)
            .map(|query| query.is_some())
    };
    let sql = b"SELECT array_map((a,A) -> (a-A), [5], [2]), array_map(x -> (1), [1]), \
        array_map(x -> (CASE WHEN x>1 THEN x ELSE 0 END), [1,2])";
    let syntax = parse_query(sql);
    let query = bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().unwrap();
    let Expr::ArrayLambda { operands, .. } = &query.projection[0].expression else {
        panic!("expected a bound two-argument lambda");
    };
    let Expr::Arithmetic(body) = &operands[0] else { panic!("expected subtraction") };
    assert!(matches!(body.left, Expr::LambdaParameter(0)));
    assert!(matches!(body.right, Expr::LambdaParameter(1)));
    assert!(matches!(query.projection[1].expression.scalar_type().unwrap().scalar,
        ScalarType::Array { element: crate::types::ArrayElement::Integer(Signed(Bits64)), depth: 1 }));
    assert!(matches!(&query.projection[2].expression, Expr::ArrayLambda { operands, .. }
        if matches!(operands[0], Expr::Case(_))));
    assert!(matches!(
        bind(b"SELECT array_map((a,a) -> (a), [1])"),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
    ));
    assert!(matches!(
        bind(b"SELECT array_map((a,b) -> (a), [1])"),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
    ));
}

#[test]
fn array_agg_binds_distinct_and_its_own_ordering() {
    let sql = b"SELECT array_agg(DISTINCT a ORDER BY 1 DESC NULLS FIRST, a ASC) FROM array_tab";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let Expr::Aggregate(aggregate) = &bound.projection[0].expression else {
        panic!("expected a bound aggregate");
    };
    assert!(aggregate.function == AggregateFunction::ArrayAgg);
    assert!(aggregate.distinct);
    assert_eq!(aggregate.arguments.len(), 1);
    let [first, second] = aggregate.order.as_slice() else { panic!("expected two sort keys") };
    assert!(matches!(first.expression, Expr::SignedInteger { value: 1, .. }));
    assert!(first.descending && first.nulls_first);
    assert!(matches!(second.expression, Expr::Column(_)));
    assert!(!second.descending && second.nulls_first);
    assert!(matches!(aggregate.ty.unwrap().scalar, ScalarType::Array {
        element: crate::types::ArrayElement::Float32, depth: 2,
    }));
}

#[test]
fn vector_calls_bind_columns_in_scope_and_preserve_metric_and_array_operands() {
    let sql = b"SELECT vector_distance(t.v,[1,-2,0],MANHATTAN) AS d FROM vector_tab t ORDER BY d";
    let parsed = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let call = &bound.projection[0].expression;
    let Expr::VectorCall { function: VectorFunction::Distance, operands, .. } = call else {
        panic!("expected a bound vector distance");
    };
    let [column, array, metric] = operands.as_ref() else { panic!("expected the two arguments and metric") };
    assert!(matches!(column.scalar_type().unwrap().scalar, ScalarType::DenseVector(3)));
    assert!(matches!(array, Expr::ArrayCall { function: crate::ArrayFunction::Construct, operands, .. }
        if operands.len() == 3));
    assert!(matches!(metric, Expr::SignedInteger { value: 3, .. }));
    assert!(matches!(call.scalar_type().unwrap().scalar, ScalarType::Float64));
    assert!(matches!(bound.order[0].expression, Expr::OutputRef { index: OutputOrdinal(0), .. }));
}

#[test]
fn approximate_statement_binds_sort_and_parameter_diagnostics_at_their_own_phase() {
    use crate::vector::ApproximateSortStatus;
    let bind = |sql: &'static [u8]| {
        let parsed = parse_query(sql);
        let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
        bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap().approximate.unwrap()
    };
    let ordered = bind(b"SELECT l2_distance(v,[1,0,0]) AS d FROM vector_tab ORDER BY d APPROX LIMIT 1 PARAMETERS(ef_search=0040)");
    let sort = ordered.sort.unwrap();
    assert_eq!(sort.status, ApproximateSortStatus::Bound);
    assert!(sort.can_use_index);
    assert_eq!(ordered.options.unwrap().ef_search, Some(40));

    let bad_sort = bind(b"SELECT v FROM vector_tab ORDER BY l2_distance(v,v) APPROX LIMIT 1 PARAMETERS(refine_k=`2`)");
    let sort = bad_sort.sort.unwrap();
    assert_eq!(sort.status, ApproximateSortStatus::MissingConstant);
    assert_eq!(sort.operand_prefix, 2);
    assert_eq!(bad_sort.options, Err(VectorQueryOptionError::InvalidNumber));

    let exact = bind(b"SELECT v FROM vector_tab ORDER BY inner_product(v,[1,0,0]) APPROX LIMIT 1");
    let sort = exact.sort.unwrap();
    assert_eq!(sort.status, ApproximateSortStatus::Bound);
    assert!(!sort.can_use_index);
}

#[test]
fn approximate_query_options_preserve_value_spelling_and_first_error() {
    use VectorQueryOptionError as Error;

    let bind = |parameters| {
        let sql = format!(
            "SELECT id FROM tab ORDER BY l2_distance(v,[1,0,0]) APPROX LIMIT 1 PARAMETERS({parameters})"
        );
        let parsed = parse_query(sql.as_bytes());
        let query = parsed.root().as_query().unwrap();
        assert!(approximate_query_has_valid_shape(query));
        bind_vector_query_options(query)
    };
    assert_eq!(
        bind("EF_SEARCH=00040,refine_k=1.25,drop_ratio_search=1e-999,similarity=1"),
        Ok(VectorQueryOptions {
            ef_search: Some(40),
            refine_k: Some(1.25),
            drop_ratio_search: Some(0.0),
            similarity: Some(1.0),
        })
    );
    assert_eq!(bind("ef_search=1e1"), Err(Error::InvalidArgument));
    assert_eq!(bind("ef_search=40,EF_SEARCH=TRUE"), Err(Error::Duplicate));
    assert_eq!(bind("drop_ratio_search=.91,refine_k=nan"), Err(Error::DropRatioOutOfRange));
    assert_eq!(bind("refine_k=1e-999"), Err(Error::RefineKOutOfRange));
    assert_eq!(bind("refine_k=1e999"), Err(Error::InvalidNumber));
}

#[test]
fn approximate_query_shape_preserves_the_table_order_and_limit_requirement() {
    for (sql, expected) in [
        ("SELECT 1 ORDER BY 1 APPROX LIMIT 1", false),
        ("SELECT id FROM tab ORDER BY id APPROX", false),
        ("SELECT id FROM tab UNION SELECT id FROM tab ORDER BY id APPROX LIMIT 1", false),
        ("SELECT id FROM tab ORDER BY id APPROX LIMIT 0", true),
        ("SELECT id FROM tab APPROX LIMIT 1", true),
    ] {
        let parsed = parse_query(sql.as_bytes());
        assert_eq!(approximate_query_has_valid_shape(parsed.root().as_query().unwrap()), expected);
    }
}

#[test]
fn sampling_preserves_seed_validation_before_the_percentage_range() {
    fn sample(sql: &[u8]) -> Result<options::Sampling, options::SamplingError> {
        let parsed = parse_query(sql);
        let query = parsed.root().as_query().unwrap();
        let table = query.sources()[0].as_named_query_table().unwrap();
        options::bind_sampling(table.sampling.unwrap())
    }

    let Ok(bound) = sample(b"SELECT id FROM db.tab SAMPLE HYBRID INCR(0.000001) SEED(4294967296)") else {
        panic!("sample at the inclusive lower bound");
    };
    assert!(bound.method == parser::SampleMethod::Hybrid);
    assert!(bound.scope == parser::SampleScope::Incremental);
    assert_eq!(bound.percent, 0.000001);
    assert_eq!(bound.seed, Some(4294967296));
    assert!(bound.seed_outside_documented_range());
    assert!(matches!(
        sample(b"SELECT id FROM db.tab SAMPLE(100) SEED(9223372036854775808)"),
        Err(options::SamplingError::SeedOverflow)
    ));
    assert!(matches!(
        sample(b"SELECT id FROM db.tab SAMPLE(100) SEED(18446744073709551616)"),
        Err(options::SamplingError::InvalidSeed)
    ));
    assert!(matches!(
        sample(b"SELECT id FROM db.tab SAMPLE(100) SEED(0)"),
        Err(options::SamplingError::PercentageOutOfRange)
    ));
}

#[test]
fn load_set_cast_preserves_the_declaration_until_file_types_are_available() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=CAST(@field AS DECIMAL(0)), s=CAST(@field AS CHAR(1))",
    );
    let context = BindingContext { cast_default_collation: 46, ..BindingContext::default() };
    let mut assignments = statement.root().load_data_assignments().unwrap();
    let (_, value) = assignments.next().unwrap();
    let bound = bind_load_set_value(value, context, &TestCatalog).unwrap().unwrap();
    assert!(bound.scalar_type().is_none());
    assert!(matches!(
        bound,
        Expr::Cast {
            target: CastTarget::Decimal { ty, zero_precision: true },
            value,
            ..
        } if ty.precision() == 10 && ty.scale() == 0
            && matches!(value.as_ref(), Expr::UserVariable(name) if name == b"field")
    ));
    let (_, value) = assignments.next().unwrap();
    assert!(matches!(
        bind_load_set_value(value, context, &TestCatalog).unwrap(),
        Some(Expr::Cast {
            target: CastTarget::String { length: 1, .. },
            output: CastOutput::Deferred { collation: 46 },
            ..
        })
    ));
}

#[test]
fn load_set_arithmetic_keeps_file_variables_untyped() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=(@field+2)*3",
    );
    let (_, value) = statement.root().load_data_assignments().unwrap().next().unwrap();
    let Some(Expr::Arithmetic(product)) =
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap()
    else {
        panic!("expected file variable arithmetic");
    };
    assert!(matches!(product.operator, ArithmeticOperator::Multiply));
    assert!(product.ty.is_none());
    let Expr::Arithmetic(sum) = product.left else {
        panic!("expected nested sum");
    };
    assert!(matches!(sum.left, Expr::UserVariable(name) if name == b"field"));
    assert!(matches!(sum.right, Expr::SignedInteger { value: 2, .. }));
    assert!(matches!(product.right, Expr::SignedInteger { value: 3, .. }));
}

#[test]
fn load_source_resolves_row_counts_paths_and_local_duplicate_mode() {
    use parser::LoadDuplicate;

    let sql = parse_query(b"LOAD DATA INFILE '  , a , , b , ' INTO TABLE t IGNORE 18446744073709551615 ROWS");
    let source = BoundLoadSource::bind(sql.root(), || -> Result<bool, ()> {
        panic!("server files do not need a client capability")
    }).unwrap();
    assert_eq!(source.skip_rows, 0);
    assert!(matches!(source.paths, LoadPaths::ServerFiles(paths) if paths == [b"a", b"b"]));
    assert_eq!(source.filename, b"  , a , , b , ");

    let sql = parse_query(b"LOAD DATA INFILE ' a*,b ' INTO TABLE t IGNORE 7 ROWS");
    let source = BoundLoadSource::bind(sql.root(), || Ok::<_, ()>(false)).unwrap();
    assert!(matches!(source.paths, LoadPaths::ServerPattern(b"a*,b")));
    assert_eq!(source.skip_rows, 7);
    let sql = parse_query(b"LOAD DATA LOCAL INFILE ' a ' INTO TABLE t");
    let source = BoundLoadSource::bind(sql.root(), || Ok::<_, ()>(true)).unwrap();
    assert!(matches!(source.paths, LoadPaths::Client));
    assert!(source.duplicate == LoadDuplicate::Ignore);
    assert_eq!(source.filename, b" a ");

    let sql = parse_query(b"LOAD DATA LOCAL INFILE 'a,b' INTO TABLE t IGNORE 18446744073709551616 ROWS");
    assert!(matches!(BoundLoadSource::bind(sql.root(), || Err::<bool, _>(1)),
        Err(LoadSourceError::InvalidRowCount)));
    let sql = parse_query(b"LOAD DATA LOCAL INFILE 'a,b' INTO TABLE t");
    assert!(matches!(BoundLoadSource::bind(sql.root(), || Ok::<_, ()>(false)),
        Err(LoadSourceError::LocalDisabled)));
    assert!(matches!(BoundLoadSource::bind(sql.root(), || Ok::<_, ()>(true)),
        Err(LoadSourceError::MultipleClientFiles)));
}

#[test]
fn load_file_format_uses_final_delimiter_bytes_and_session_escape() {
    use parser::LoadFormatKind as Kind;
    let statement = parse_query(b"LOAD DATA INFILE 'a' INTO TABLE t FIELDS ESCAPED BY 'xx' ESCAPED BY X'21' OPTIONALLY ENCLOSED BY 'x' ENCLOSED BY 'y'");
    let format = LoadFileFormat::bind(statement.root(), true).unwrap();
    assert!(format.optionally_enclosed);
    assert!(!format.non_ascii);
    assert_eq!(format.separators, [(Kind::Escaped, vec![b'!']), (Kind::Enclosed, vec![b'y'])]);
    let statement = parse_query(b"LOAD DATA INFILE 'a' INTO TABLE t");
    assert_eq!(LoadFileFormat::bind(statement.root(), true).unwrap().separators, [(Kind::Escaped, vec![])]);
    assert!(LoadFileFormat::bind(statement.root(), false).unwrap().separators.is_empty());
    let statement = parse_query(b"LOAD DATA INFILE 'a' INTO TABLE t FIELDS ENCLOSED BY X'c3a9'");
    assert!(LoadFileFormat::bind(statement.root(), false).is_none());
}

#[test]
fn explicit_partitions_preserve_names_leaf_order_and_first_error() {
    let sql = parse_query(b"LOAD DATA INFILE 'in.csv' INTO TABLE t PARTITION (Sp1,P0,SP1,P1)");
    let nodes = sql.root().load_partitions().unwrap();
    let bound = crate::partition::bind_partition_selection(nodes, <[u8]>::to_ascii_lowercase, |name| match name {
        b"sp1" => Ok(vec![11]),
        b"p0" => Ok(vec![10, 11]),
        b"p1" => Ok(vec![12, 13]),
        _ => Err(()),
    }).unwrap();
    assert_eq!(bound.ids, [11, 10, 12, 13]);
    assert_eq!(bound.names, [b"sp1".as_slice(), b"p0", b"sp1", b"p1"]);

    let mut requests = Vec::new();
    let result = crate::partition::bind_partition_selection(nodes, <[u8]>::to_ascii_lowercase, |name| {
        requests.push(name.to_vec());
        if name == b"sp1" { Ok(vec![11]) } else { Err(1735) }
    });
    assert_eq!(result, Err((b"p0".to_vec(), 1735)));
    assert_eq!(requests, [b"sp1".as_slice(), b"p0"]);
}

#[test]
fn load_hints_keep_the_last_valid_value_and_each_warning() {
    let statement = parse_query(concat!(
        "LOAD DATA /*+ query_timeout(101) query_timeout(102) query_timeout(90) ",
        "parallel(3) parallel(auto) load_batch_size(5,'1M') load_batch_size(7) ",
        "log_level('INFO') log_level('invalid') log_level(disabled) ",
        "gather_optimizer_statistics no_gather_optimizer_statistics */ INFILE 'in.csv' INTO TABLE tab"
    ).as_bytes());
    let hints = bind_load_hints(statement.root().load_hints().unwrap(), 100, |level| {
        (level == b"INFO").then_some(()).ok_or(-1)
    });
    assert_eq!((hints.timeout, hints.parallel_threads, hints.batch_size), (90, 3, 7));
    assert_eq!(hints.log_level, Some(b"INFO".as_slice()));
    assert_eq!(hints.batch_buffer, Some(b"1M".as_slice()));
    assert!(hints.gather_statistics && hints.no_gather_statistics);
    assert!(matches!(hints.warnings.as_slice(), [
        LoadHintWarning::TimeoutTruncated, LoadHintWarning::TimeoutTruncated, LoadHintWarning::InvalidLogLevel(_)
    ]));
}

#[test]
fn load_numeric_signs_preserve_overflow_and_literal_boundaries() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab SET a=+@field,b=-(-(-(-@field))),\
          c=-9223372036854775808,d=-(9223372036854775808),e=-(-1.5e2)",
    );
    let mut values = statement.root().load_data_assignments().unwrap().map(|(_, node)| {
        bind_load_set_value(node, BindingContext::default(), &TestCatalog).unwrap().unwrap()
    });
    assert!(matches!(values.next(), Some(Expr::UserVariable(name)) if name == b"field"));
    let Some(Expr::Negate(outer)) = values.next() else { panic!("expected double negation") };
    assert!(matches!(*outer, Expr::Negate(inner)
        if matches!(inner.as_ref(), Expr::UserVariable(name) if name == b"field")));
    assert!(matches!(values.next(), Some(Expr::SignedInteger { value: i64::MIN, length: 20, .. })));
    assert!(matches!(values.next(), Some(Expr::Negate(inner))
        if matches!(*inner, Expr::UnsignedInteger { value, .. } if value == 1 << 63)));
    assert!(matches!(values.next(), Some(Expr::Literal(literal))
        if literal.form == LiteralForm::Double && literal.bytes.as_ref() == b"1.5e2"));
}

#[test]
fn load_set_bitwise_defers_coercion_until_file_types_are_available() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=(~@field >> 1)",
    );
    let (_, value) = statement.root().load_data_assignments().unwrap().next().unwrap();
    let Some(Expr::Bitwise { operator: BitwiseOperator::ShiftRight, operands, ty: None }) =
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap()
    else {
        panic!("expected a deferred shift");
    };
    let [Expr::Bitwise { operator: BitwiseOperator::Not, operands: negated, ty: None },
         Expr::SignedInteger { value: 1, .. }] = operands.as_ref()
    else {
        panic!("expected complement and shift count");
    };
    assert!(matches!(negated.as_ref(), [Expr::UserVariable(name)] if name == b"field"));
}

#[test]
fn load_set_case_binds_file_variable_conditions_and_implicit_else() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=CASE WHEN @field IS NULL THEN 3 WHEN @field <=> '10' THEN @field+1 END",
    );
    let (_, value) = statement.root().load_data_assignments().unwrap().next().unwrap();
    let Some(Expr::Case(case)) =
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap()
    else {
        panic!("expected a searched CASE");
    };
    assert!(case.operand.is_none() && case.ty.is_none());
    assert!(matches!(case.otherwise, Expr::Null));
    let [
        [Expr::Predicate(null_test), Expr::SignedInteger { value: 3, .. }],
        [Expr::Predicate(compare), Expr::Arithmetic(_)],
    ] = case.arms.as_slice()
    else {
        panic!("expected the two source arms in order");
    };
    assert!(matches!(null_test.as_ref(), Predicate::NullTest {
        operand: Expr::UserVariable(name), negated: false,
    } if name == b"field"));
    assert!(matches!(compare.as_ref(), Predicate::Compare {
        operator: Comparison::NullSafeEq, left: Expr::UserVariable(name), ..
    } if name == b"field"));
}

#[test]
fn load_set_logical_operands_preserve_order_and_negation() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=(@field AND TRUE) AND NOT @session",
    );
    let (_, value) = statement.root().load_data_assignments().unwrap().next().unwrap();
    let Some(Expr::Predicate(predicate)) =
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap()
    else {
        panic!("expected a logical expression");
    };
    let Predicate::Logical { operator: LogicalOperator::And, operands } = predicate.as_ref() else {
        panic!("expected conjunction");
    };
    let [Expr::UserVariable(name), Expr::Boolean(true), Expr::Predicate(negated)] =
        operands.as_slice()
    else {
        panic!("expected three operands in source order");
    };
    assert_eq!(name, b"field");
    assert!(matches!(negated.as_ref(), Predicate::Not(Expr::UserVariable(name)) if name == b"session"));
}

#[test]
fn load_set_membership_keeps_file_operands_and_null_list_elements() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET a=@field IN (10,NULL), b=@field NOT IN (2)",
    );
    let mut assignments = statement.root().load_data_assignments().unwrap();
    let (_, value) = assignments.next().unwrap();
    let Some(Expr::Predicate(predicate)) =
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap()
    else {
        panic!("expected a membership expression");
    };
    let Predicate::Membership {
        subject: Expr::UserVariable(name), values, negated: false, ..
    } = predicate.as_ref() else {
        panic!("expected a file variable and a list");
    };
    assert_eq!(name, b"field");
    assert!(matches!(values.as_slice(), [
        Expr::SignedInteger { value: 10, .. }, Expr::Null,
    ]));
    let (_, value) = assignments.next().unwrap();
    assert!(matches!(
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap(),
        Some(Expr::Predicate(predicate)) if matches!(predicate.as_ref(), Predicate::Compare {
            operator: Comparison::Ne,
            left: Expr::UserVariable(name),
            right: Expr::SignedInteger { value: 2, .. },
            ..
        } if name == b"field")
    ));
}

#[test]
fn load_set_between_keeps_the_three_operand_order() {
    let statement = parse_query(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id,@field) SET n=@field NOT BETWEEN 10 AND @limit",
    );
    let (_, value) = statement.root().load_data_assignments().unwrap().next().unwrap();
    assert!(matches!(
        bind_load_set_value(value, BindingContext::default(), &TestCatalog).unwrap(),
        Some(Expr::Predicate(predicate)) if matches!(predicate.as_ref(), Predicate::Between {
            subject: Expr::UserVariable(field),
            lower: Expr::SignedInteger { value: 10, .. },
            upper: Expr::UserVariable(limit),
            negated: true,
            ..
        } if field == b"field" && limit == b"limit")
    ));
}

#[test]
fn load_data_binds_input_positions_and_reports_the_first_bad_field() {
    struct Names;
    impl LoadNames for Names {
        fn find_column(&self, name: &[u8]) -> Option<LoadColumnIdentity> {
            match name.to_ascii_lowercase().as_slice() {
                b"id" => Some(LoadColumnIdentity { id: 1, hidden: false, generated: false }),
                b"virtual_value" => Some(LoadColumnIdentity { id: 2, hidden: false, generated: true }),
                b"invisible_value" => Some(LoadColumnIdentity { id: 3, hidden: false, generated: false }),
                b"gross amount" => Some(LoadColumnIdentity { id: 5, hidden: false, generated: false }),
                _ => None,
            }
        }

        fn fold_qualifier(&self, name: &[u8]) -> Vec<u8> {
            name.to_ascii_lowercase()
        }

        fn qualifier_matches(&self, qualifier: &[u8], schema: &[u8]) -> bool {
            qualifier.eq_ignore_ascii_case(schema)
        }
    }
    let columns = [
        LoadColumn { id: 1, name: b"id", hidden: false, invisible: false,
            virtual_generated: false },
        LoadColumn { id: 2, name: b"virtual_value", hidden: false, invisible: false,
            virtual_generated: true },
        LoadColumn { id: 3, name: b"invisible_value", hidden: false, invisible: true,
            virtual_generated: false },
        LoadColumn { id: 4, name: b"stored_value", hidden: false, invisible: false,
            virtual_generated: false },
    ];
    let scope = LoadFieldScope { qualifier: b"db", lowercase_qualifiers: true, include_hidden: false };
    let check = |sql: &[u8], expected| {
        let parsed = parse_query(sql);
        let inputs = parsed.root().load_data_input_fields().unwrap();
        assert_eq!(bind_load_fields(inputs, scope, &columns, &Names), expected);
    };
    check(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab",
        Ok(vec![
            BoundLoadField::Column { id: 1, name: b"id" },
            BoundLoadField::Ignored,
            BoundLoadField::Column { id: 4, name: b"stored_value" },
        ]),
    );
    check(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (@record, DB.id, invisible_value)",
        Ok(vec![
            BoundLoadField::Variable(b"record"),
            BoundLoadField::Column { id: 1, name: b"id" },
            BoundLoadField::Column { id: 3, name: b"invisible_value" },
        ]),
    );
    check(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (`Gross Amount`)",
        Ok(vec![BoundLoadField::Column { id: 5, name: b"Gross Amount" }]),
    );
    check(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (id, ID, missing)",
        Err(LoadFieldError::DuplicateColumn(b"ID")),
    );
    check(
        b"LOAD DATA INFILE 'in.csv' INTO TABLE tab (TAB.id, missing)",
        Err(LoadFieldError::UnknownQualifiedColumn(b"tab.id".to_vec())),
    );
    let set_scope = LoadFieldScope { qualifier: b"tab", ..scope };
    let statement = parse_query(b"LOAD DATA INFILE 'in.csv' INTO TABLE tab SET TAB.id=1, db.tab.id=2, virtual_value=3");
    let mut targets = statement.root().load_data_assignments().unwrap().map(|(target, _)| {
        bind_load_assignment_target(target, set_scope, &Names)
    });
    assert_eq!(targets.next(), Some(Ok(BoundLoadColumn { id: 1, name: b"id" })));
    assert_eq!(targets.next(), Some(Err(LoadFieldError::UnknownQualifiedColumn(b"db.tab.id".to_vec()))));
    assert_eq!(targets.next(), Some(Err(LoadFieldError::GeneratedAssignment(b"virtual_value"))));
}

#[test]
fn view_binding_checks_parameter_and_variable_uses_in_resolution_order() {
    let context = BindingContext { view_definition: true, ..BindingContext::default() };
    for sql in [
        b"SELECT ?".as_slice(),
        b"SELECT EXISTS(SELECT ?)",
        b"SELECT @value",
        b"SELECT @@sql_mode",
        b"SELECT ? AS value, missing FROM db.tab",
        b"SELECT id FROM db.tab ORDER BY ?",
    ] {
        let parsed = parse_query(sql);
        assert!(matches!(
            bind_query(parsed.root(), sql, context, &TestCatalog),
            Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
        ), "{}", String::from_utf8_lossy(sql));
    }

    let sql = b"SELECT missing, ? FROM db.tab";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, context, &TestCatalog),
        Err(e) if missing_column(&e, b"missing", ColumnScope::FieldList)
    ));

    let sql = b"SELECT '?' AS spelling LIMIT ?";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    assert!(matches!(bound.projection[0].expression, Expr::Literal(_)));
    assert!(matches!(bound.limit.unwrap().count.expression, Expr::Parameter(_)));

    let sql = b"SELECT ?";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
    assert!(matches!(bound.projection[0].expression, Expr::Parameter(_)));
}

#[test]
fn stored_views_bind_in_their_own_scope_and_reject_cycles() {
    struct ViewCatalog;

    impl CatalogSnapshot for ViewCatalog {
        fn resolve_comparison(&self, op: Comparison, _: [sql_types::postgres::Builtin; 2]) -> error::Result<Comparison> {
            Ok(op)
        }

        fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
            names.iter().map(|name| {
                let (id, definition): (_, &[u8]) = match (name.schema, name.name) {
                    (b"db", b"v") => (915, b"SELECT id FROM tab"),
                    (b"db", b"v_cycle") => (916, b"SELECT id FROM v_cycle"),
                    (b"db", b"v_hybrid") => (917, b"select /*+ OPT_PARAM('HIDDEN_COLUMN_VISIBLE' 'true') */`h`.`id` AS `id` from (select `db`.`tab`.`id` AS `id`,1 AS `_score` from `db`.`tab` limit 10) `h`"),
                    _ => return Ok(RelationLookup::Missing),
                };
                Ok(RelationLookup::View(crate::catalog::View {
                    id: Oid(id), version: NonZeroU64::MIN, definition: definition.to_vec(),
                }))
            }).collect()
        }

        fn read_view_tables(
            &self, names: &[TableName<'_>], _include_hidden_rowid: bool,
        ) -> Vec<error::Result<RelationLookup>> {
            names.iter().map(|name| {
                if name.name == b"tab" {
                    Ok(test_table(*name))
                } else {
                    self.read_tables(&[*name]).pop().expect("one table lookup")
                }
            }).collect()
        }
    }

    impl ParameterFacts for ViewCatalog {
        fn parameter(&self, index: usize) -> ParameterLookup {
            TestCatalog.parameter(index)
        }

        fn projection_template(&self, _projection: &Node) -> Option<ProjectionTemplate> {
            None
        }
    }

    let definitions = ViewDefinitions::new(
        SqlMode::default(), StackBounds { low: 0, high: usize::MAX },
    );
    let context = BindingContext { view_definitions: Some(&definitions), ..BindingContext::default() };
    let sql = b"WITH tab AS (SELECT 99 AS id) SELECT x.id,y.id FROM db.v x JOIN db.v y ON x.id=y.id";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, context, &ViewCatalog).ok().flatten().expect("stored views bind");
    let [
        RangeTableEntry::View { table: left, query: left_definition },
        RangeTableEntry::View { table: right, query: right_definition },
    ] = bound.relations.as_slice() else {
        panic!("the query has two independent view references");
    };
    assert_eq!((left.id, right.id), (Oid(915), Oid(915)));
    for definition in [left_definition, right_definition] {
        assert!(matches!(&definition.relations[..], [RangeTableEntry::Table(table)] if table.id == Oid(910)));
    }
    assert!(bound.projection.iter().all(|output| output.expression.scalar_type().unwrap().nullable));

    let creating_view = Some(TableName { schema_explicit: true, schema: b"db", name: b"v" });
    assert!(matches!(bind_query(parsed.root(), sql, BindingContext { creating_view, ..context }, &ViewCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED && diagnostic(&e).table.as_deref() == Some("v")));
    let creating_view = Some(TableName { schema_explicit: true, schema: b"other", name: b"v" });
    assert!(bind_query(parsed.root(), sql, BindingContext { creating_view, ..context }, &ViewCatalog)
        .ok().flatten().is_some());

    let sql = b"SELECT id FROM db.v_cycle";
    let parsed = parse_query(sql);
    assert!(matches!(bind_query(parsed.root(), sql, context, &ViewCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
            && diagnostic(&e).table.as_deref() == Some("v_cycle")));

    let sql = b"SELECT id FROM db.v_hybrid";
    let parsed = parse_query(sql);
    assert!(bind_query(parsed.root(), sql, context, &ViewCatalog).unwrap().is_none());
    let context = BindingContext { allow_stored_rowid_hint: true, ..context };
    let bound = bind_query(parsed.root(), sql, context, &ViewCatalog).unwrap().expect("stored hint binds");
    let [RangeTableEntry::View { query: definition, .. }] = &bound.relations[..] else {
        panic!("expected a stored view");
    };
    assert!(definition.hints.enable_hidden_rowid);
}

#[test]
fn values_source_checks_every_row_and_the_column_limit() {
    for (sql, limit, supported) in [
        ("SELECT v.* FROM (VALUES ROW(1,2), ROW(3,4)) AS v", 2, true),
        ("SELECT v.* FROM (VALUES ROW(1,2), ROW(3,4)) AS v", 1, false),
        ("SELECT v.* FROM (VALUES ROW(1,2), ROW(3)) AS v", 2, false),
        ("SELECT v.* FROM (VALUES ROW(1), ROW(2,3)) AS v", 2, false),
    ] {
        let parsed = parse_query(sql.as_bytes());
        let context = BindingContext { values_source_max_columns: limit, ..BindingContext::default() };
        let query = bind_native_read(parsed.root(), sql.as_bytes(), context, &TestCatalog).unwrap();
        assert_eq!(query.is_some(), supported, "{sql}");
    }
}

#[test]
fn insert_reports_width_errors_after_the_valid_prefix() {
    let context = || StatementContext { query: BindingContext::default(), safe_updates: false };
    for (sql, prefix) in [
        ("INSERT INTO db.tab(id) VALUES(1),(2,3),(4)", 1),
        ("INSERT INTO db.tab(id,secret) VALUES(1)", 0),
        ("INSERT INTO db.tab VALUES(),(2)", 1),
        ("INSERT INTO db.tab VALUES(1),()", 1),
    ] {
        let parsed = parse_query(sql.as_bytes());
        let Some(BoundStatement::Insert(insert)) =
            bind_statement(parsed.root(), sql.as_bytes(), context(), &TestCatalog).unwrap()
        else {
            panic!("expected insert for {sql}");
        };
        let Some(BoundInsertSource::Rows(rows)) = insert.source else { panic!("expected rows") };
        assert_eq!(rows.rows.len(), prefix + 1);
        let InsertRow::Error { error, .. } = &rows.rows[prefix] else { panic!("expected width error") };
        assert_eq!(diagnostic(error).state, SqlState::SYNTAX_ERROR);
    }

    let sql = b"INSERT INTO db.tab VALUES(),()";
    let parsed = parse_query(sql);
    let target = write_target(parsed.root()).unwrap();
    let Some(query::BoundWrite::Insert(rows)) =
        target.bind(parsed.root(), sql, context(), &TestCatalog).unwrap()
    else {
        panic!("default rows should bind");
    };
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(Vec::is_empty));
}

#[test]
fn values_query_exposes_integer_rows_and_ordinal_column_names() {
    let sql = b"SELECT v.* FROM (VALUES ROW(1,2), ROW(3,4)) AS v";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().expect("integer VALUES source binds");
    let RangeTableEntry::Derived { query, .. } = &bound.relations[0] else { panic!("expected derived source") };
    let RangeTableEntry::Values { column_types, cells, .. } = &query.relations[0] else { panic!("expected VALUES") };
    assert_eq!(column_types.iter().map(|column| column.ty.precision).collect::<Vec<_>>(), [20, 20]);
    assert!(bound.projection.iter().all(|p| p.expression.scalar_type().unwrap().precision == 20));
    assert_eq!(cells.iter().map(|cell| match cell {
        Expr::SignedInteger { value, .. } => *value,
        _ => panic!("expected integer"),
    }).collect::<Vec<_>>(), [1, 2, 3, 4]);
    let names: Vec<&[u8]> = bound.projection.iter().map(|item| item.display_name.as_ref()).collect();
    assert_eq!(names, [b"column_0", b"column_1"]);
}

#[test]
fn generated_source_names_skip_visible_aliases_and_share_the_supplied_sequence() {
    use crate::sources::GeneratedSourceKind;

    let (id, function) = GeneratedSourceKind::Function.allocate(0, |candidate| {
        candidate.eq_ignore_ascii_case(b"func_table1")
    }).unwrap();
    assert_eq!((id, function.as_slice()), (2, b"FUNC_TABLE2".as_slice()));

    let (id, values) = GeneratedSourceKind::Values.allocate(id, |_| false).unwrap();
    assert_eq!((id, values.as_slice()), (3, b"VALUES_TABLE3".as_slice()));
    assert!(GeneratedSourceKind::View.allocate(i64::MAX, |_| false).is_none());
}

#[test]
fn implicit_generator_names_follow_preceding_values_and_skip_alias_collisions() {
    let sql = b"WITH c AS (VALUES ROW(1)) SELECT FUNC_TABLE3.* FROM c AS FUNC_TABLE2, TABLE(GENERATOR(2))";
    let parsed = parse_query(sql);
    let sequence = std::cell::Cell::new(0);
    let context = BindingContext { generated_source_sequence: Some(&sequence), ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog)
        .unwrap().expect("implicit function table binds after allocating its name");
    assert!(matches!(&query.relations[1],
        RangeTableEntry::Generator { alias, generated_id: Some(3), .. } if alias.as_ref() == b"FUNC_TABLE3"));
    assert_eq!(query.projection[0].display_name.as_ref(), b"COLUMN_VALUE");
    assert_eq!(sequence.get(), 3);
}

#[test]
fn literal_union_passes_its_allocated_name_to_the_optimizer_adapter() {
    let sql = b"SELECT 1 AS n UNION ALL SELECT 2";
    let parsed = parse_query(sql);
    let sequence = std::cell::Cell::new(4);
    let context = BindingContext { generated_source_sequence: Some(&sequence), ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog)
        .unwrap().expect("literal union binds");
    let SetInput::Values { rows, generated } = query.set.unwrap().input else { panic!("expected VALUES rows") };
    assert_eq!(rows.len(), 2);
    assert_eq!(generated, Some((5, b"VALUES_TABLE5".to_vec())));
    assert_eq!(sequence.get(), 5);
}

#[test]
fn generator_table_exposes_column_value_through_star_only() {
    let sql = b"SELECT g.* FROM TABLE(GENERATOR(3)) g";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().expect("generator source binds");
    assert!(matches!(query.relations[0], RangeTableEntry::Generator { .. }));
    assert_eq!(query.projection[0].display_name.as_ref(), b"COLUMN_VALUE");
    let sql = b"SELECT g.COLUMN_VALUE FROM TABLE(GENERATOR(3)) g";
    let parsed = parse_query(sql);
    assert!(matches!(bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if LookupError::missing(&e).is_some()));
    let sql = b"SELECT g.* FROM TABLE(GeNeRaToR(3)) g ORDER BY g.COLUMN_VALUE DESC";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().expect("qualified generated output can be sorted after star expansion");
    assert!(matches!(query.relations[0], RangeTableEntry::Generator { name: b"GeNeRaToR", .. }));
    assert!(query.order[0].descending);
}

#[test]
fn generator_binds_numeric_literals_and_parameters_at_prepare() {
    let bind_argument = |sql: &[u8]| {
        let parsed = parse_query(sql);
        let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
            .unwrap().unwrap();
        let RangeTableEntry::Generator { argument, .. } = &query.relations[0] else {
            panic!("expected a bound generator source");
        };
        argument.clone()
    };
    let decimal = bind_argument(b"SELECT g.* FROM TABLE(GENERATOR(2.50)) g");
    assert!(matches!(decimal, Expr::Literal(literal) if literal.bytes.as_ref() == b"2.50"));
    let integer = bind_argument(b"SELECT g.* FROM TABLE(GENERATOR(-1)) g");
    assert!(matches!(integer, Expr::SignedInteger { value: -1, .. }));
    let parameter = bind_argument(b"SELECT g.* FROM TABLE(GENERATOR(?)) g");
    assert!(matches!(parameter, Expr::Parameter(BoundParameter::Prepare { index: 0, .. })));
}

#[test]
fn json_table_exposes_ordinality_and_value_columns_in_the_query_scope() {
    let sql = b"SELECT j.pos,j.x+1 FROM JSON_TABLE('[1]','$[*]' COLUMNS(        pos FOR ORDINALITY,NESTED PATH '$' COLUMNS(x INT PATH '$'))) j";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().unwrap();
    let RangeTableEntry::JsonTable(source) = &query.relations[0] else {
        panic!("expected a bound JSON table source");
    };
    assert_eq!(source.name, b"j");
    assert_eq!(source.columns.len(), 3);
    assert!(matches!(query.projection[0].expression.scalar_type().unwrap().scalar,
        ScalarType::Integer(Signed(Bits64))));
    let Expr::Arithmetic(expression) = &query.projection[1].expression else {
        panic!("expected a bound expression over a JSON_TABLE column");
    };
    assert!(matches!(expression.left,
        Expr::Column(ColumnRef::Column(column)) if column.identity == ColumnIdentity::Output(OutputOrdinal(1))));
}

#[test]
fn json_table_layout_keeps_nested_paths_and_output_ordinals_in_source_order() {
    let sql = b"SELECT * FROM JSON_TABLE('[1]', '$[*]' COLUMNS(\
        first_col FOR ORDINALITY, NESTED PATH '$' COLUMNS(\
        value_col INT PATH '$', NESTED PATH '$' COLUMNS(deep_col FOR ORDINALITY)),\
        tail_col INT PATH '$')) j";
    let parsed = parse_query(sql);
    let table = &parsed.root().as_query().unwrap().sources()[0];
    let columns = crate::sources::bind_json_table_columns(table, <[u8]>::eq_ignore_ascii_case);
    let layout: Vec<_> = columns.iter().map(|column| {
        (column.id, column.parent, column.output, column.end, column.kind == parser::JsonColumnKind::Nested)
    }).collect();
    assert_eq!(layout, [
        (1, 0, 0, 1, false), (2, 0, 1, 5, true), (3, 2, 1, 3, false),
        (4, 2, 2, 5, true), (5, 4, 2, 5, false), (6, 0, 3, 6, false),
    ]);
    assert_eq!(&sql[columns[1].source.clone()], b"'$'");
    assert!(columns[1].ty.is_none());
    assert!(matches!(columns[2].ty.unwrap().scalar, ScalarType::Integer(Signed(Bits32))));
}

#[test]
fn json_table_marks_duplicate_nested_names_and_quoted_names_with_trailing_space() {
    let parsed = parse_query(b"SELECT * FROM JSON_TABLE('[1]', '$[*]' COLUMNS(        a FOR ORDINALITY, NESTED PATH '$' COLUMNS(`A` INT PATH '$', `bad ` INT PATH '$'))) j");
    let table = &parsed.root().as_query().unwrap().sources()[0];
    let columns = crate::sources::bind_json_table_columns(table, <[u8]>::eq_ignore_ascii_case);
    assert!(columns[2].name_quoted);
    assert!(matches!(columns[2].name_status, crate::sources::JsonTableName::Duplicate));
    assert!(matches!(columns[3].name_status, crate::sources::JsonTableName::TrailingSpace));
}

#[test]
fn map_components_bind_key_type_and_preserve_nested_value_shape() {
    use crate::types::ArrayElement;
    assert!(matches!(
        crate::types::collection_column_type(b"MAP(VARCHAR(10), ARRAY(ARRAY(INT)))"),
        Some(ScalarType::Map { key: ArrayElement::Varchar(10),
            value: ArrayElement::Integer(Signed(Bits32)), value_depth: 3 })
    ));
    let sql = b"SELECT map_keys(MAP('a',[1,2],'b',[3])),map_values(MAP('a',[1,2],'b',[3]))";
    let syntax = parse_query(sql);
    let query = bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
    assert!(matches!(query.projection[0].expression.scalar_type().unwrap().scalar,
        ScalarType::Array { element: ArrayElement::Varchar(262_144), depth: 1 }));
    assert!(matches!(query.projection[1].expression.scalar_type().unwrap().scalar,
        ScalarType::Array { element: ArrayElement::Integer(Signed(Bits64)), depth: 2 }));
    let sql = b"SELECT MAP(1,2,3)";
    let syntax = parse_query(sql);
    assert!(matches!(bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED));
}

#[test]
fn unnest_binds_left_sources_and_exposes_nullable_element_columns() {
    let sql = b"SELECT u.first,u.second FROM array_tab t,UNNEST(t.a,[1,2]) AS u(first,second)";
    let syntax = parse_query(sql);
    let context = BindingContext { default_schema: b"db", ..BindingContext::default() };
    let query = bind_query(syntax.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let RangeTableEntry::Unnest { name, columns } = &query.relations[1] else {
        panic!("expected a bound UNNEST relation");
    };
    assert_eq!(*name, b"u");
    assert_eq!(columns.len(), 2);
    assert!(matches!(&columns[0].1, Expr::Column(ColumnRef::Column(value)) if value.relation.0 == 0));
    assert!(matches!(query.projection[0].expression.scalar_type(), Some(ty)
        if ty.scalar == ScalarType::Float32 && ty.nullable));
    assert!(matches!(query.projection[1].expression.scalar_type(), Some(ty)
        if ty.scalar == ScalarType::Integer(Signed(Bits64)) && ty.nullable));
}

#[test]
fn unnest_duplicate_names_do_not_bind_to_the_first_argument() {
    let sql = b"SELECT unnest FROM UNNEST([1],[2])";
    let syntax = parse_query(sql);
    assert!(matches!(
        bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog),
        Ok(None)
    ));
}

#[test]
fn unnest_matches_column_names_to_arguments_and_rejects_partial_aliases() {
    for (sql, name, columns) in [
        ("SELECT * FROM UNNEST([1],[2])", "unnest", ["unnest","unnest"]),
        ("SELECT * FROM UNNEST([1],[2]) AS u(`A B`,x)", "u", ["A B","x"]),
    ] {
        let parsed = parse_query(sql.as_bytes());
        let table = parsed.root().as_query().unwrap().sources()[0].as_unnest_table().unwrap();
        let bound = crate::sources::BoundUnnest::bind(table).unwrap();
        assert_eq!(bound.name(), name.as_bytes());
        assert_eq!(bound.columns().map(|(_, name)| name).collect::<Vec<_>>(), columns.map(str::as_bytes));
    }
    let parsed = parse_query(b"SELECT * FROM UNNEST(missing,1) AS u(a)");
    let table = parsed.root().as_query().unwrap().sources()[0].as_unnest_table().unwrap();
    assert!(crate::sources::BoundUnnest::bind(table).is_none());
}

#[test]
fn values_columns_take_the_type_from_the_first_non_null_cell() {
    let sql = b"VALUES ROW(NULL,2),ROW(14,NULL),ROW(NULL,33)";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().expect("nullable VALUES binds");
    let RangeTableEntry::Values { column_types, .. } = &query.relations[0] else { panic!("expected VALUES") };
    let outputs: Vec<_> = column_types.iter().map(|column| (column.type_cell, column.ty.nullable)).collect();
    assert_eq!(outputs, [(2, true), (1, true)]);
}

#[test]
fn values_string_columns_expose_the_longest_character_length() {
    let sql = "SELECT v.* FROM (VALUES ROW(1,'中文'),ROW(12,'abcde')) AS v".as_bytes();
    let parsed = parse_query(sql);
    let context = BindingContext { connection_collation: 45, utf8_connection: true, ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().expect("string VALUES binds");
    let ty = query.projection[1].expression.scalar_type().expect("character column");
    assert!(matches!(ty.scalar, crate::types::ScalarType::Varchar));
    assert_eq!((ty.length, ty.collation), (5, 45));
}

#[test]
fn values_rows_with_different_literal_widths_bind_named_and_positional_sort_keys() {
    let sql = b"VALUES ROW(2,100),ROW(19,1),ROW(3,6) ORDER BY column_1,1 DESC LIMIT 1";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().expect("ordered VALUES binds");
    assert_eq!(query.projection.len(), 2);
    assert!(query.projection.iter().all(|output| output.expression.scalar_type().unwrap().precision == 20));
    assert_eq!(query.order.len(), 2);
    assert!(!query.order[0].descending && query.order[1].descending);
    assert!(query.limit.is_some());
}

#[test]
fn substring_of_a_bound_column_preserves_collation_and_derives_projection_width() {
    let sql = b"SELECT SUBSTR(s,1,2),SUBSTRING(s,3),SUBSTR(s,0,1),SUBSTR(s,11,2),SUBSTR(s,1,0) \
                FROM (SELECT CAST(id AS CHAR(10)) AS s FROM db.tab) d";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .ok().flatten().expect("substring column projections bind");
    let RangeTableEntry::Derived { query: source, .. } = &query.relations[0] else { panic!("derived source") };
    let input = source.projection[0].expression.scalar_type().unwrap();
    assert_eq!(query.projection.len(), 5);
    for (projection, length) in query.projection.iter().zip([2, 8, 10, 0, 0]) {
        let ty = projection.expression.scalar_type().unwrap();
        assert!(ty.scalar == ScalarType::Varchar);
        assert_eq!((ty.length, ty.collation, ty.nullable), (length, input.collation, input.nullable));
    }
}

#[test]
fn bind_temporal_literals_with_an_explicit_value_converter() {
    struct Converter;

    impl TemporalConverter for Converter {
        fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError> {
            match (kind, text) {
                (TemporalKind::Date, b"2024-02-29") => Ok(TemporalValue::Valid { value: 19782, scale: 0 }),
                (TemporalKind::MysqlDate, b"2024-02-29") => Ok(TemporalValue::Valid { value: 1036381, scale: 0 }),
                (TemporalKind::Time, b"-02:03:04.12") => Ok(TemporalValue::Valid { value: -7384120000, scale: 2 }),
                (TemporalKind::Date, b"2026-02-29") => Ok(TemporalValue::Invalid),
                _ => Err(TemporalConversionError::System(-4013)),
            }
        }
    }

    let sql = b"SELECT DATE '2024-02-29', CAST(TIME '-02:03:04.12' AS CHAR)";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::INVALID_DATETIME_FORMAT
    ));
    let context = BindingContext { temporal_converter: Some(&Converter), ..BindingContext::default() };
    for (mysql_dates, scalar) in [(false, ScalarType::Date), (true, ScalarType::MysqlDate)] {
        let context = BindingContext { mysql_dates, ..context };
        let query = bind_query(parsed.root(), sql, context, &TestCatalog).ok().flatten().expect("bind temporal values");
        assert!(matches!(query.projection[0].expression.scalar_type(), Some(ty)
            if ty.scalar == scalar && !ty.nullable && ty.scale == 0));
        assert!(matches!(query.projection[1].expression.scalar_type(), Some(ty)
            if ty.scalar == ScalarType::Varchar && ty.length == 12));
    }

    let sql = b"SELECT DATE '2026-02-29'";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, context, &TestCatalog).ok().flatten().expect("defer invalid value");
    assert!(matches!(&query.projection[0].expression, Expr::TemporalLiteral(value)
        if matches!(&value.value, TemporalLiteralValue::Invalid(text) if text.as_ref() == b"2026-02-29")));

    let sql = b"SELECT TIMESTAMP '2024-02-29'";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, context, &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::INVALID_DATETIME_FORMAT
    ));
}

impl CatalogSnapshot for TestCatalog {
    fn resolve_comparison(&self, op: Comparison, _: [sql_types::postgres::Builtin; 2]) -> error::Result<Comparison> {
        Ok(op)
    }

    fn read_partition_ids(&self, Oid(id): Oid, name: &[u8]) -> Option<Vec<u64>> {
        match (id, name) {
            (910, b"parent") => Some(vec![81, 82]),
            (910, b"leaf") => Some(vec![82]),
            _ => None,
        }
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        names.iter().map(|name| Ok(test_table(*name))).collect()
    }
}

impl ParameterFacts for TestCatalog {
    fn parameter(&self, index: usize) -> ParameterLookup {
        if index < 2 {
            ParameterLookup::Prepare(None)
        } else {
            ParameterLookup::Missing
        }
    }

    fn projection_template(&self, _projection: &Node) -> Option<ProjectionTemplate> {
        None
    }
}

fn test_table(name: TableName<'_>) -> RelationLookup {
    if name.schema == b"db" && name.name == b"integer_types" {
        let types = [
            ("tiny", Signed(Bits8), 4, false),
            ("medium_unsigned", Unsigned(Bits24), 8, false),
            ("big_signed", Signed(Bits64), 20, true),
            ("big_unsigned", Unsigned(Bits64), 20, false),
        ];
        RelationLookup::Table(Table {
            schema: Vec::new(),
            id: Oid(911),
            version: TEST_VERSION,
            has_triggers: false,
            columns: types
                .into_iter()
                .enumerate()
                .map(|(i, (name, integer, precision, nullable))| Column {
                    logical_type: Some(sql_types::postgres::Builtin::integer(integer).type_ref()),
                    id: 16 + i as u64,
                    name: name.as_bytes().to_vec(),
                    visibility: ColumnVisibility::Visible,
                    not_null_for_read: !nullable,
                    auto_increment: false,
                    generated: false,
                    ty: ColumnType {
                        scalar: ScalarType::Integer(integer),
                        nullable,
                        precision,
                        scale: 0,
                        length: i32::from(precision),
                        collation: 63,
                        length_in_characters: false,
                    },
                })
                .collect(),
        })
    } else if name.schema == b"db" && name.name == b"array_tab" {
        let RelationLookup::Table(mut table) = test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" }) else { unreachable!() };
        table.columns[0].ty.scalar = ScalarType::Array { element: crate::types::ArrayElement::Float32, depth: 1 };
        table.columns[0].name = b"a".to_vec();
        RelationLookup::Table(table)
    } else if name.schema == b"db" && name.name == b"vector_tab" {
        let RelationLookup::Table(mut table) = test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" }) else { unreachable!() };
        table.columns[0].ty.scalar = ScalarType::DenseVector(3);
        table.columns[0].name = b"v".to_vec();
        RelationLookup::Table(table)
    } else if name.schema == b"db" && name.name == b"indexed" {
        let RelationLookup::Table(mut table) = test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" }) else { unreachable!() };
        let mut prefix = table.columns[1].clone();
        prefix.id = 21;
        prefix.name = b"__substr2_19".to_vec();
        prefix.visibility = ColumnVisibility::Hidden;
        table.columns.push(prefix);
        RelationLookup::Table(table)
    } else if name.schema == b"db" && name.name == b"dates" {
        let RelationLookup::Table(mut table) = test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" }) else { unreachable!() };
        table.columns[0].ty.scalar = ScalarType::MysqlDateTime;
        table.columns[0].not_null_for_read = true;
        RelationLookup::Table(table)
    } else if name.schema == b"db" && name.name == b"auto_id" {
        let RelationLookup::Table(mut table) = test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" }) else { unreachable!() };
        table.columns[0].auto_increment = true;
        table.columns[0].not_null_for_read = true;
        table.columns[0].ty.nullable = false;
        RelationLookup::Table(table)
    } else if name.schema == b"db" && name.name == b"tab" {
        RelationLookup::Table(Table {
            schema: Vec::new(),
            id: Oid(910),
            version: TEST_VERSION,
            has_triggers: false,
            columns: vec![
                Column {
                    logical_type: Some(sql_types::postgres::Builtin::Int4.type_ref()),
                    id: 19,
                    name: b"Id".to_vec(),
                    visibility: ColumnVisibility::Visible,
                    not_null_for_read: false,
                    auto_increment: false,
                    generated: false,
                    ty: ColumnType {
                        scalar: ScalarType::Integer(Signed(Bits32)),
                        nullable: true,
                        precision: 11,
                        scale: 0,
                        length: 4,
                        collation: 63,
                        length_in_characters: false,
                    },
                },
                Column {
                    logical_type: Some(sql_types::postgres::Builtin::Int8.type_ref()),
                    id: 20,
                    name: b"secret".to_vec(),
                    visibility: ColumnVisibility::Invisible,
                    not_null_for_read: true,
                    auto_increment: false,
                    generated: true,
                    ty: ColumnType {
                        scalar: ScalarType::Integer(Signed(Bits64)),
                        nullable: false,
                        precision: 20,
                        scale: 0,
                        length: 8,
                        collation: 63,
                        length_in_characters: false,
                    },
                },
            ],
        })
    } else {
        RelationLookup::Missing
    }
}

#[test]
fn zero_date_in_a_where_clause_keeps_null_extended_rows() {
    let sql = b"SELECT r.id IS NULL FROM db.dates l LEFT JOIN db.dates r ON l.id=r.id WHERE r.id IS NULL";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
    assert!(matches!(&bound.projection[0].expression, Expr::Predicate(test)
        if matches!(test.as_ref(), Predicate::NullTest { negated: false, .. })));
    let [Predicate::Logical { operator: LogicalOperator::Or, operands }] = bound.filter.as_slice() else {
        panic!("expected the zero-date WHERE predicate");
    };
    assert!(matches!(&operands[0], Expr::Predicate(test)
        if matches!(test.as_ref(), Predicate::NullTest { negated: false, .. })));
    assert!(matches!(&operands[1], Expr::Predicate(test)
        if matches!(test.as_ref(), Predicate::Compare { operator: Comparison::Eq,
            right: Expr::TemporalLiteral(BoundTemporalLiteral { kind: TemporalKind::MysqlDateTime,
                value: TemporalLiteralValue::ZeroDate, .. }), .. })));
}

#[test]
fn auto_increment_null_tests_use_the_session_option_only_in_where() {
    for condition in ["id IS NULL", "ISNULL(id)"] {
        let sql = format!("SELECT ISNULL(id) FROM db.auto_id WHERE {condition}");
        let parsed = parse_query(sql.as_bytes());
        for enabled in [false, true] {
            let context = BindingContext { sql_auto_is_null: enabled, ..BindingContext::default() };
            let bound = bind_query(parsed.root(), sql.as_bytes(), context, &TestCatalog).unwrap().unwrap();
            assert!(matches!(&bound.projection[0].expression, Expr::Predicate(test)
                if matches!(test.as_ref(), Predicate::NullTest { negated: false, .. })));
            assert!(matches!(bound.filter.as_slice(),
                [Predicate::AutoIncrementNullTest { match_last_insert_id, .. }]
                if *match_last_insert_id == enabled));
        }
    }
}

#[test]
fn case_promotes_integer_results_without_changing_source_types() {
    let sql = b"SELECT tiny, medium_unsigned, CASE WHEN 1 THEN tiny END,
        CASE WHEN 1 THEN medium_unsigned ELSE medium_unsigned END,
        CASE WHEN 1 THEN big_signed ELSE big_unsigned END FROM db.integer_types";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let expected = [
        (ScalarType::Integer(Signed(Bits8)), 4, false),
        (ScalarType::Integer(Unsigned(Bits24)), 8, false),
        (ScalarType::Integer(Signed(Bits32)), 4, true),
        (ScalarType::Integer(Unsigned(Bits32)), 8, false),
        (ScalarType::Decimal, 20, true),
    ];
    assert_eq!(query.projection.len(), expected.len());
    for (field, (scalar, precision, nullable)) in query.projection.iter().zip(expected) {
        let ty = field.expression.scalar_type().unwrap();
        assert!(ty.scalar == scalar);
        assert_eq!((ty.precision, ty.scale, ty.nullable), (precision, 0, nullable));
    }
}

#[test]
fn integer_cast_keeps_operand_display_precision_and_nullability() {
    let sql = b"SELECT CAST(12 AS SIGNED), CAST('1234' AS UNSIGNED),
        CAST(NULL AS SIGNED), CAST(2.55 AS SIGNED)";
    let parsed = parse_query(sql);
    let context = BindingContext { decimal_literals: true, ..BindingContext::default() };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog)
        .unwrap()
        .unwrap();
    let expected = [
        (Signed(Bits64), 2, false),
        (Unsigned(Bits64), 4, false),
        (Signed(Bits64), 0, true),
        (Signed(Bits64), 5, false),
    ];
    assert_eq!(query.projection.len(), expected.len());
    for (field, (integer, precision, nullable)) in query.projection.iter().zip(expected) {
        let ty = field.expression.scalar_type().unwrap();
        assert_eq!(ty.scalar.integer(), Some(integer));
        assert_eq!((ty.precision, ty.scale, ty.nullable), (precision, 0, nullable));
    }
}

fn parse_query(sql: &[u8]) -> Parsed {
    parse(
        sql,
        SqlMode::default(),
        ParseMode::Sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .unwrap_or_else(|_| panic!("parse failed for {}", String::from_utf8_lossy(sql)))
}

#[test]
fn binds_ranking_window_to_input_columns_and_keeps_window_scope() {
    let sql = b"SELECT RANK() OVER (PARTITION BY secret ORDER BY Id DESC) FROM db.tab";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Expr::Window(window) = &query.projection[0].expression else {
        panic!("expected bound window");
    };
    assert!(window.function == WindowFunction::Rank);
    assert!(matches!(
        window.specification.partition.as_slice(),
        [Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(20)), .. }))]
    ));
    assert!(matches!(
        window.specification.order.as_slice(),
        [SortKey {
            expression: Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. })),
            descending: true,
            nulls_first: false,
        }]
    ));
    assert!(matches!(window.ty(), Some(ColumnType { scalar: ScalarType::Integer(Unsigned(Bits64)), nullable: false, .. })));

    let sql = b"SELECT ROW_NUMBER() OVER (PARTITION BY missing ORDER BY 1) FROM db.tab";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::WINDOWING_ERROR
    ));
}

#[test]
fn ntile_produces_a_nullable_signed_column_in_a_derived_table() {
    let sql = b"SELECT n FROM (SELECT NTILE(?) OVER (ORDER BY Id) AS n FROM db.tab) d";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    assert!(matches!(
        query.projection[0].expression.scalar_type(),
        Some(ColumnType {
            scalar: ScalarType::Integer(Signed(Bits64)),
            nullable: true,
            ..
        })
    ));
}

#[test]
fn nth_value_preserves_its_input_type_and_extends_nullability() {
    let sql = b"SELECT n FROM (SELECT NTH_VALUE(secret,?) FROM LAST
        OVER (ORDER BY Id ROWS 2 PRECEDING) AS n FROM db.tab) d";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    assert!(matches!(
        query.projection[0].expression.scalar_type(),
        Some(ColumnType {
            scalar: ScalarType::Integer(Signed(Bits64)),
            nullable: true,
            ..
        })
    ));
}

#[test]
fn resolves_named_window_inheritance_before_applying_its_keys() {
    let sql = b"SELECT ROW_NUMBER() OVER W1 FROM db.tab
        WINDOW w1 AS (w2 ORDER BY Id), W2 AS (PARTITION BY secret)";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Expr::Window(window) = &query.projection[0].expression else {
        panic!("expected bound window");
    };
    assert!(matches!(
        query.named_window_columns.first(),
        Some(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(20)), .. }))
    ));
    assert!(matches!(
        window.specification.partition.as_slice(),
        [Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(20)), .. }))]
    ));
    assert!(matches!(
        window.specification.order.as_slice(),
        [SortKey {
            expression: Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. })),
            ..
        }]
    ));

    let sql = b"SELECT ROW_NUMBER() OVER w FROM db.tab
        WINDOW w AS (ORDER BY missing), w1 AS (w2), w2 AS (w1)";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if missing_column(&e, b"missing", ColumnScope::NamedWindow)
    ));
}

#[test]
fn binds_visible_column_and_keeps_spelling_and_dependency() {
    let sql = b"SELECT X.iD FROM DB.TAB X";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext {
            lowercase_table_names: true,
            ..BindingContext::default()
        },
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let [RangeTableEntry::Table(relation)] = bound.relations.as_slice() else {
        panic!("expected one table")
    };
    assert_eq!((relation.id, relation.version), (Oid(910), TEST_VERSION));
    assert!(relation.schema_explicit);
    let [column] = bound.projection.as_slice() else {
        panic!("expected one field")
    };
    assert_eq!(column.display_name.as_ref(), b"iD");
    assert!(matches!(
        column.expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(0),
            identity: ColumnIdentity::Catalog(CatalogColumnId(19)),
            ty: ColumnType {
                scalar: ScalarType::Integer(Signed(Bits32)),
                nullable: true,
                precision: 11,
                ..
            },
            ..
        }))
    ));
}

#[test]
fn alias_shadows_original_table_name() {
    let sql = b"SELECT tAb.Id FROM tab alias";
    let parsed = parse_query(sql);
    let failure = bind_query(
        parsed.root(),
        sql,
        BindingContext {
            default_schema: b"db",
            ..BindingContext::default()
        },
        &TestCatalog,
    );
    assert!(matches!(
        failure,
        Err(e) if missing_column(&e, b"tAb.Id", ColumnScope::FieldList)
    ));
}

#[test]
fn resolves_two_aliases_of_the_same_table_to_distinct_occurrences() {
    let sql = b"SELECT b.Id, a.* FROM db.tab a, db.tab b";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        bound
            .relations
            .iter()
            .map(|relation| match relation {
                RangeTableEntry::Table(table) => table.id,
                _ => panic!("expected a catalog table"),
            })
            .collect::<Vec<_>>(),
        [Oid(910), Oid(910)]
    );
    let [right, left] = bound.projection.as_slice() else {
        panic!("expected two fields");
    };
    assert!(matches!(
        right.expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(1),
            identity: ColumnIdentity::Catalog(CatalogColumnId(19)),
            ..
        }))
    ));
    assert!(matches!(
        left.expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(0),
            identity: ColumnIdentity::Catalog(CatalogColumnId(19)),
            ..
        }))
    ));
}

#[test]
fn keeps_pseudo_columns_on_legacy_resolution_during_migration() {
    let sql = b"SELECT t.ora_rowscn FROM tab t";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext {
            default_schema: b"db",
            ..BindingContext::default()
        },
        &TestCatalog,
    );
    assert!(matches!(bound, Ok(None)));
}

#[test]
fn wildcard_uses_catalog_order_and_does_not_expand_invisible_columns() {
    let sql = b"SELECT tab.*, secret FROM tab";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext {
            default_schema: b"db",
            ..BindingContext::default()
        },
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let fields = bound
        .projection
        .iter()
        .map(|field| (field.display_name.as_ref(), field.from_star))
        .collect::<Vec<_>>();
    assert_eq!(
        fields,
        vec![(b"Id".as_slice(), true), (b"secret".as_slice(), false)]
    );
}

#[test]
fn rejects_duplicate_unqualified_star() {
    let sql = b"SELECT *, * FROM tab";
    let parsed = parse_query(sql);
    let result = bind_query(
        parsed.root(),
        sql,
        BindingContext {
            default_schema: b"db",
            ..BindingContext::default()
        },
        &TestCatalog,
    );
    assert!(matches!(result, Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR));
}

#[test]
fn unfiltered_delete_honors_safe_updates() {
    let sql = b"DELETE FROM db.tab";
    let parsed = parse_query(sql);
    let bind = |safe_updates| {
        bind_statement(
            parsed.root(),
            sql,
            StatementContext {
                query: BindingContext::default(),
                safe_updates,
            },
            &TestCatalog,
        )
    };
    assert!(matches!(
        bind(true),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
    ));
    assert!(matches!(
        bind(false),
        Ok(Some(BoundStatement::Delete(BoundDelete {
            from,
            filter: Ok(Some(filter)),
            ..
        }))) if filter.is_empty()
            && matches!(&from.relations[..], [RangeTableEntry::Table(RelationRef { id: Oid(910), version: TEST_VERSION, .. })])
    ));
}

#[test]
fn multi_delete_uses_the_default_schema_for_physical_names_only() {
    struct MultiSchemaCatalog;

    impl CatalogSnapshot for MultiSchemaCatalog {
        fn resolve_comparison(&self, op: Comparison, _: [sql_types::postgres::Builtin; 2]) -> error::Result<Comparison> {
            Ok(op)
        }

        fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
            names.iter().map(|name| {
                let mut table = test_table(TableName { schema_explicit: true, schema: b"db", name: name.name });
                if let RelationLookup::Table(table) = &mut table {
                    table.id = if name.schema == b"db" { Oid(910) } else { Oid(912) };
                }
                Ok(table)
            }).collect()
        }
    }

    impl ParameterFacts for MultiSchemaCatalog {
        fn parameter(&self, index: usize) -> ParameterLookup {
            TestCatalog.parameter(index)
        }

        fn projection_template(&self, projection: &Node) -> Option<ProjectionTemplate> {
            TestCatalog.projection_template(projection)
        }
    }

    fn bind<'sql>(sql: &'sql [u8], parsed: &'sql Parsed)
        -> error::Result<Option<BoundStatement<'sql>>>
    {
        bind_statement(
            parsed.root(), sql,
            StatementContext {
                query: BindingContext { default_schema: b"db", ..BindingContext::default() },
                safe_updates: false,
            },
            &MultiSchemaCatalog,
        )
    }
    let sql = b"DELETE tab FROM other.tab,db.tab WHERE 1=1";
    let parsed = parse_query(sql);
    assert!(matches!(bind(sql, &parsed), Ok(Some(BoundStatement::Delete(delete)))
        if delete.targets == [RelationIndex(1)]));

    let sql = b"DELETE x FROM db.tab x,other.tab x WHERE 1=1";
    let parsed = parse_query(sql);
    assert!(matches!(bind(sql, &parsed), Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
            && diagnostic(&e).table.as_deref() == Some("x")));
}

#[test]
fn where_null_test_binds_the_qualified_occurrence_before_projection() {
    let sql = b"SELECT a.Id FROM db.tab a, db.tab b WHERE (b.secret IS NOT NULL)";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        bound.filter.as_slice(),
        [Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Column(Var {
                relation: RelationIndex(1),
                identity: ColumnIdentity::Catalog(CatalogColumnId(20)),
                ..
            })),
            negated: true,
        }]
    ));

    let sql = b"SELECT bad_field FROM db.tab WHERE bad_filter IS NULL";
    let parsed = parse_query(sql);
    let result = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    );
    assert!(matches!(
        result,
        Err(e) if missing_column(&e, b"bad_filter", ColumnScope::Where)
    ));
}

#[test]
fn outer_join_applies_null_extension_after_binding_its_on_clause() {
    let sql = b"SELECT a.secret, b.secret FROM db.tab a LEFT JOIN db.tab b ON a.secret=b.secret";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let [a, b] = bound.projection.as_slice() else {
        panic!("expected two projected columns")
    };
    assert!(matches!(&a.expression, Expr::Column(column) if !column.ty().nullable));
    assert!(matches!(&b.expression, Expr::Column(column) if column.ty().nullable));
    let Some((root, Source::Join { conditions, .. })) = bound.sources.nodes.last() else {
        panic!("expected a join")
    };
    assert_eq!(root.0, bound.sources.roots[0].0);
    assert!(matches!(
        conditions.as_slice(),
        [Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(left)),
            right: Expr::Column(ColumnRef::Column(right)),
            ..
        }] if !left.ty.nullable && !right.ty.nullable && left.relation != right.relation
    ));
}

#[test]
fn join_on_scope_does_not_include_other_from_roots() {
    let sql = b"SELECT a.id FROM db.tab a, db.tab b JOIN db.tab c ON a.id = c.id";
    let parsed = parse_query(sql);
    let result = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    );
    assert!(matches!(
        result,
        Err(e) if missing_column(&e, b"a.id", ColumnScope::On)
    ));
}

#[test]
fn insert_target_keeps_explicit_order_and_skips_invisible_columns_by_default() {
    for (sql, expected) in [
        (b"INSERT INTO db.tab VALUES(7)".as_slice(), vec![19]),
        (
            b"REPLACE INTO db.tab(secret, ID) VALUES(9, 7)".as_slice(),
            vec![20, 19],
        ),
    ] {
        let parsed = parse_query(sql);
        let Ok(Some(BoundStatement::Insert(bound))) = bind_statement(
            parsed.root(),
            sql,
            StatementContext {
                query: BindingContext::default(),
                safe_updates: false,
            },
            &TestCatalog,
        ) else {
            panic!("expected an insert target")
        };
        assert!(matches!(bound.relation, RangeTableEntry::Table(table) if table.id == Oid(910)));
        assert_eq!(
            bound
                .columns
                .iter()
                .map(|column| column.id)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn insert_rows_bind_basic_columns_before_generated_columns() {
    let sql = b"INSERT INTO db.tab(secret,id) VALUES(DEFAULT,7),(19,8),(DEFAULT,9)";
    let parsed = parse_query(sql);
    let Ok(Some(BoundStatement::Insert(insert))) = bind_statement(
        parsed.root(),
        sql,
        StatementContext { query: BindingContext::default(), safe_updates: false },
        &TestCatalog,
    ) else {
        panic!("expected INSERT")
    };
    let Some(BoundInsertSource::Rows(source)) = insert.source else {
        panic!("expected INSERT rows")
    };
    assert_eq!(source.column_order, [1, 0]);
    assert!(matches!(&source.rows[..], [
        InsertRow::Values(first),
        InsertRow::Error {
            prefix,
            error,
        },
    ] if matches!(&first[..], [
        AssignmentValue::Scalar(Expr::SignedInteger { value: 7, .. }),
        AssignmentValue::Default,
    ]) && matches!(&prefix[..], [
        AssignmentValue::Scalar(Expr::SignedInteger { value: 8, .. })
    ]) && diagnostic(error).state == SqlState::GENERATED_ALWAYS
        && diagnostic(error).table.as_deref() == Some("tab")
        && diagnostic(error).column.as_deref() == Some("secret")));
}

#[test]
fn insert_set_preserves_name_errors_before_generated_assignment_checks() {
    let sql = b"INSERT INTO db.tab SET secret=7, id=missing";
    let parsed = parse_query(sql);
    let Ok(Some(BoundStatement::Insert(insert))) = bind_statement(
        parsed.root(),
        sql,
        StatementContext { query: BindingContext::default(), safe_updates: false },
        &TestCatalog,
    ) else {
        panic!("expected INSERT")
    };
    let Some(BoundInsertSource::Assignments(source)) = insert.source else {
        panic!("expected INSERT SET")
    };
    assert!(matches!(source.assignments.as_slice(), [first] if first.rejects_generated_write()));
    assert!(matches!(source.error, Some(e) if missing_column(&e, b"missing", ColumnScope::FieldList)));
}

#[test]
fn duplicate_update_distinguishes_inserted_values_from_existing_columns() {
    let sql = b"INSERT INTO db.tab(id) VALUES(7) ON DUPLICATE KEY UPDATE id=VALUES(id)+id";
    let parsed = parse_query(sql);
    let Ok(Some(BoundStatement::Insert(insert))) = bind_statement(
        parsed.root(),
        sql,
        StatementContext { query: BindingContext::default(), safe_updates: false },
        &TestCatalog,
    ) else {
        panic!("expected INSERT")
    };
    let update = insert.duplicate_update.expect("bound duplicate update");
    assert!(update.error.is_none());
    let [assignment] = update.assignments.as_slice() else { panic!("expected single assignment") };
    let AssignmentValue::Scalar(Expr::Arithmetic(arithmetic)) = &assignment.value else {
        panic!("expected arithmetic")
    };
    assert!(matches!(arithmetic.left, Expr::InsertedValue(column) if column.identity == assignment.target.identity));
    assert!(matches!(arithmetic.right, Expr::Column(ColumnRef::Column(column)) if column.identity == assignment.target.identity));
}

#[test]
fn duplicate_update_binds_aliased_values_by_output_position() {
    let sql = b"INSERT INTO db.tab(id) VALUES(7) AS incoming(new_id) ON DUPLICATE KEY UPDATE id=incoming.new_id";
    let parsed = parse_query(sql);
    let Ok(Some(BoundStatement::Insert(insert))) = bind_statement(
        parsed.root(),
        sql,
        StatementContext { query: BindingContext::default(), safe_updates: false },
        &TestCatalog,
    ) else {
        panic!("expected INSERT")
    };
    let update = insert.duplicate_update.expect("bound duplicate update");
    assert!(update.error.is_none());
    assert!(matches!(update.assignments.as_slice(), [BoundAssignment {
        target,
        value: AssignmentValue::Scalar(Expr::Column(ColumnRef::Column(source))),
    }] if target.relation == RelationIndex(0) && source.relation == RelationIndex(1) && source.identity == ColumnIdentity::Output(OutputOrdinal(0))));
}

#[test]
fn duplicate_update_binds_unprojected_insert_select_columns() {
    let sql = b"INSERT INTO db.tab(id) SELECT upstream.id FROM db.tab AS upstream \
        ON DUPLICATE KEY UPDATE id=upstream.secret+id, id=VALUES(upstream.secret)";
    let parsed = parse_query(sql);
    let mut insert = insert::InsertSelect {
        syntax: parsed.root(),
        target: Some(test_table(TableName { schema_explicit: true, schema: b"db", name: b"tab" })),
        update: None,
    };
    let select = parsed.root().insert_select().unwrap();
    let query = bind_root_query(select, sql, BindingContext::default(), &TestCatalog, Some(&mut insert))
        .unwrap()
        .unwrap();
    assert_eq!(query.projection.len(), 1);
    let update = insert.update.unwrap();
    assert!(update.assignments.error.is_none());
    assert!(matches!(update.columns.as_slice(), [column] if column.catalog_id() == Some(CatalogColumnId(20))));
    let [first, second] = update.assignments.assignments.as_slice() else {
        panic!("expected two assignments");
    };
    let AssignmentValue::Scalar(Expr::Arithmetic(arithmetic)) = &first.value else {
        panic!("expected arithmetic");
    };
    assert!(matches!(arithmetic.left, Expr::InsertSelectColumn {
        index: 0, ty: Some(_), inserted_value: false,
    }));
    assert!(matches!(arithmetic.right, Expr::Column(ColumnRef::Column(column))
        if column.identity == first.target.identity));
    assert!(matches!(second.value, AssignmentValue::Scalar(Expr::InsertSelectColumn {
        index: 0, ty: None, inserted_value: true,
    })));
}

#[test]
fn binds_top_level_select_into_user_variables_in_projection_order() {
    let sql = b"SELECT Id,secret INTO @Upper,@lower FROM db.tab";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Some(OutputTarget::Variables(variables)) = bound.output_target else {
        panic!("expected variable destinations");
    };
    assert_eq!(variables, [b"upper".to_vec(), b"lower".to_vec()]);
    assert_eq!(bound.projection.len(), 2);

    let nested = b"SELECT * FROM (SELECT Id INTO @var FROM db.tab) AS invalid";
    let parsed = parse_query(nested);
    assert!(matches!(
        bind_query(parsed.root(), nested, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR
    ));
}

#[test]
fn binds_file_delimiters_and_preserves_a_later_terminator_override() {
    let sql = b"SELECT 7 INTO OUTFILE 'output' FIELDS ENCLOSED BY 'xx' TERMINATED BY x'7c' \
        LINES STARTING BY 'prefix' TERMINATED BY x'0a'";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Some(OutputTarget::File(file)) = bound.output_target else {
        panic!("expected a file destination");
    };
    assert!(!file.invalid_delimiter);
    let [name, field, line] = file.fields.as_slice() else {
        panic!("expected filename and two delimiters");
    };
    assert!(matches!(name.kind, FileFieldKind::Name) && name.bytes == b"output");
    assert!(matches!(field.kind, FileFieldKind::FieldTerminated) && field.bytes == b"|");
    assert!(matches!(line.kind, FileFieldKind::LineTerminated) && line.bytes == b"\n");
    assert!(field.binary && line.binary);
}

#[test]
fn binds_csv_headers_in_order_before_attributes_and_sizes() {
    use crate::output::{CsvError, CsvSetting, FileSetting, FileSize};
    let sql = b"SELECT 7 INTO OUTFILE 'output' FORMAT=(FIELD_DELIMITER='|', TYPE='CSV', \
        PARSE_HEADER=TRUE, SKIP_HEADER=1, FILE_EXTENSION='txt') BUFFER_SIZE='1M' SINGLE=TRUE";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Some(OutputTarget::File(file)) = bound.output_target else {
        panic!("expected a file destination");
    };
    let [
        CsvSetting::Defaults,
        CsvSetting::FieldTerminator(expr),
        CsvSetting::SkipHeader(1),
        CsvSetting::ParseHeader(true),
        CsvSetting::Error(CsvError::SkipParseHeaderConflict),
    ] = file.csv.as_slice() else {
        panic!("expected the bound CSV options in source order");
    };
    assert_eq!(&sql[expr.expression.clone()], b"'|'");
    assert_eq!(expr.origin, expr.expression);
    assert!(matches!(file.options.as_slice(), [
        FileSetting::BufferSize(FileSize::Capacity(b"1M")),
        FileSetting::Single(true),
    ]));
}

#[test]
fn binds_query_lock_wait_with_microsecond_boundaries() {
    for (clause, expected) in [
        ("FOR UPDATE", QueryLock::DefaultWait),
        ("LOCK IN SHARE MODE", QueryLock::DefaultWait),
        ("FOR UPDATE NOWAIT", QueryLock::WaitMicros(0)),
        ("FOR UPDATE SKIP LOCKED", QueryLock::SkipLocked),
        ("FOR UPDATE WAIT 0.01", QueryLock::WaitMicros(10_000)),
        ("FOR UPDATE WAIT 9223372036854.775807", QueryLock::WaitMicros(i64::MAX)),
        ("FOR UPDATE WAIT 9223372036854.775808", QueryLock::DurationOverflow),
        ("FOR UPDATE WAIT 0.0000000", QueryLock::InvalidFraction),
    ] {
        let sql = format!("SELECT Id FROM db.tab {clause}");
        let parsed = parse_query(sql.as_bytes());
        let bound = bind_query(parsed.root(), sql.as_bytes(), BindingContext::default(), &TestCatalog)
            .unwrap()
            .unwrap();
        assert_eq!(bound.lock, Some(expected), "{clause}");
    }
}

#[test]
fn carries_found_rows_options_through_constant_and_compound_sets() {
    let sql = b"SELECT SQL_CALC_FOUND_ROWS DISTINCT 1 UNION ALL SELECT 2 LIMIT 1";
    let parsed = parse_query(sql);
    let context = BindingContext::default();
    let values = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    assert!(matches!(values.set.unwrap().input, SetInput::Values { .. }));
    assert!(values.options.calc_found_rows);
    assert!(!values.options.distinct);

    let context = BindingContext { allow_union_values: false, ..context };
    let compound = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
    let SetInput::Compound(branches) = compound.set.unwrap().input else {
        panic!("expected two distinct query scopes");
    };
    assert!(branches[0].query.options.calc_found_rows && branches[0].query.options.distinct);
    assert!(!branches[1].query.options.calc_found_rows);

    let misplaced = b"SELECT id FROM db.tab UNION ALL SELECT SQL_CALC_FOUND_ROWS id FROM db.tab";
    let parsed = parse_query(misplaced);
    assert!(matches!(bind_query(parsed.root(), misplaced, context, &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR));
}

#[test]
fn explicit_parameters_keep_ordinal_and_output_name() {
    let sql = b"SELECT ? AS first, (?), id FROM db.tab";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        bound.projection[0].expression,
        Expr::Parameter(BoundParameter::Prepare { index: 0, .. })
    ));
    assert!(matches!(
        bound.projection[1].expression,
        Expr::Parameter(BoundParameter::Prepare { index: 1, .. })
    ));
    assert_eq!(bound.projection[0].display_name.as_ref(), b"first");
    assert_eq!(bound.projection[1].display_name.as_ref(), b"(?)");
}

#[test]
fn full_join_exposes_merged_keys_to_outer_using_and_where() {
    let sql = b"SELECT * FROM (db.tab a FULL JOIN db.tab b USING (Id)) LEFT JOIN db.tab c USING (id) WHERE Id IS NOT NULL";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    assert_eq!(bound.projection.len(), 1);
    assert!(matches!(
        &bound.projection[0].expression,
        Expr::Column(ColumnRef::Coalesced { index: 0, .. })
    ));
    assert!(matches!(
        bound.filter.as_slice(),
        [Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Coalesced { index: 0, .. }),
            negated: true
        }]
    ));
}

#[test]
fn full_join_using_disallows_qualifying_the_merged_key() {
    let sql = b"SELECT a.* FROM db.tab a FULL JOIN db.tab b USING (Id)";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(
            parsed.root(),
            sql,
            BindingContext::default(),
            &TestCatalog
        ),
        Err(e) if matches!(e.downcast_ref(), Some(LookupError::QualifiedUsingColumn))
    ));
}

#[test]
fn binds_native_literals_and_parameters_in_predicates() {
    let sql = b"SELECT id FROM db.tab WHERE Id = ? AND Id >= 15 AND NULL IS NULL";
    let parsed = parse_query(sql);
    let bound = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        bound.filter.as_slice(),
        [
            Predicate::Compare {
                right: Expr::Parameter(BoundParameter::Prepare {
                    index: 0,
                    expected: Some(sql_types::SqlType::Integer(Signed(Bits32))),
                    logical_type: Some(sql_types::postgres::TypeRef { oid: Oid(23), .. }),
                }),
                ..
            },
            Predicate::Compare {
                right: Expr::SignedInteger { value: 15, .. },
                ..
            },
            Predicate::NullTest {
                operand: Expr::Null,
                negated: false
            },
        ]
    ));
}

#[test]
fn binds_parameter_expectations_before_range_and_membership_rewrites() {
    for sql in [
        b"SELECT Id FROM db.tab WHERE Id BETWEEN ? AND ?".as_slice(),
        b"SELECT Id FROM db.tab WHERE Id IN (?, ?)",
    ] {
        let parsed = parse_query(sql);
        let bound = bind_native_read(parsed.root(), sql, BindingContext::default(), &TestCatalog)
            .unwrap()
            .unwrap();
        let [predicate] = bound.filter.as_slice() else {
            panic!("expected one bound predicate");
        };
        let parameters = match predicate {
            Predicate::Between { lower, upper, .. } => [lower, upper],
            Predicate::Membership { values, .. } => [&values[0], &values[1]],
            _ => panic!("expected a range or membership predicate before planning"),
        };
        for (slot, parameter) in parameters.into_iter().enumerate() {
            assert!(matches!(
                parameter,
                Expr::Parameter(BoundParameter::Prepare {
                    index,
                    expected: Some(sql_types::SqlType::Integer(Signed(Bits32))),
                    logical_type: Some(sql_types::postgres::TypeRef { oid: Oid(23), .. }),
                }) if *index == slot
            ));
        }
    }
}

#[test]
fn binds_text_collation_on_the_range_before_planning() {
    let sql = b"SELECT 'a' BETWEEN ? AND ?";
    let parsed = parse_query(sql);
    let bound = bind_native_read(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Expr::Predicate(predicate) = &bound.projection[0].expression else {
        panic!("expected a predicate projection");
    };
    let Predicate::Between { comparison_types, .. } = predicate.as_ref() else {
        panic!("expected a bound range");
    };
    let expected = query::ComparisonType::Text(sql_types::TextCollation::Utf8mb4GeneralCi);
    assert_eq!(*comparison_types, [expected; 2]);
}

#[test]
fn update_binds_ordered_assignments_before_filter_diagnostics() {
    let sql = b"UPDATE db.tab t SET t.id = ?, t.secret = id, t.id = DEFAULT WHERE missing = 1";
    let parsed = parse_query(sql);
    let statement = bind_statement(
        parsed.root(),
        sql,
        StatementContext {
            query: BindingContext::default(),
            safe_updates: false,
        },
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let BoundStatement::Update(update) = statement else {
        panic!("expected update binding");
    };
    assert!(matches!(&update.from.relations[..], [RangeTableEntry::Table(table)] if table.alias.as_deref() == Some(&b"t"[..])));
    assert!(!update.assignments[0].rejects_generated_write());
    assert!(update.assignments[1].rejects_generated_write());
    assert!(matches!(
        update.assignments.as_slice(),
        [
            BoundAssignment {
                target: Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. },
                value: AssignmentValue::Scalar(Expr::Parameter(BoundParameter::Prepare {
                    index: 0, ..
                })),
            },
            BoundAssignment {
                target: Var { identity: ColumnIdentity::Catalog(CatalogColumnId(20)), .. },
                value: AssignmentValue::Scalar(Expr::Column(ColumnRef::Column(Var {
                    identity: ColumnIdentity::Catalog(CatalogColumnId(19)),
                    ..
                }))),
            },
            BoundAssignment {
                target: Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. },
                value: AssignmentValue::Default,
            }
        ]
    ));
    assert!(matches!(
        update.filter,
        Err(e) if missing_column(&e, b"missing", ColumnScope::Where)
    ));
}

#[test]
fn arithmetic_keeps_operands_scoped_and_infers_nested_result() {
    let sql =
        b"SELECT (a.id + 2) * 3 FROM db.tab a JOIN db.tab b ON a.id + 1 = b.id WHERE b.id - 2 > 1";
    let parsed = parse_query(sql);
    let query = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let output = &query.projection[0];
    assert_eq!(output.display_name.as_ref(), b"(a.id + 2) * 3");
    let outer = match &output.expression {
        Expr::Arithmetic(operation) => operation,
        _ => panic!("expected multiplication"),
    };
    assert!(matches!(outer.operator, ArithmeticOperator::Multiply));
    assert!(matches!(outer.left, Expr::Arithmetic(_)));
    let ty = outer.ty.expect("query arithmetic has an inferred type");
    assert!(matches!(ty.scalar, ScalarType::Integer(Signed(Bits64))));
    assert!(ty.nullable);
    assert_eq!(ty.precision, 13);
    assert!(matches!(
        query.filter.as_slice(),
        [Predicate::Compare {
            left: Expr::Arithmetic(_),
            ..
        }]
    ));
}

#[test]
fn arithmetic_uses_unsigned_subtraction_mode() {
    let sql = b"SELECT 1 - 9223372036854775808";
    let parsed = parse_query(sql);
    for (mode, expected) in [
        (false, ScalarType::Integer(Unsigned(Bits64))),
        (true, ScalarType::Integer(Signed(Bits64))),
    ] {
        let query = bind_query(
            parsed.root(),
            sql,
            BindingContext {
                no_unsigned_subtraction: mode,
                ..BindingContext::default()
            },
            &TestCatalog,
        )
        .unwrap()
        .unwrap();
        assert!(query.projection[0].expression.scalar_type().unwrap().scalar == expected);
    }
}

#[test]
fn integer_division_preserves_integer_results_and_decimal_division_uses_session_precision() {
    let sql = b"SELECT id/2, id DIV 2, id % 2, (id/2)*3, id/2.0 FROM db.tab";
    let parsed = parse_query(sql);
    let context = BindingContext {
        div_precision_increment: 2,
        ..BindingContext::default()
    };
    let query = bind_query(parsed.root(), sql, context, &TestCatalog)
        .unwrap()
        .unwrap();
    let types: Vec<_> = query
        .projection
        .iter()
        .map(|output| output.expression.scalar_type().unwrap())
        .collect();
    assert!(types[..4]
        .iter()
        .all(|ty| ty.scalar == ScalarType::Integer(Signed(Bits64)) && ty.scale == 0));
    assert!(types[4].scalar == ScalarType::Decimal && types[4].scale == 2);
    assert_eq!(types[4].precision, 14);
    assert!(types.iter().all(|ty| ty.nullable));
}

#[test]
fn binds_nested_row_membership_with_null_elements() {
    let sql =
        b"SELECT id FROM db.tab WHERE NOT ((id, secret) NOT IN ((1,2),(3,NULL)) OR id IS NULL)";
    let parsed = parse_query(sql);
    let query = bind_query(
        parsed.root(),
        sql,
        BindingContext::default(),
        &TestCatalog,
    )
    .unwrap()
    .unwrap();
    let [Predicate::Not(Expr::Predicate(logical))] = query.filter.as_slice() else {
        panic!("expected negation");
    };
    let Predicate::Logical {
        operator: LogicalOperator::Or,
        operands,
    } = logical.as_ref()
    else {
        panic!("expected OR inside NOT");
    };
    let Expr::Predicate(membership) = &operands[0] else {
        panic!("expected membership");
    };
    let Predicate::Membership {
        subject: Expr::Row(row),
        values,
        negated: true,
        ..
    } = membership.as_ref()
    else {
        panic!("expected row NOT IN");
    };
    assert_eq!(row.len(), 2);
    assert!(matches!(&values[1], Expr::Row(items) if matches!(items[1], Expr::Null)));
}

#[test]
fn checks_all_logical_operands_for_unknown_columns() {
    let sql = b"SELECT id FROM db.tab WHERE TRUE OR (FALSE AND missing=1)";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if missing_column(&e, b"missing", ColumnScope::Where)
    ));
}

#[test]
fn preserves_the_root_in_list_rewrite_threshold() {
    let sql = b"SELECT id FROM db.tab WHERE id IN (1,2,3)";
    let parsed = parse_query(sql);
    let context = BindingContext {
        inlist_rewrite_threshold: 3,
        ..BindingContext::default()
    };
    assert!(bind_query(parsed.root(), sql, context, &TestCatalog)
        .unwrap()
        .is_none());
}

#[test]
fn binds_order_scope_and_keeps_comma_limit_parameter_positions() {
    let sql = b"SELECT 0-Id AS Id FROM db.tab ORDER BY Id DESC, Id+1 LIMIT ?,?";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    assert!(matches!(
        query.order[0],
        SortKey {
            expression: Expr::OutputRef { index: OutputOrdinal(0), .. },
            descending: true,
            nulls_first: false
        }
    ));
    let Expr::Arithmetic(operation) = &query.order[1].expression else {
        panic!("expected arithmetic sort key");
    };
    assert!(matches!(operation.left, Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. }))));
    let limit = query.limit.unwrap();
    assert!(matches!(limit.count.expression, Expr::Parameter(BoundParameter::Prepare { index: 1, .. })));
    let offset = limit.offset.unwrap();
    assert!(matches!(offset.expression, Expr::Parameter(BoundParameter::Prepare { index: 0, .. })));
    assert!(limit.count.cast_signed && offset.cast_signed);
}

#[test]
fn safe_delete_with_limit_requires_a_column_filter() {
    let sql = b"DELETE FROM db.tab WHERE 1=1 ORDER BY Id LIMIT 1";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_statement(parsed.root(), sql, StatementContext {
            query: BindingContext::default(),
            safe_updates: true,
        }, &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
    ));
}

#[test]
fn binds_group_conflicts_and_having_in_clause_order() {
    let sql = b"SELECT secret AS Id, COUNT(*) AS n FROM db.tab GROUP BY Id HAVING Id>0 AND n>=?";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let grouping = query.grouping.unwrap();
    assert!(matches!(
        grouping.keys[0].expression,
        Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. }))
    ));
    assert!(matches!(
        &query.having[0],
        Predicate::Compare { left: Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. })), .. }
    ));
    assert!(matches!(
        &query.having[1],
        Predicate::Compare {
            left: Expr::OutputRef { index: OutputOrdinal(1), .. },
            right: Expr::Parameter(BoundParameter::Prepare { index: 0, .. }),
            ..
        }
    ));
    assert_eq!(query.warnings.len(), 2);
    assert_eq!(query.warnings[0].location, ColumnScope::Group);
    assert_eq!(query.warnings[1].location, ColumnScope::Having);
    assert_eq!(query.warnings[0].column, b"Id");
    assert!(matches!(
        query.projection[1].expression,
        Expr::Aggregate(ref aggregate)
            if aggregate.function == AggregateFunction::Count && aggregate.arguments.is_empty()
    ));
}

#[test]
fn checks_group_positions_and_having_visibility() {
    for (sql, scope) in [
        (b"SELECT Id FROM db.tab GROUP BY 4294967297".as_slice(), ColumnScope::Group),
        (b"SELECT COUNT(*) FROM db.tab GROUP BY Id HAVING secret>0".as_slice(), ColumnScope::Having),
    ] {
        let parsed = parse_query(sql);
        assert!(matches!(
            bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
            Err(e) if matches!(e.downcast_ref(), Some(LookupError::UnknownColumn(_, location, _)) if *location == scope)
        ));
    }
}

#[test]
fn bitwise_aggregates_bind_unsigned_results_in_groups_and_windows() {
    let unsigned = ScalarType::Integer(sql_types::IntegerType::Unsigned(sql_types::IntegerWidth::Bits64));
    for sql in [
        &b"SELECT BIT_OR(Id), BIT_AND(Id), BIT_XOR(Id) FROM db.tab"[..],
        &b"SELECT BIT_XOR(Id) OVER (ORDER BY Id) FROM db.tab"[..],
    ] {
        let parsed = parse_query(sql);
        let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
        for output in &query.projection {
            let ty = output.expression.scalar_type().unwrap();
            assert!(ty.scalar == unsigned && ty.nullable);
        }
    }
    let sql = b"SELECT BIT_XOR(DISTINCT missing) OVER () FROM db.tab";
    let parsed = parse_query(sql);
    assert!(matches!(bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR));
}

#[test]
fn statistical_aggregates_bind_nullable_doubles_and_reject_distinct_before_name_lookup() {
    let context = BindingContext::default();
    for sql in [
        &b"SELECT VAR_POP(Id) FROM db.tab"[..],
        &b"SELECT STDDEV_SAMP(Id) OVER (ORDER BY Id) FROM db.tab"[..],
    ] {
        let parsed = parse_query(sql);
        let query = bind_query(parsed.root(), sql, context, &TestCatalog).unwrap().unwrap();
        let ty = query.projection[0].expression.scalar_type().unwrap();
        assert!(ty.scalar == ScalarType::Float64 && ty.nullable);
    }
    for sql in [
        &b"SELECT STDDEV(DISTINCT absent) FROM db.tab"[..],
        &b"SELECT VARIANCE(DISTINCT absent) OVER () FROM db.tab"[..],
    ] {
        let parsed = parse_query(sql);
        assert!(matches!(bind_query(parsed.root(), sql, context, &TestCatalog),
            Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR));
    }
}

#[test]
fn binds_a_numeric_having_comparison_against_an_aggregate() {
    let sql = b"SELECT Id AS bucket, SUM(secret) AS total FROM db.tab GROUP BY bucket HAVING total>1";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    assert!(matches!(
        &query.having[0],
        Predicate::Compare {
            left: Expr::OutputRef { index: OutputOrdinal(1), ty: Some(ty) },
            operator: Comparison::Gt,
            ..
        } if ty.scalar == ScalarType::Decimal && ty.precision == 42 && ty.nullable
    ));
}

#[test]
fn keeps_derived_outputs_and_catalog_columns_in_their_own_scopes() {
    let sql = b"SELECT q.renamed, t.Id FROM (SELECT Id, secret FROM db.tab) q(k, renamed) LEFT JOIN db.tab t ON t.Id=q.k ORDER BY q.k";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let [RangeTableEntry::Derived { query, column_aliases, .. }, RangeTableEntry::Table(table)] =
        bound.relations.as_slice()
    else {
        panic!("expected one derived and one catalog table");
    };
    assert_eq!(column_aliases, &[b"k".as_slice(), b"renamed".as_slice()]);
    assert_eq!(table.id, Oid(910));
    assert!(matches!(
        query.projection[1].expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(0), identity: ColumnIdentity::Catalog(CatalogColumnId(20)), ..
        }))
    ));
    assert!(matches!(
        bound.projection[0].expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(0), identity: ColumnIdentity::Output(OutputOrdinal(1)), ..
        }))
    ));
    assert!(matches!(
        bound.projection[1].expression,
        Expr::Column(ColumnRef::Column(Var {
            relation: RelationIndex(1), identity: ColumnIdentity::Catalog(CatalogColumnId(19)), ..
        }))
    ));
}

#[test]
fn hidden_index_columns_bind_by_name_and_stay_out_of_implicit_joins_and_stars() {
    let sql = b"SELECT *, a.__substr2_19 FROM db.indexed a NATURAL JOIN db.indexed b";
    let syntax = parse_query(sql);
    let query = bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
    assert_eq!(query.projection.len(), 2);
    assert_eq!(query.projection[0].display_name.as_ref(), b"Id");
    assert!(matches!(query.projection[1].expression,
        Expr::Column(ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(21)), relation: RelationIndex(0), .. }))));
    let Some((_, Source::Join { keys, .. })) = query.sources.nodes.last() else { panic!("expected a join") };
    assert_eq!(keys.iter().map(|key| key.name.as_slice()).collect::<Vec<_>>(), [b"Id".as_slice(), b"secret"]);

    let sql = b"SELECT * FROM db.indexed a JOIN db.indexed b USING (__substr2_19)";
    let syntax = parse_query(sql);
    let query = bind_query(syntax.root(), sql, BindingContext::default(), &TestCatalog).unwrap().unwrap();
    let Some((_, Source::Join { keys, .. })) = query.sources.nodes.last() else { panic!("expected a join") };
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].name, b"__substr2_19");
}

#[test]
fn checks_derived_column_names_after_applying_the_alias_list() {
    for (sql, duplicate) in [
        (b"SELECT q.* FROM (SELECT Id AS n, secret AS n FROM db.tab) q".as_slice(), b"n".as_slice()),
        (b"SELECT q.* FROM (SELECT Id, secret FROM db.tab) q(K, k)".as_slice(), b"k".as_slice()),
    ] {
        let parsed = parse_query(sql);
        assert!(matches!(
            bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
            Err(e) if diagnostic(&e).state == SqlState::DUPLICATE_COLUMN
                && diagnostic(&e).message == format!("column \"{}\" specified more than once", String::from_utf8_lossy(duplicate))
        ));
    }
}

#[test]
fn resolves_common_tables_in_definition_order_and_through_nested_scopes() {
    let sql = b"WITH tab(k) AS (SELECT Id FROM db.tab), q AS (SELECT k FROM tab)
        SELECT q.k,
          (WITH q AS (SELECT secret AS k FROM db.tab) SELECT q.k FROM q WHERE q.k=tab.k)
        FROM tab JOIN q ON q.k=tab.k";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let [tab, q] = bound.common_tables.as_slice() else { panic!("expected two definitions") };
    assert_eq!(tab.column_aliases, &[b"k".as_slice()]);
    assert!(matches!(&tab.query.relations[0], RangeTableEntry::Table(table) if table.id == Oid(910)));
    assert!(matches!(
        q.query.relations[0],
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 0 }, .. }
    ));
    assert!(matches!(
        bound.relations[1],
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 1 }, .. }
    ));
    let inner = &bound.subqueries[0];
    assert!(matches!(
        inner.relations[0],
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 0 }, .. }
    ));
    assert!(matches!(
        &inner.filter[0],
        Predicate::Compare { right: Expr::OuterColumn { levels: 1, .. }, .. }
    ));

    let sql = b"WITH q AS (SELECT Id FROM db.tab) SELECT d.Id FROM
        (WITH r AS (SELECT secret FROM db.tab) SELECT Id FROM q) d";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let RangeTableEntry::Derived { query, .. } = &bound.relations[0] else {
        panic!("expected a derived table");
    };
    assert!(matches!(
        query.relations[0],
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 1, index: 0 }, .. }
    ));
}

#[test]
fn write_sources_and_filter_subqueries_respect_common_table_shadowing() {
    let context = || StatementContext {
        query: BindingContext { default_schema: b"db", ..BindingContext::default() },
        safe_updates: false,
    };
    let sql = b"WITH tab(k) AS (SELECT Id FROM db.tab) UPDATE db.tab d JOIN tab q ON d.Id=q.k SET d.Id=q.k";
    let syntax = parse_query(sql);
    let Some(BoundStatement::Update(update)) =
        bind_statement(syntax.root(), sql, context(), &TestCatalog).unwrap() else {
            panic!("expected a bound update");
        };
    assert!(matches!(&update.from.relations[..], [RangeTableEntry::Table(target),
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 0 }, .. }]
        if target.id == Oid(910)));
    assert_eq!(update.assignments[0].target.catalog_id(), Some(CatalogColumnId(19)));

    let sql = b"WITH tab(k) AS (SELECT Id FROM db.tab) DELETE FROM db.tab WHERE Id IN (SELECT k FROM tab)";
    let syntax = parse_query(sql);
    let Some(BoundStatement::Delete(delete)) =
        bind_statement(syntax.root(), sql, context(), &TestCatalog).unwrap() else {
            panic!("expected a bound delete");
        };
    assert!(matches!(delete.from.subqueries[0].relations[0],
        RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 0 }, .. }));
    let sql = b"WITH tab AS (SELECT Id FROM db.tab) UPDATE tab t SET missing=unknown_col";
    let syntax = parse_query(sql);
    assert!(matches!(bind_statement(syntax.root(), sql, context(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
            && diagnostic(&e).table.as_deref() == Some("t")));
    let sql = b"WITH tab AS (SELECT Id FROM db.tab) DELETE FROM tab t WHERE unknown_col=1";
    let syntax = parse_query(sql);
    assert!(matches!(bind_statement(syntax.root(), sql, context(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::FEATURE_NOT_SUPPORTED
            && diagnostic(&e).table.as_deref() == Some("t")));
}

#[test]
fn checks_unused_definitions_and_keeps_explicit_cte_alias_case() {
    let sql = b"WITH q(k,K) AS (SELECT Id, secret FROM db.tab) SELECT q.* FROM q";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    assert_eq!(query.projection[0].display_name.as_ref(), b"k");
    assert_eq!(query.projection[1].display_name.as_ref(), b"K");

    let sql = b"WITH q(k) AS (SELECT Id, secret FROM db.tab) SELECT 1";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR
    ));
}

#[test]
fn binds_set_branches_with_common_tables_and_orders_by_the_first_output() {
    let sql = b"WITH q AS (SELECT Id FROM db.tab)
        SELECT Id AS k FROM q
        UNION ALL
        (WITH r AS (SELECT Id FROM q) SELECT Id FROM r UNION ALL SELECT NULL FROM db.tab)
        ORDER BY k DESC LIMIT 3";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let set = bound.set.as_ref().expect("set query");
    assert!(set.operator == parser::SetOperator::UnionAll);
    let SetInput::Compound(branches) = &set.input else { panic!("expected compound query") };
    assert_eq!(branches.len(), 2);
    assert!(branches[1].pull_up);
    assert!(matches!(
        &branches[0].query.relations[0],
        RangeTableEntry::CommonTable { reference: CommonTableRef { index: 0, .. }, .. }
    ));
    assert_eq!(bound.projection[0].display_name.as_ref(), b"k");
    assert!(matches!(
        &bound.order[0].expression,
        Expr::OutputRef { index: OutputOrdinal(0), ty: Some(ty) }
            if ty.scalar == ScalarType::Integer(Signed(Bits32)) && ty.nullable
    ));
    assert!(bound.order[0].descending);
    assert!(bound.limit.is_some());
}

#[test]
fn diagnoses_set_width_and_rejects_table_qualifiers_in_global_order() {
    let sql = b"SELECT Id FROM db.tab UNION SELECT Id, secret FROM db.tab";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR
    ));

    let sql = b"SELECT Id FROM db.tab UNION SELECT Id FROM db.tab ORDER BY db.tab.Id";
    let parsed = parse_query(sql);
    assert!(matches!(
        bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
        Err(e) if matches!(e.downcast_ref(), Some(LookupError::SetOrderTable(name)) if name == b"tab")
    ));
}

#[test]
fn correlates_an_inner_set_order_to_the_outer_set_output() {
    let sql = b"SELECT Id AS k FROM db.tab UNION ALL SELECT Id FROM db.tab
        ORDER BY (SELECT 1 UNION SELECT 2 ORDER BY k LIMIT 1)";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Expr::Subquery { index, .. } = bound.order[0].expression else {
        panic!("expected a scalar subquery");
    };
    assert!(matches!(
        bound.subqueries[index].order[0].expression,
        Expr::OuterOutput { levels: 1, index: OutputOrdinal(0), .. }
    ));
}

#[test]
fn binds_constant_union_rows_and_preserves_prepare_shape() {
    let sql = b"SELECT 2 AS k, NULL AS v UNION ALL SELECT 1, 3 ORDER BY k LIMIT 2";
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap().unwrap();
    let set = query.set.unwrap();
    let SetInput::Values { rows, .. } = set.input else { panic!("expected VALUES rows") };
    assert!(matches!(&rows[..], [
        Expr::SignedInteger { value: 2, .. }, Expr::Null,
        Expr::SignedInteger { value: 1, .. }, Expr::SignedInteger { value: 3, .. },
    ]));
    assert_eq!(query.projection[0].display_name.as_ref(), b"k");
    assert!(matches!(query.order[0].expression, Expr::OutputRef { index: OutputOrdinal(0), .. }));

    let query = bind_query(
        parsed.root(), sql, BindingContext { allow_union_values: false, ..BindingContext::default() },
        &TestCatalog,
    ).unwrap().unwrap();
    assert!(matches!(query.set.unwrap().input, SetInput::Compound(_)));
}

#[test]
fn constant_union_checks_the_write_target_before_later_rows() {
    let sql = b"SELECT 1 UNION ALL SELECT 2,3";
    let parsed = parse_query(sql);
    let columns = [
        ValuesTargetColumn { table: b"dst", name: b"g", generated: true },
        ValuesTargetColumn { table: b"dst", name: b"id", generated: false },
    ];
    let context = BindingContext { values_target: &columns, ..BindingContext::default() };
    assert!(matches!(
        bind_query(parsed.root(), sql, context, &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR
    ));
    let context = BindingContext { values_target: &columns[..1], ..context };
    assert!(matches!(
        bind_query(parsed.root(), sql, context, &TestCatalog),
        Err(e) if diagnostic(&e).state == SqlState::GENERATED_ALWAYS
            && diagnostic(&e).table.as_deref() == Some("dst")
            && diagnostic(&e).column.as_deref() == Some("g")
    ));
}

#[test]
fn binds_decimal_and_utf8_literals_in_constant_union_rows() {
    let sql = "SELECT 0.08 AS n, 'ø' AS k UNION ALL SELECT 10.21, 'x'".as_bytes();
    let parsed = parse_query(sql);
    let query = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let SetInput::Values { rows, .. } = query.set.unwrap().input else {
        panic!("expected VALUES rows");
    };
    assert!(matches!(&rows[0], Expr::Literal(value)
        if value.bytes.as_ref() == b"0.08" && value.ty.precision == 2 && value.ty.scale == 2));
    assert!(matches!(&rows[1], Expr::Literal(value)
        if value.bytes.as_ref() == "ø".as_bytes() && value.ty.length == 1 && value.ty.collation == 45));
    assert!(matches!(&rows[2], Expr::Literal(value) if value.ty.precision == 4));
}

#[test]
fn recursive_cte_binds_the_working_table_to_nullable_anchor_columns() {
    let sql = b"WITH RECURSIVE cap AS (SELECT Id AS high FROM db.tab),
        seq(n) AS (
            SELECT Id FROM db.tab WHERE Id=1
            UNION ALL SELECT seq.n+1 FROM seq JOIN cap ON seq.n<cap.high
        ) SELECT n FROM seq ORDER BY n";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let sequence = &bound.common_tables[1];
    let set = sequence.query.set.as_ref().expect("recursive set");
    let SetInput::Recursive(branches) = &set.input else { panic!("expected recursive query") };
    assert!(matches!(
        &branches[1].relations[..],
        [RangeTableEntry::WorkingTable { name, .. },
         RangeTableEntry::CommonTable { reference: CommonTableRef { levels: 0, index: 0 }, .. }]
         if name == b"seq"
    ));
    assert!(matches!(
        &bound.projection[0].expression,
        Expr::Column(ColumnRef::Column(Var { ty, .. }))
            if ty.scalar == ScalarType::Integer(Signed(Bits32)) && ty.nullable
    ));
}

#[test]
fn recursive_cte_validates_its_anchor_and_reference_position() {
    for (sql, expected) in [
        (b"WITH RECURSIVE q(n) AS (SELECT n FROM q UNION ALL SELECT 1) SELECT n FROM q".as_slice(), "recursive reference in the non-recursive term"),
        (b"WITH RECURSIVE q(n) AS (SELECT 1 UNION ALL SELECT n FROM (SELECT n FROM q) t) SELECT n FROM q".as_slice(), "recursive reference inside a subquery"),
        (b"WITH RECURSIVE q(n) AS (SELECT 1 UNION ALL SELECT r.n FROM db.tab t LEFT JOIN q r ON r.n=t.Id) SELECT n FROM q".as_slice(), "recursive reference on the nullable side of an outer join"),
    ] {
        let parsed = parse_query(sql);
        let result = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog);
        let error = result.err().expect("invalid recursion");
        assert_eq!(diagnostic(&error).state, SqlState::INVALID_RECURSION);
        assert_eq!(diagnostic(&error).message, expected);
    }
}

#[test]
fn binds_the_nearest_outer_relation_with_a_scope_distance() {
    let sql = b"SELECT outer_t.Id, (SELECT (SELECT outer_t.Id + inner_t.Id) FROM db.tab inner_t WHERE inner_t.Id=outer_t.Id) AS v FROM db.tab outer_t";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let [inner] = bound.subqueries.as_slice() else {
        panic!("expected the scalar child");
    };
    let [deep] = inner.subqueries.as_slice() else {
        panic!("expected the nested scalar child");
    };
    let Expr::Arithmetic(ref op) = deep.projection[0].expression else {
        panic!("expected the expression referencing two outer blocks");
    };
    assert!(matches!(
        op.left,
        Expr::OuterColumn { levels: 2, value: ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. }) }
    ));
    assert!(matches!(
        op.right,
        Expr::OuterColumn { levels: 1, value: ColumnRef::Column(Var { identity: ColumnIdentity::Catalog(CatalogColumnId(19)), .. }) }
    ));
}

#[test]
fn checks_query_operand_width_before_encoding() {
    for (sql, width) in [
        (b"SELECT (SELECT Id, secret FROM db.tab)".as_slice(), 1),
        (b"SELECT Id FROM db.tab WHERE (Id, secret) IN (SELECT Id FROM db.tab)".as_slice(), 2),
    ] {
        let parsed = parse_query(sql);
        assert!(matches!(
            bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog),
            Err(e) if diagnostic(&e).state == SqlState::SYNTAX_ERROR
                && diagnostic(&e).message == format!("subquery must return {width} column{}", if width == 1 { "" } else { "s" })
        ));
    }
}

#[test]
fn keeps_row_width_for_compared_subquery_results() {
    let sql = b"SELECT (SELECT Id, secret FROM db.tab LIMIT 1) IN (SELECT Id, secret FROM db.tab)";
    let parsed = parse_query(sql);
    let bound = bind_query(parsed.root(), sql, BindingContext::default(), &TestCatalog)
        .unwrap()
        .unwrap();
    let Expr::Predicate(ref predicate) = bound.projection[0].expression else {
        panic!("expected a quantified comparison");
    };
    let Predicate::Compare { left, right, .. } = predicate.as_ref() else {
        panic!("expected two row operands");
    };
    assert!(matches!(left, Expr::Subquery { width: 2, kind: query::SubqueryKind::Scalar, .. }));
    assert!(matches!(
        right,
        Expr::Quantified { query, any: true }
            if matches!(query.as_ref(), Expr::Subquery { width: 2, kind: query::SubqueryKind::Set, .. })
    ));
}

use catalog_types::Oid;
use std::num::NonZeroU64;
const TEST_VERSION: NonZeroU64 = NonZeroU64::new(13).unwrap();

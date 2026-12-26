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
use crate::catalog::{Builtins, FunctionCatalog};
use ::sql_types::postgres::{
    builtins::{procedure, CASTS, OPERATORS, PROCEDURES},
    routines::{routine, CallName, Cast, ProcedureKind, Routine},
    Oid,
};
use ::sql_types::SqlType;

#[derive(Default)]
pub(super) struct Catalog {
    inference: ParameterInference,
    numeric_operators_only: bool,
    cast_lookups: std::cell::RefCell<Vec<(Oid, Oid)>>,
}

impl ParameterFacts for Catalog {
    fn parameter(&self, index: usize) -> ParameterLookup {
        ParameterLookup::Prepare(self.inference.get(index))
    }

    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}

impl CatalogSnapshot for Catalog {
    fn builtins(&self) -> Option<&dyn Builtins> {
        Some(self)
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        TestCatalog.read_tables(names)
    }
}

impl Builtins for Catalog {
    fn require_execute(&self, _: Oid) -> error::Result<()> { Ok(()) }
    fn current_schema(&self) -> error::Result<Option<&str>> { Ok(Some("public")) }
    fn cast_function(&self, _: Oid) -> error::Result<std::sync::Arc<query::SqlFunction>> {
        Err(sql_error::unsupported())
    }
    fn type_label(&self, oid: Oid) -> error::Result<String> {
        Ok(oid.display_name().into())
    }

    fn parameter_inference(&self) -> &ParameterInference {
        &self.inference
    }

    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool> {
        Ok(matches!(schema, None | Some("pg_catalog")))
    }

    fn type_oid(&self, _: Option<&str>, name: &str) -> error::Result<Option<Oid>> {
        if name == "order_state" {
            return Ok(Some(Oid(13070)));
        }
        self.lookup_type(name)
    }

    fn collation_oid(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(match name {
            "C" => Some(Oid::C_COLLATION),
            "default" => Some(Oid::DEFAULT_COLLATION),
            _ => None,
        })
    }

    fn composite_fields(&self, _: Oid) -> error::Result<Vec<(String, SqlType)>> {
        Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "unsupported test lookup").into())
    }

    fn regclass_input(&self, _: &str) -> error::Result<Oid> {
        Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "unsupported test lookup").into())
    }

    fn array_type_oid(&self, element: Oid) -> error::Result<Option<Oid>> {
        Ok(element.array_type())
    }

    fn operator_function(
        &self,
        _: Option<&str>,
        _: &str,
        _: Oid,
        _: Oid,
    ) -> error::Result<Option<(Oid, query::Candidate)>> {
        Ok(None)
    }

    fn function_candidates(
        &self,
        _: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> error::Result<Vec<query::Candidate>> {
        Ok(self
            .candidates(CallName::Function(name), args)?
            .into_iter()
            .map(query::Candidate::Builtin)
            .collect())
    }

    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[Oid]) -> error::Result<Option<Oid>> {
        if !self.builtin_namespace(schema)? {
            return Ok(None);
        }
        Ok(PROCEDURES.iter().find(|proc| proc.name() == name && proc.args() == args).map(|proc| proc.oid))
    }

    fn procedure_oids(&self, _: Option<&str>, _: &str) -> error::Result<Vec<Oid>> {
        Ok(Vec::new())
    }
    fn procedure_name_exists(&self, _: &str) -> error::Result<bool> {
        Ok(false)
    }
}

impl FunctionCatalog for Catalog {
    type Error = error::Error;

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(Oid::BUILTINS.iter().copied().find(|ty| ty.name() == name))
    }

    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<Cast>> {
        self.cast_lookups.borrow_mut().push((from, to));
        Ok(CASTS
            .iter()
            .find(|c| c.source == from && c.target == to)
            .copied())
    }

    fn preference(&self, ty: Oid) -> error::Result<(u8, bool)> {
        Ok((ty.category().as_bytes()[0], ty.preferred()))
    }

    fn candidates(&self, name: CallName<'_>, args: &[Option<Oid>]) -> error::Result<Vec<Routine>> {
        Ok(match name {
            CallName::Function("test_procedure") => vec![Routine {
                kind: ProcedureKind::Procedure,
                ..routine(procedure::UPPER).unwrap()
            }],
            CallName::Function("invalid_arg") => vec![Routine {
                args: &[Oid(13070)],
                ..routine(procedure::INT4_FROM_INT8).unwrap()
            }],
            CallName::Function("invalid_result") => vec![Routine {
                result: Oid(13070),
                ..routine(procedure::INT4_FROM_INT8).unwrap()
            }],
            CallName::Function(name) => PROCEDURES
                .iter()
                .filter(|entry| entry.name() == name)
                .filter_map(|entry| routine(entry.oid))
                .filter(|proc| proc.accepts_arity(args.len()))
                .collect(),
            CallName::Operator(symbol) => {
                let candidates: Vec<_> = OPERATORS
                    .iter()
                    .filter(|entry| entry.name.symbol() == symbol && entry.procedure.args().len() == args.len())
                    .map(|entry| Routine {
                        operator: Some(entry.oid),
                        ..routine(entry.procedure.oid).unwrap()
                    })
                    .filter(|proc| !self.numeric_operators_only || proc.executable && proc.args.iter().all(|oid| oid.category() == "N"))
                    .collect();
                // Match the catalog's exact lookup for a single unknown operand.
                if let [Some(known), None] | [None, Some(known)] = args {
                    if let Some(exact) = candidates.iter().find(|p| p.args == [*known, *known]) {
                        return Ok(vec![*exact]);
                    }
                }
                candidates
            }
        })
    }
}

fn parse_postgres(sql: &str) -> Parsed {
    parse(
        sql.as_bytes(),
        SqlMode {
            ..Default::default()
        },
        ParseMode::Sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .unwrap_or_else(|_| panic!("failed to parse {sql}"))
}

fn inspect_query<T>(sql: &str, inspect: impl FnOnce(Query<'_>) -> T) -> error::Result<T> {
    let parsed = parse_postgres(sql);
    let bound = bind_native_read(
        parsed.root(),
        sql.as_bytes(),
        BindingContext::default(),
        &Catalog::default(),
    )?
    .unwrap_or_else(|| panic!("failed to bind {sql}"));
    Ok(inspect(bound))
}

fn projection<T>(
    sql: &str,
    output: impl Fn(query::TargetEntry<'_>) -> T,
) -> error::Result<Vec<T>> {
    inspect_query(sql, |query| query.projection.into_iter().map(output).collect())
}

fn declarations(sql: &str) -> error::Result<Vec<SqlType>> {
    projection(sql, |column| column.sql_type.expect("typed projection"))
}

#[test]
fn a_shared_numeric_parameter_has_independent_cast_modifiers() {
    let result = declarations(
        "SELECT $1::numeric(9,2), $1::numeric(10,3), $1::numeric(9,3)::numeric(9,2), $1",
    )
    .unwrap();
    assert_eq!(result[0].typmod(), 589_830);
    assert_eq!(result[1], SqlType::numeric(10, 3).unwrap());
    assert_eq!(result[2], result[0]);
    assert_eq!(result[3], Oid::NUMERIC.sql_type());
}

#[test]
fn a_bare_output_conflicts_with_later_inference_but_can_reuse_an_earlier_type() {
    for name in ["int2", "int4", "numeric(9,2)"] {
        let sql = format!("SELECT $1, $1::{name}");
        assert_eq!(
            diagnostic(&declarations(&sql).unwrap_err()).state,
            SqlState::AMBIGUOUS_PARAMETER
        );
        let sql = format!("SELECT $1::{name}, $1");
        let result = declarations(&sql).unwrap();
        assert_eq!(result[0].without_typmod(), result[1]);
    }
}

#[test]
fn unconstrained_parameter_uses_must_match_the_final_parameter_type() {
    for expression in ["concat($1)", "count($1)", "pg_typeof($1)"] {
        let sql = format!("SELECT {expression}");
        let error = declarations(&sql).unwrap_err();
        assert_eq!(diagnostic(&error).state, SqlState::INDETERMINATE_DATATYPE, "{sql}");
    }
    for expression in [
        "concat($1, $1::int4)",
        "concat($1, $2, $2::int4)",
        "upper(concat($1)), $1::text",
        "pg_typeof($1), $1::int4",
    ] {
        let sql = format!("SELECT {expression}");
        let error = declarations(&sql).unwrap_err();
        assert_eq!(diagnostic(&error).state, SqlState::AMBIGUOUS_PARAMETER, "{sql}");
    }
    assert_eq!(
        declarations("SELECT concat($1::int4, $1), pg_typeof($1)").unwrap(),
        [Oid::TEXT.sql_type(), Oid::REGTYPE.sql_type()]
    );
}

#[test]
fn write_filters_check_unconstrained_parameters_after_binding() {
    let sql = "DELETE FROM db.tab WHERE concat($1) = 'x'";
    let parsed = parse_postgres(sql);
    let target = write_target(parsed.root()).unwrap();
    let context = StatementContext { target: None, query: BindingContext::default(), safe_updates: false };
    let error = target
        .bind(parsed.root(), sql.as_bytes(), context, &Catalog::default())
        .err()
        .expect("unresolved parameter");
    assert_eq!(diagnostic(&error).state, SqlState::INDETERMINATE_DATATYPE);
}

#[test]
fn projections_preserve_modifiers_and_apply_collate_only_at_its_use() {
    let result = declarations(
        r#"SELECT label, amount, label COLLATE "C",
                  amount * 2, (amount * 2)::numeric(10,2)
           FROM (SELECT NULL::numeric(9,2) AS amount, 'A'::varchar(20) AS label) q"#,
    )
    .unwrap();
    assert_eq!(result.len(), 5);
    assert_eq!(result[0], Oid::VARCHAR.declared(20).unwrap());
    assert_eq!(result[0].collation_oid(), Oid::DEFAULT_COLLATION);
    assert_eq!(result[1], SqlType::numeric(9, 2).unwrap());
    let label = &result[2];
    assert_eq!(
        (label.oid(), label.typmod(), label.collation_oid()),
        (Oid::VARCHAR, 24, Oid::C_COLLATION)
    );
    assert_eq!(result[3], Oid::NUMERIC.sql_type());
    assert_eq!(result[4].typmod(), 655_366);
}

#[test]
fn subquery_and_union_preserve_only_shared_modifiers() {
    let expected = [SqlType::numeric(9, 2).unwrap()];
    assert_eq!(
        declarations("SELECT (SELECT NULL::numeric(9,2))").unwrap(),
        expected
    );
    assert_eq!(
        declarations("SELECT NULL::numeric(9,2) UNION ALL SELECT NULL::numeric(9,2)").unwrap(),
        expected
    );
    assert_eq!(
        declarations("SELECT NULL::numeric(9,2) UNION ALL SELECT NULL::numeric(10,2)").unwrap(),
        [Oid::NUMERIC.sql_type()]
    );
}

#[test]
fn explicit_collations_are_validated_by_identity_even_with_the_same_ordering() {
    for (sql, state) in [
        (
            r#"SELECT 'a' COLLATE "C" = 'a' COLLATE "default""#,
            SqlState::COLLATION_MISMATCH,
        ),
        (r#"SELECT 1 COLLATE "C""#, SqlState::DATATYPE_MISMATCH),
        (
            "SELECT 'a' COLLATE utf8_bin",
            SqlState::UNDEFINED_OBJECT,
        ),
        (
            "SELECT 1::numeric(1001,2)",
            SqlState::INVALID_PARAMETER_VALUE,
        ),
    ] {
        assert_eq!(
            diagnostic(&declarations(sql).unwrap_err()).state,
            state,
            "{sql}"
        );
    }
}

#[test]
fn unknown_names_and_unsupported_implementations_have_distinct_errors() {
    for (sql, expected) in [
        (
            "SELECT 'queued'::order_state",
            SqlState::FEATURE_NOT_SUPPORTED,
        ),
        ("SELECT 'queued'::missing_state", SqlState::UNDEFINED_OBJECT),
        ("SELECT test_procedure('a')", SqlState::WRONG_OBJECT_TYPE),
        ("SELECT invalid_arg('a')", SqlState::FEATURE_NOT_SUPPORTED),
        (
            "SELECT invalid_result('a')",
            SqlState::FEATURE_NOT_SUPPORTED,
        ),
        ("SELECT 1::varchar(0)", SqlState::INVALID_PARAMETER_VALUE),
    ] {
        assert_eq!(
            diagnostic(&declarations(sql).unwrap_err()).state,
            expected,
            "{sql}"
        );
    }
}

#[test]
fn common_length_survives_collation_selection_and_nullif_uses_the_operator_type() {
    let result = declarations(
        r#"SELECT COALESCE('a'::varchar(20) COLLATE "C", 'b'::varchar(20)),
                  NULLIF('x'::varchar(20), 'y'::varchar(20))"#,
    )
    .unwrap();
    assert_eq!(
        (result[0].typmod(), result[0].collation_oid()),
        (24, Oid::C_COLLATION)
    );
    assert_eq!(result[1], Oid::TEXT.sql_type());
}

#[test]
fn union_of_collated_literals_retains_the_shared_varchar_length() {
    let result =
        declarations(r#"SELECT 'x'::varchar(20) COLLATE "C" UNION ALL SELECT 'a'::varchar(20)"#)
            .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].builtin(), Some(Oid::VARCHAR));
    assert_eq!(
        (result[0].typmod(), result[0].collation_oid()),
        (24, Oid::C_COLLATION)
    );
}

#[test]
fn row_constructor_keeps_the_type_of_a_null_field() {
    let types = declarations("SELECT ROW(1, NULL::int4)").unwrap();
    assert_eq!(types.len(), 1);
    assert_eq!(types[0].oid(), Oid::RECORD);
    assert_eq!(
        types[0].record_fields().unwrap(),
        &[("f1".to_owned(), Oid::INT4.sql_type()), ("f2".to_owned(), Oid::INT4.sql_type())]
    );
}

#[test]
fn values_keep_boolean_and_numeric_identities_and_promote_integer_columns() {
    let types = declarations(
        "VALUES (1,2147483648,TRUE,18446744073709551615),(9223372036854775807,3,FALSE,1)",
    )
    .unwrap();
    assert_eq!(
        types,
        [
            Oid::INT8.sql_type(),
            Oid::INT8.sql_type(),
            Oid::BOOL.sql_type(),
            Oid::NUMERIC.sql_type()
        ]
    );
}

#[test]
fn an_exact_procedure_precedes_a_type_name_cast_only_for_a_matching_signature() {
    let sql = "SELECT pg_catalog.int4(1::int8), pg_catalog.int4('4'), pg_catalog.int4('5'::text)";
    inspect_query(sql, |query| {
        let function = |index: usize| match &query.projection[index].expression {
            Expr::Call { function, .. } => function,
            _ => panic!("expected a bound call"),
        };
        assert!(matches!(function(0), query::Function::Procedure(reference)
            if reference.oid == procedure::INT4_FROM_INT8));
        assert!(matches!(function(1), query::Function::Cast));
        assert!(matches!(function(2), query::Function::Cast));
    }).unwrap();
    let error = declarations("SELECT pg_catalog.int4(DISTINCT '4')").unwrap_err();
    assert_eq!(diagnostic(&error).state, SqlState::AMBIGUOUS_FUNCTION);
}

#[test]
fn materializing_the_winning_overload_does_not_probe_casts_again() {
    let catalog = Catalog::default();
    let sql = "SELECT sqrt(9)";
    let parsed = parse_postgres(sql);
    let bound = bind_native_read(
        parsed.root(),
        sql.as_bytes(),
        BindingContext::default(),
        &catalog,
    ).unwrap().unwrap();
    // Both numeric candidates are viable. Only float8's conversion survives.
    let mut lookups = catalog.cast_lookups.take();
    lookups.sort_unstable();
    assert_eq!(lookups, [(Oid::INT4, Oid::FLOAT8), (Oid::INT4, Oid::NUMERIC)]);
    let Expr::Call { function: query::Function::Procedure(reference), operands, .. } =
        &bound.projection[0].expression else { panic!("expected procedure") };
    assert_eq!(reference.oid, procedure::SQRT_FLOAT8);
    let [Expr::Call { function: query::Function::CatalogCast { cast, .. }, operands, .. }] =
        &**operands else { panic!("expected one conversion") };
    assert_eq!(cast.function, procedure::FLOAT8_FROM_INT4);
    assert!(matches!(&**operands, [Expr::SignedInteger { value: 9, .. }]));
}

#[test]
fn ordinary_calls_retain_actual_types_and_catalog_properties() {
    use ::sql_types::postgres::routines::{NullBehavior, Volatility};
    let sql = "SELECT current_schema, current_schema(), pg_typeof(NULL::int4), pg_typeof('x'),
                      lower(NULL), concat(NULL, 'x'::varchar(4), 7), current_setting('missing',true)";
    let calls = projection(sql, |target| {
        let Expr::Call { function: query::Function::Procedure(reference), operands, nullable, .. } =
            target.expression else { panic!("expected ordinary procedure") };
        (reference, reference.argument_types(&operands), nullable)
    }).unwrap();
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[0].0.oid, procedure::CURRENT_SCHEMA);
    assert_eq!(calls[0].0.volatility, Volatility::Stable);
    assert!(calls[0].1.is_empty() && calls[0].2);
    assert_eq!(calls[2].0.oid, procedure::PG_TYPEOF);
    assert_eq!(calls[2].0.null_behavior, NullBehavior::CalledOnNullInput);
    assert_eq!(calls[2].1.as_ref(), [Oid::INT4.sql_type()]);
    assert!(!calls[2].2);
    assert_eq!(calls[3].1.as_ref(), [Oid::UNKNOWN.sql_type()]);
    assert_eq!(calls[4].0.null_behavior, NullBehavior::Strict);
    assert_eq!(calls[4].1.as_ref(), [Oid::TEXT.sql_type()]);
    assert!(calls[4].2);
    assert_eq!(calls[5].1.as_ref(), [
        Oid::UNKNOWN.sql_type(), Oid::VARCHAR.declared(4).unwrap(), Oid::INT4.sql_type(),
    ]);
    assert!(!calls[5].2);
    assert_eq!(calls[6].0.oid, procedure::CURRENT_SETTING_MISSING_OK);
    assert!(calls[6].2);
}

#[test]
fn volatility_and_collation_follow_arguments_through_nested_calls() {
    let sql = r#"SELECT lower('x' COLLATE "C"), current_schema(),
        upper(set_config('application_name', 'abc', false)),
        CASE WHEN true THEN 'x' ELSE current_setting('application_name') END,
        (65::regproc)::text, pg_collation_for('x' COLLATE "C")"#;
    let expressions = projection(sql, |target| target.expression).unwrap();
    assert!(expressions[0].is_immutable());
    assert!(expressions[1..5].iter().all(|value| !value.is_immutable()));
    for index in [0, 5] {
        let Expr::Call { operands, .. } = &expressions[index] else { panic!("expected call") };
        assert_eq!(query::input_collation(operands), Some(Oid::C_COLLATION));
    }
    assert_eq!(expressions[0].return_type().collation_oid(), Oid::C_COLLATION);
    assert_eq!(expressions[5].return_type().collation_oid(), Oid::C_COLLATION);
}

#[test]
fn square_root_binds_the_selected_procedure_without_an_operator() {
    let procedures = projection(
        "SELECT sqrt(9), pg_catalog.sqrt(9::numeric(6,2)), sqrt($1)",
        |column| {
            let Expr::Call { function: query::Function::Procedure(reference), .. } = column.expression else {
                panic!("expected a bound function call");
            };
            assert_eq!(reference.operator, None);
            reference.oid
        },
    )
    .unwrap();
    assert_eq!(procedures, [procedure::SQRT_FLOAT8, procedure::SQRT_NUMERIC, procedure::SQRT_FLOAT8]);
}

#[test]
fn unary_operators_preserve_order_and_both_catalog_identities() {
    let result = projection("SELECT -(+1)", |column| column.expression).unwrap();
    let mut expression = &result[0];
    for (operator, procedure) in [(558, procedure::INT4UM), (1918, procedure::INT4UP)] {
        let Expr::Call { function: query::Function::Procedure(reference), operands, .. } = expression else {
            panic!("expected a bound unary operator");
        };
        assert_eq!(reference.operator, Some(Oid(operator)));
        assert_eq!(reference.oid, procedure);
        let [operand] = &**operands else { panic!("expected one operand") };
        expression = operand;
    }
    assert!(matches!(expression, Expr::SignedInteger { value: 1, .. }));
    assert_eq!(declarations("SELECT +'1', +NULL").unwrap(), vec![Oid::FLOAT8.sql_type(); 2]);
    for (sql, state) in [
        ("SELECT +true", SqlState::UNDEFINED_FUNCTION),
        ("SELECT +'1'::text", SqlState::UNDEFINED_FUNCTION),
        ("SELECT -'1'", SqlState::AMBIGUOUS_FUNCTION),
        ("SELECT -NULL", SqlState::AMBIGUOUS_FUNCTION),
    ] {
        assert_eq!(diagnostic(&declarations(sql).unwrap_err()).state, state, "{sql}");
    }
}

#[test]
fn unknown_operands_use_the_visible_overloads_before_checking_execution_support() {
    for expression in [
        "NULL + NULL", "'1' - '2'", "NULL - NULL", "NULL * NULL", "NULL / NULL", "-NULL",
    ] {
        let sql = format!("SELECT {expression}");
        assert_eq!(
            diagnostic(&declarations(&sql).unwrap_err()).state,
            SqlState::AMBIGUOUS_FUNCTION,
            "{sql}",
        );
    }
    for (sql, expected) in [
        ("SELECT point_sub(NULL, NULL)", SqlState::UNDEFINED_FUNCTION),
        ("SELECT true + true", SqlState::UNDEFINED_FUNCTION),
    ] {
        assert_eq!(diagnostic(&declarations(sql).unwrap_err()).state, expected, "{sql}");
    }
    assert_eq!(declarations("SELECT interval_um(NULL)").unwrap(), [Oid::INTERVAL.sql_type()]);
    assert_eq!(declarations("SELECT jsonb_delete(NULL, 'a'::text, 'b'::text)").unwrap(),
        [Oid::JSONB.sql_type()]);
    assert_eq!(declarations("SELECT NULL - 'key'::text, jsonb_delete(NULL, 'key'::text)").unwrap(),
        [Oid::JSONB.sql_type(), Oid::JSONB.sql_type()]);
    assert_eq!(declarations("SELECT +NULL, 1 + NULL, NULL * 1").unwrap(),
        [Oid::FLOAT8, Oid::INT4, Oid::INT4].map(Oid::sql_type));
}

#[test]
fn unknown_arithmetic_follows_the_visible_operator_set() {
    // With only numeric overloads the preferred type wins. Restoring the
    // other categories makes the very same calls ambiguous.
    let numeric = Catalog { numeric_operators_only: true, ..Catalog::default() };
    let full = Catalog::default();
    for symbol in ["+", "-", "*", "/"] {
        let bind = |catalog: &Catalog| crate::overload::operator(catalog, symbol, Expr::Null, Expr::Null);
        assert_eq!(bind(&numeric).unwrap().sql_type(), Some(Oid::FLOAT8.sql_type()));
        let error = bind(&full).err().expect("ambiguous binary operator");
        assert_eq!(diagnostic(&error).state, SqlState::AMBIGUOUS_FUNCTION, "{symbol}");
    }
    let negate = |catalog: &Catalog| crate::overload::unary_operator(catalog, "-", Expr::Null);
    assert_eq!(negate(&numeric).unwrap().sql_type(), Some(Oid::FLOAT8.sql_type()));
    let error = negate(&full).err().expect("ambiguous unary operator");
    assert_eq!(diagnostic(&error).state, SqlState::AMBIGUOUS_FUNCTION);
}

#[test]
fn minus_folds_only_into_numeric_literals_before_integer_sizing() {
    let types = declarations(
        "SELECT -2147483648, + -2147483648, - +2147483648,
                -9223372036854775808, -(9223372036854775808), -(-9223372036854775808),
                -9223372036854775809, -1.25",
    ).unwrap();
    assert_eq!(types, [
        Oid::INT4, Oid::INT4, Oid::INT8, Oid::INT8, Oid::INT8,
        Oid::NUMERIC, Oid::NUMERIC, Oid::NUMERIC,
    ].map(Oid::sql_type));
}

#[test]
fn window_calls_bind_partition_and_order_in_the_input_scope() {
    let sql = r#"SELECT pg_catalog.row_number() OVER (PARTITION BY secret ORDER BY "Id" DESC)
                 FROM db.tab"#;
    inspect_query(sql, |query| {
        let Expr::Window(window) = &query.projection[0].expression else {
            panic!("expected a window call");
        };
        assert_eq!(window.function, routine(procedure::ROW_NUMBER).unwrap().into());
        assert_eq!(window.return_type, Some(Oid::INT8.sql_type()));
        assert!(!window.nullable);
        assert!(matches!(
            window.specification.partition.as_slice(),
            [Expr::Column(ColumnRef::Column(Var {
                identity: ColumnIdentity::Catalog(CatalogColumnId(20)), ..
            }))]
        ));
        assert!(matches!(
            window.specification.order.as_slice(),
            [SortKey {
                expression: Expr::Column(ColumnRef::Column(Var {
                    identity: ColumnIdentity::Catalog(CatalogColumnId(19)), ..
                })),
                descending: true,
                ..
            }]
        ));
    })
    .unwrap();

    let error = declarations("SELECT row_number() OVER (PARTITION BY missing ORDER BY 1) FROM db.tab")
        .unwrap_err();
    assert_eq!(diagnostic(&error).state, SqlState::UNDEFINED_COLUMN);

    let nested = declarations("SELECT row_number() OVER (PARTITION BY row_number() OVER () ORDER BY 1) FROM db.tab")
        .unwrap_err();
    assert_eq!(diagnostic(&nested).state, SqlState::WINDOWING_ERROR);
}

#[test]
fn derived_outputs_use_declared_window_and_aggregate_results() {
    for (sql, expected, nullable) in [
        (r#"SELECT n FROM (SELECT row_number() OVER (ORDER BY "Id") AS n FROM db.tab) d"#,
         Oid::INT8, false),
        (r#"SELECT n FROM (SELECT sum("Id") AS n FROM db.tab) d"#, Oid::INT8, true),
        ("SELECT n FROM (SELECT sum(secret) AS n FROM db.tab) d", Oid::NUMERIC, true),
    ] {
        let result = projection(sql, |target| (target.sql_type, target.expression.nullable())).unwrap();
        assert_eq!(result, [(Some(expected.sql_type()), nullable)], "{sql}");
    }
}

#[test]
fn resolves_named_window_inheritance_before_applying_its_keys() {
    let sql = r#"SELECT row_number() OVER w1 FROM db.tab
                 WINDOW w1 AS (w2 ORDER BY "Id"), w2 AS (PARTITION BY secret)"#;
    inspect_query(sql, |query| {
        let Expr::Window(window) = &query.projection[0].expression else {
            panic!("expected a window call");
        };
        assert!(matches!(
            query.named_window_columns.first(),
            Some(ColumnRef::Column(Var {
                identity: ColumnIdentity::Catalog(CatalogColumnId(20)), ..
            }))
        ));
        assert!(matches!(
            window.specification.partition.as_slice(),
            [Expr::Column(ColumnRef::Column(Var {
                identity: ColumnIdentity::Catalog(CatalogColumnId(20)), ..
            }))]
        ));
        assert!(matches!(
            window.specification.order.as_slice(),
            [SortKey {
                expression: Expr::Column(ColumnRef::Column(Var {
                    identity: ColumnIdentity::Catalog(CatalogColumnId(19)), ..
                })),
                descending: false,
                ..
            }]
        ));
    })
    .unwrap();
    let error = declarations(
        "SELECT row_number() OVER w FROM db.tab
         WINDOW w AS (ORDER BY missing), w1 AS (w2), w2 AS (w1)",
    )
    .unwrap_err();
    assert_eq!(diagnostic(&error).state, SqlState::UNDEFINED_COLUMN);
}

#[test]
fn aggregate_and_window_names_need_a_visible_signature() {
    for expression in ["var_pop(secret)", "stddev_samp(secret) OVER ()"] {
        let sql = format!("SELECT {expression} FROM db.tab");
        assert_eq!(declarations(&sql).unwrap(), [Oid::NUMERIC.sql_type()], "{sql}");
    }
    for (expression, result) in [
        ("bit_or(secret)", Oid::INT8),
        ("bit_and(secret)", Oid::INT8),
        ("bit_xor(secret) OVER (ORDER BY secret)", Oid::INT8),
        ("dense_rank() OVER ()", Oid::INT8),
        ("ntile(2) OVER (ORDER BY secret)", Oid::INT4),
        ("nth_value(secret, 2) OVER (ORDER BY secret)", Oid::INT8),
    ] {
        let sql = format!("SELECT {expression} FROM db.tab");
        assert_eq!(declarations(&sql).unwrap(), [result.sql_type()], "{sql}");
    }
    for expression in [
        "bit_or(secret::text)", "bit_and(secret::text)", "bit_xor(secret::text) OVER (ORDER BY secret)",
        "var_pop(secret::text)", "stddev_samp(secret::text) OVER ()",
        "ntile(secret::text) OVER (ORDER BY secret)", "nth_value(secret, secret::text) OVER (ORDER BY secret)",
    ] {
        let sql = format!("SELECT {expression} FROM db.tab");
        let error = declarations(&sql).unwrap_err();
        assert_eq!(diagnostic(&error).state, SqlState::UNDEFINED_FUNCTION, "{sql}");
    }
    let ordered = declarations("SELECT dense_rank(secret) OVER () FROM db.tab").unwrap_err();
    assert_eq!(diagnostic(&ordered).state, SqlState::WRONG_OBJECT_TYPE);
    // Bind arguments before deciding whether a call is an aggregate.
    for expression in [
        "stddev(DISTINCT absent)", "variance(DISTINCT absent) OVER ()",
        "bit_xor(DISTINCT absent) OVER ()",
    ] {
        let sql = format!("SELECT {expression} FROM db.tab");
        let error = declarations(&sql).unwrap_err();
        assert_eq!(diagnostic(&error).state, SqlState::UNDEFINED_COLUMN, "{sql}");
    }
}

#[test]
fn aggregate_and_window_modifiers_follow_the_resolved_kind() {
    for (sql, result) in [
        ("SELECT current_schema()", Oid::NAME),
        ("SELECT count(*)", Oid::INT8),
        ("SELECT row_number(*) OVER ()", Oid::INT8),
        ("SELECT sum(1) OVER ()", Oid::INT8),
        ("SELECT rank() OVER ()", Oid::INT8),
    ] {
        assert_eq!(declarations(sql).unwrap(), [result.sql_type()], "{sql}");
    }
    for (sql, state) in [
        ("SELECT current_schema(*)", SqlState::WRONG_OBJECT_TYPE),
        ("SELECT count()", SqlState::WRONG_OBJECT_TYPE),
        ("SELECT row_number()", SqlState::WRONG_OBJECT_TYPE),
        ("SELECT abs(1) OVER ()", SqlState::WRONG_OBJECT_TYPE),
        ("SELECT sum(sum(1))", SqlState::GROUPING_ERROR),
        ("SELECT sum(row_number() OVER ())", SqlState::GROUPING_ERROR),
    ] {
        assert_eq!(diagnostic(&declarations(sql).unwrap_err()).state, state, "{sql}");
    }
}

#[test]
fn binds_group_conflicts_and_having_in_clause_order() {
    let sql = r#"SELECT secret AS "Id", count(*) AS n FROM db.tab
                 GROUP BY "Id" HAVING "Id" > 0 AND n >= $1"#;
    assert_eq!(diagnostic(&declarations(sql).unwrap_err()).state, SqlState::UNDEFINED_COLUMN);
    let sql = r#"SELECT "Id" + 1 AS "Id", count(*) AS n FROM db.tab
                 GROUP BY "Id" HAVING "Id" > 0 AND count(*) >= $1"#;
    inspect_query(sql, |query| {
        let grouping = query.grouping.unwrap();
        assert!(matches!(
            grouping.keys[0].expression,
            Expr::Column(ColumnRef::Column(Var {
                identity: ColumnIdentity::Catalog(CatalogColumnId(19)), ..
            }))
        ));
        assert!(matches!(
            &query.having[0],
            Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(Var {
                    identity: ColumnIdentity::Catalog(CatalogColumnId(19)), ..
                })),
                ..
            }
        ));
        assert!(matches!(
            &query.having[1],
            Predicate::Compare {
                left: Expr::Aggregate(aggregate),
                right: Expr::Parameter(BoundParameter::Prepare { sql_type: Some(ty), index: 0 }),
                ..
            } if ty.oid() == Oid::INT8 && aggregate.function == Some(routine(procedure::COUNT_STAR).unwrap().into())
        ));
        assert!(query.warnings.is_empty());
        let Expr::Aggregate(aggregate) = &query.projection[1].expression else {
            panic!("expected an aggregate call");
        };
        assert_eq!(aggregate.function, Some(routine(procedure::COUNT_STAR).unwrap().into()));
        assert!(aggregate.arguments.is_empty());
    })
    .unwrap();
}

#[test]
fn having_uses_the_resolved_aggregate_and_comparison() {
    let sql = r#"SELECT "Id" AS bucket, sum(secret) AS total FROM db.tab
                 GROUP BY bucket HAVING total > 1"#;
    assert_eq!(diagnostic(&declarations(sql).unwrap_err()).state, SqlState::UNDEFINED_COLUMN);
    let sql = r#"SELECT "Id" AS bucket, sum(secret) AS total FROM db.tab
                 GROUP BY bucket HAVING sum(secret) > 1"#;
    inspect_query(sql, |query| {
        let Expr::Aggregate(aggregate) = &query.projection[1].expression else {
            panic!("expected an aggregate call");
        };
        assert_eq!(aggregate.function, Some(routine(procedure::SUM_INT8).unwrap().into()));
        let Predicate::Compare { operator, left, .. } = &query.having[0] else {
            panic!("expected a comparison");
        };
        assert!(matches!(operator, query::ComparisonOperator::Catalog(_)));
        assert_eq!(operator.operation(), Some(Comparison::Gt));
        assert!(matches!(left, Expr::Aggregate(call) if call.function == aggregate.function));
        assert_eq!(left.sql_type(), Some(Oid::NUMERIC.sql_type()));
    })
    .unwrap();
    let error = declarations(r#"SELECT count(*) FROM db.tab GROUP BY "Id" HAVING secret > 0"#)
        .unwrap_err();
    assert_eq!(diagnostic(&error).state, SqlState::GROUPING_ERROR);
}

#[test]
fn named_window_collects_columns_nested_in_calls_and_casts() {
    let sql = r#"SELECT row_number() OVER w FROM db.tab
                 WINDOW w AS (PARTITION BY abs(secret) ORDER BY ("Id" + 1)::bigint)"#;
    inspect_query(sql, |query| {
        let columns: Vec<_> = query.named_window_columns.iter().map(|column| {
            let ColumnRef::Column(column) = column else { panic!("expected an input column") };
            column.catalog_id().unwrap().0
        }).collect();
        assert_eq!(columns, [20, 19]);
    }).unwrap();
}

#[test]
fn numeric_calls_use_catalog_signatures_and_report_missing_functions() {
    let result = declarations("SELECT round(1::numeric/(1+2),8), round(1e0::float8)").unwrap();
    assert_eq!(result, [Oid::NUMERIC.sql_type(), Oid::FLOAT8.sql_type()]);
    assert_eq!(declarations("SELECT power(2,3)").unwrap(), [Oid::FLOAT8.sql_type()]);
    for expression in ["round(1::float8,2)", "json_extract('{}', '$')"] {
        let error = declarations(&format!("SELECT {expression}")).unwrap_err();
        assert_eq!(diagnostic(&error).state, SqlState::UNDEFINED_FUNCTION, "{expression}");
    }
}

#[test]
fn repeated_aliases_compare_the_bound_parameter_positions() {
    let error = declarations("SELECT abs($1::int4) AS x, abs($2::int4) AS x ORDER BY x")
        .unwrap_err();
    assert_eq!(diagnostic(&error).state, SqlState::AMBIGUOUS_COLUMN);
    declarations("SELECT abs($1::int4) AS x, abs($1::int4) AS x ORDER BY x").unwrap();
}

#[test]
fn ordered_array_aggregate_uses_the_element_type_and_preserves_sort_direction() {
    inspect_query("SELECT array_agg(1 ORDER BY 2 DESC NULLS LAST)", |query| {
        let Expr::Aggregate(aggregate) = &query.projection[0].expression else {
            panic!("expected a bound aggregate")
        };
        assert_eq!(aggregate.function.unwrap().oid, procedure::ARRAY_AGG);
        assert_eq!(aggregate.return_type, Some(Oid::INT4_ARRAY.sql_type()));
        let [key] = aggregate.order.as_slice() else {
            panic!("expected a single ordering key")
        };
        assert!(key.descending && !key.nulls_first);
        assert!(matches!(key.expression, Expr::SignedInteger { value: 2, .. }));
    }).unwrap();
}

#[test]
fn cast_targets_preserve_typmods_across_sql_input_paths() {
    let catalog = Catalog::default();
    let number = SqlType::numeric(9, -2).unwrap();
    let varchar = Oid::VARCHAR.declared(8).unwrap();
    for (spelling, oid, typmod) in [
        ("numeric(9,-2)", Oid::NUMERIC, number.typmod()),
        ("numeric(9,-2)[]", Oid::NUMERIC_ARRAY, number.typmod()),
        ("character varying(8)", Oid::VARCHAR, varchar.typmod()),
        ("bit", Oid::BIT, 1),
        ("pg_catalog.bit", Oid::BIT, -1),
        (r#""bit""#, Oid::BIT, -1),
        ("char", Oid::BPCHAR, 5),
        (r#""char""#, Oid::CHAR, -1),
    ] {
        assert_eq!(
            input_type(&catalog, spelling).unwrap(),
            (oid, typmod),
            "{spelling}"
        );
    }
    assert_eq!(
        declarations("SELECT NULL::numeric(9,-2), NULL::varchar(8)").unwrap(),
        [number.clone(), varchar.clone()],
    );
    let array = declarations("SELECT ARRAY[]::numeric(9,-2)[]").unwrap();
    assert_eq!(array[0].oid(), Oid::NUMERIC_ARRAY);
    assert_eq!(array[0].typmod(), number.typmod());
    assert_eq!(
        declarations(
            "SELECT n, v FROM json_to_record('{}'::json) AS x(n numeric(9,-2), v varchar(8))"
        )
        .unwrap(),
        [number, varchar],
    );
}

#[test]
fn cast_target_errors_keep_sqlstate_and_source_position() {
    let catalog = Catalog::default();
    for (ty, message) in [
        ("varchar(0)", "length for type varchar must be at least 1"),
        (
            "numeric(1001)",
            "NUMERIC precision 1001 must be between 1 and 1000",
        ),
        (
            "numeric(3,-1001)",
            "NUMERIC scale -1001 must be between -1000 and 1000",
        ),
    ] {
        let input = input_type(&catalog, ty).unwrap_err();
        let cast = declarations(&format!("SELECT NULL::{ty}")).unwrap_err();
        for failure in [&input, &cast] {
            let report = diagnostic(failure);
            assert_eq!(report.state, SqlState::INVALID_PARAMETER_VALUE);
            assert_eq!(report.message, message);
        }
        assert_eq!(
            cast.downcast_ref::<sql_error::LocatedDiagnostic>()
                .unwrap()
                .offset,
            "SELECT NULL::".len()
        );
    }
}

#[test]
fn cast_literal_validation_is_selective_and_preserves_the_literal_offset() {
    for (raw, ty) in [("bad", "int4"), ("{1,}", "int4[]")] {
        let sql = format!("SELECT '{raw}'::{ty}");
        let error = declarations(&sql).unwrap_err();
        let located = error
            .downcast_ref::<sql_error::LocatedDiagnostic>()
            .unwrap();
        assert_eq!(
            located.diagnostic.state,
            SqlState::INVALID_TEXT_REPRESENTATION
        );
        assert_eq!(located.offset, "SELECT ".len());
    }
    // Array element conversion and date parsing without a session are deferred.
    assert_eq!(
        declarations("SELECT '{bad}'::int4[], 'bad'::date").unwrap(),
        [Oid::INT4_ARRAY.sql_type(), Oid::DATE.sql_type()],
    );
}

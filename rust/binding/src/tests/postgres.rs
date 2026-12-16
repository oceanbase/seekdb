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
use crate::catalog::Builtins;
use ::sql_types::postgres::{
    routines::{CallName, Cast, ProcedureKind, Routine, ARITHMETIC, CASTS, FUNCTIONS, UNARY},
    Oid,
};
use ::sql_types::SqlType;
use std::cell::OnceCell;

#[derive(Default)]
struct Catalog {
    parameter: OnceCell<SqlType>,
}

impl ParameterFacts for Catalog {
    fn parameter(&self, index: usize) -> ParameterLookup {
        assert_eq!(index, 0);
        ParameterLookup::Prepare(self.parameter.get().cloned())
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
    fn infer_parameter(&self, slot: usize, ty: &SqlType) -> error::Result<()> {
        assert_eq!(slot, 0);
        if self.parameter.get_or_init(|| ty.clone()) != ty {
            return Err(
                Diagnostic::error(SqlState::AMBIGUOUS_PARAMETER, "conflicting types").into(),
            );
        }
        Ok(())
    }

    fn current_schema(&self) -> error::Result<Option<&str>> {
        Ok(Some("public"))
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

    fn procedure_oids(&self, _: &str) -> error::Result<Vec<Oid>> {
        Ok(Vec::new())
    }

    fn lookup_type(&self, name: &str) -> error::Result<Option<Oid>> {
        Ok(Oid::BUILTINS.iter().copied().find(|ty| ty.name() == name))
    }

    fn cast(&self, from: Oid, to: Oid) -> error::Result<Option<Cast>> {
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
                ..::sql_types::postgres::routines::routine(Oid(871)).unwrap()
            }],
            CallName::Function("invalid_arg") => vec![Routine {
                args: &[Oid(13070)],
                ..FUNCTIONS
                    .iter()
                    .find(|p| p.name == "int4")
                    .copied()
                    .unwrap()
            }],
            CallName::Function("invalid_result") => vec![Routine {
                result: Oid(13070),
                ..FUNCTIONS
                    .iter()
                    .find(|p| p.name == "int4")
                    .copied()
                    .unwrap()
            }],
            CallName::Function(name) => FUNCTIONS
                .iter()
                .copied()
                .filter(|proc| proc.name == name && proc.accepts_arity(args.len()))
                .collect(),
            CallName::Operator("=") => vec![Routine {
                operator: Some(Oid(98)),
                ..::sql_types::postgres::routines::routine(Oid(67)).unwrap()
            }],
            CallName::Operator(symbol) if args.len() == 1 => UNARY
                .iter()
                .filter(|(_, name, _)| *name == symbol)
                .map(|&(operator, _, proc)| Routine { operator: Some(operator), ..proc })
                .collect(),
            CallName::Operator(symbol) => ARITHMETIC
                .iter()
                .filter(|(_, op, _)| op.symbol() == symbol)
                .map(|(_, _, proc)| *proc)
                .collect(),
        })
    }
}

fn projection<T>(
    sql: &str,
    output: impl Fn(query::TargetEntry<'_>) -> T,
) -> error::Result<Vec<T>> {
    let input = sql.as_bytes();
    let parsed = parse(
        input,
        SqlMode {
            postgres: true,
            ..Default::default()
        },
        ParseMode::Sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .unwrap_or_else(|_| panic!("failed to parse {sql}"));
    let bound = bind_native_read(
        parsed.root(),
        input,
        BindingContext::default(),
        &Catalog::default(),
    )?
    .unwrap_or_else(|| panic!("failed to bind {sql}"));
    Ok(bound.projection.into_iter().map(output).collect())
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
            SqlState::FEATURE_NOT_SUPPORTED,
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
fn record_values_are_unsupported() {
    assert_eq!(
        diagnostic(&declarations("SELECT ROW(1, NULL::int4)").unwrap_err()).state,
        SqlState::FEATURE_NOT_SUPPORTED
    );
}

#[test]
fn values_keep_boolean_and_numeric_identities_and_promote_integer_columns() {
    let types = declarations(
        "VALUES ROW(1,2147483648,TRUE,18446744073709551615),ROW(9223372036854775807,3,FALSE,1)",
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
fn unary_operators_preserve_order_and_both_catalog_identities() {
    let result = projection("SELECT -(+1)", |column| column.expression).unwrap();
    let mut expression = &result[0];
    for (operator, procedure) in [(558, 212), (1918, 1912)] {
        let Expr::Call { function: query::Function::Procedure(reference), operands, .. } = expression else {
            panic!("expected a bound unary operator");
        };
        assert_eq!(reference.operator, Some(Oid(operator)));
        assert_eq!(reference.oid, Oid(procedure));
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

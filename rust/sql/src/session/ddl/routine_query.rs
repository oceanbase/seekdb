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

//! SQL SELECT bodies have two lifetimes. Quoted text is rebound on each
//! invocation. A standard body stores the analyzed query with dependencies.
//! Both execute with the current statement snapshot and the caller's ACLs.

use super::Session;
use crate::{
    catalog::{Parameters, Snapshot},
    select::{analyze_select, plan_stored_select, SelectPurpose},
    session::{parse, Access, ReadPlan},
    TableReference,
};
use catalog::{Oid, Resolver};
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;

pub(super) struct RoutineQuery<'a> {
    pub name: &'a str,
    pub names: &'a [String],
    pub types: &'a [SqlType],
    pub result: Oid,
    pub outputs: &'a [(String, Oid)],
}

impl RoutineQuery<'_> {
    fn parameters(&self) -> Parameters<'_> {
        Parameters::Routine {
            name: self.name,
            names: self.names,
            types: self.types,
        }
    }

    fn mismatch(&self) -> error::Error {
        Diagnostic::error(
            SqlState::INVALID_FUNCTION_DEFINITION,
            format!(
                "return type mismatch in function declared to return {}",
                self.result.display_name()
            ),
        )
        .into()
    }

    /// A standalone SELECT resolves unknown literals to text before applying
    /// the function's assignment conversion, unlike an INSERT target.
    fn assign(
        &self,
        snapshot: &dyn binding::catalog::Builtins,
        expr: query::Expr,
        target: SqlType,
    ) -> error::Result<query::Expr> {
        if target.oid().category() != "S"
            && (matches!(expr, query::Expr::Null)
                || matches!(&expr, query::Expr::Literal(l)
                if l.form == query::LiteralForm::Text))
        {
            return Err(self.mismatch());
        }
        binding::assignment_expression(snapshot, expr, target).map_err(|err| {
            if err
                .downcast_ref::<Diagnostic>()
                .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)
            {
                self.mismatch()
            } else {
                err
            }
        })
    }

    pub(super) fn try_expression(
        &self,
        session: &Session,
        resolver: Resolver<'_, '_>,
        table: catalog_types::Table,
        expr: &parser::Node,
        result: SqlType,
    ) -> error::Result<Option<query::FunctionBody>> {
        fn needs_query(expr: &query::Expr) -> bool {
            matches!(expr, query::Expr::Call { sql: Some(_), .. })
                || expr.returns_set()
                || expr.any_child(needs_query)
        }
        let snapshot = Snapshot::new(
            |_: &catalog_types::TableName<'_>| Err(sql_error::unsupported()),
            Parameters::Simple,
            resolver,
        );
        let schema = table.schema.clone();
        let context = session.compile_settings().binding(&schema, false);
        let value = match binding::bind_row_expression(expr, table, self.name.as_bytes(), context, &snapshot)
        {
            Ok(value) => value,
            Err(err)
                if err.downcast_ref::<Diagnostic>().is_some_and(|d| {
                    matches!(
                        d.state,
                        SqlState::GROUPING_ERROR | SqlState::FEATURE_NOT_SUPPORTED
                    )
                }) =>
            {
                return Ok(None)
            }
            Err(err) => return Err(err),
        };
        if needs_query(&value) {
            return Ok(None);
        }
        let value = self.assign(&snapshot, value, result)?;
        Ok(Some(query::FunctionBody::Expression(Box::new(value))))
    }

    fn check_result<'sql>(
        &self,
        resolver: Resolver<'_, '_>,
        query: query::Query<'sql>,
    ) -> error::Result<query::Query<'sql>> {
        if query.projection.len() != self.outputs.len().max(1) {
            return Err(self.mismatch());
        }
        let snapshot = Snapshot::new((), Parameters::Simple, resolver);
        let mut projection = Vec::with_capacity(query.projection.len());
        let mut changed = false;
        for (i, target) in query.projection.iter().enumerate() {
            let expected = self.outputs.get(i).map_or(self.result, |(_, ty)| *ty);
            let actual = target.sql_type.clone().or_else(|| target.expression.sql_type())
                .unwrap_or_else(|| Oid::TEXT.sql_type());
            let input = query::Expr::Column(query::ColumnRef::Column(query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Output(query::OutputOrdinal(i)),
                column_type: sql_types::ColumnDesc::new(actual.clone(), target.expression.nullable()),
                width: target.expression.width(),
                generated: false,
            }));
            let expression = if actual.oid() == expected {
                input
            } else {
                changed = true;
                let ty = expected.as_builtin().ok_or_else(|| self.mismatch())?.sql_type();
                self.assign(&snapshot, input, ty)?
            };
            projection.push(query::TargetEntry {
                sql_type: expression.sql_type(),
                expression,
                source_name: target.display_name.clone(),
                original_name: None,
                display_name: target.display_name.clone(),
                from_star: false,
                explicit_alias: false,
                parameter_template: None,
            });
        }
        if !changed {
            return Ok(query);
        }
        Ok(project_result(query, projection))
    }

    pub(super) fn definition(
        &self,
        session: &Session,
        parsed: &crate::ParsedStatement<'_>,
        standard: bool,
    ) -> error::Result<query::FunctionBody> {
        let access = session.read_access()?;
        let resolver = access.resolver()?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let snapshot = Snapshot::new(
            |name: &catalog_types::TableName<'_>| {
                access.routine_table(TableReference {
                    schema: name.schema_explicit.then_some(name.schema),
                    name: name.name,
                })
            },
            self.parameters(),
            resolver,
        );
        let select = query.node.as_query().ok_or_else(sql_error::unsupported)?;
        let (parallel, _) = binding::native_read_options(select).ok_or_else(sql_error::unsupported)?;
        let context = query.settings.binding(b"", parallel);
        let tree = binding::bind_native_read(query.node, query.source, context, &snapshot)
            .map_err(|err| parsed.locate(err))?
            .ok_or_else(sql_error::unsupported)?;
        let tree = self.check_result(resolver, tree)?;
        let stored = if standard {
            Some(
                query::codec::encode_routine_query(tree, self.types, &resolver)
                    .map_err(|_| sql_error::unsupported())?,
            )
        } else {
            None
        };
        Ok(query::FunctionBody::Query {
            result: self.result,
            stored,
        })
    }
}

// Keep sort/group keys and set operands in the original SELECT's type.
fn project_result<'sql>(
    query: query::Query<'sql>,
    projection: Vec<query::TargetEntry<'sql>>,
) -> query::Query<'sql> {
    use query::{RangeTableEntry, RelationIndex, Source, SourceId, Sources};
    let input = RangeTableEntry::Derived {
        query: Box::new(query),
        alias: std::borrow::Cow::Borrowed(b""),
        anonymous_id: None,
        column_aliases: Vec::new(),
        snapshot: None,
        hybrid_search: false,
        lateral: false,
    };
    query::Query {
        projection,
        relations: vec![input],
        sources: Sources {
            nodes: vec![(SourceId(0), Source::Table(RelationIndex(0)))],
            roots: vec![SourceId(0)],
        },
        options: Default::default(),
        hints: Default::default(),
        lock: None,
        output_target: None,
        filter: Vec::new(),
        named_window_columns: Vec::new(),
        grouping: None,
        having: Vec::new(),
        warnings: Vec::new(),
        order: Vec::new(),
        limit: None,
        subqueries: Vec::new(),
        common_tables: Vec::new(),
        set: None,
    }
}

impl Session {
    pub(super) fn routine_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        def: &query::SqlFunction,
    ) -> error::Result<ReadPlan> {
        let signature = RoutineQuery {
            name: &def.name,
            names: &def.names,
            types: &def.args,
            result: def.result.oid(),
            outputs: &def.outputs,
        };
        let resolver = access.resolver()?;
        if let query::FunctionBody::Query {
            stored: Some(data), ..
        } = &def.body
        {
            let (tree, refs) = query::codec::decode_routine_query(data, &def.args, &resolver)
                .map_err(|_| sql_error::invalid_row())?;
            return plan_stored_select(resolver, access, tree, refs);
        }
        let parsed = parse(source, self.compile_settings())?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let mut analyzed = analyze_select(
            resolver,
            b"",
            query,
            SelectPurpose::Execute(signature.parameters()),
            || Ok(access),
        )
        .map_err(|err| parsed.locate(err))?;
        analyzed.query = signature.check_result(resolver, analyzed.query)?;
        analyzed.plan(resolver)
    }
}

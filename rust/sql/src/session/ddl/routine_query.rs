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
use catalog::Resolver;
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;

pub(super) struct RoutineQuery<'a> {
    pub name: &'a str,
    pub names: &'a [String],
    pub types: &'a [SqlType],
    pub result: &'a SqlType,
    pub outputs: &'a [(String, SqlType)],
}

impl RoutineQuery<'_> {
    fn parameters(&self) -> Parameters<'_> {
        Parameters::Routine {
            name: self.name,
            names: self.names,
            types: self.types,
            result: self.result,
        }
    }

    fn mismatch(&self, catalog: &dyn binding::catalog::Builtins) -> error::Error {
        let name = match catalog.type_label(self.result.oid()) {
            Ok(name) => name,
            Err(err) => return err,
        };
        Diagnostic::error(
            SqlState::INVALID_FUNCTION_DEFINITION,
            format!(
                "return type mismatch in function declared to return {}",
                name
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
            return Err(self.mismatch(snapshot));
        }
        binding::coerce_assignment(snapshot, expr, target).map_err(|err| {
            if err
                .downcast_ref::<Diagnostic>()
                .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)
            {
                self.mismatch(snapshot)
            } else {
                err
            }
        })
    }

    pub(super) fn try_expression(
        &self,
        settings: crate::CompileSettings,
        resolver: Resolver<'_, '_>,
        table: catalog_types::Table,
        expr: &parser::Node,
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
        let context = settings.binding(&schema, false);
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
        let value = if self.result.is_composite() {
            match value {
                query::Expr::Call { function: query::Function::Record, operands, return_type, .. }
                    if !return_type.is_composite() =>
                {
                    binding::record_result(&snapshot, operands.into_vec(), self.result.oid())?
                }
                value if value.sql_type().as_ref() == Some(self.result) => value,
                _ => return Ok(None),
            }
        } else {
            self.assign(&snapshot, value, self.result.without_typmod())?
        };
        Ok(Some(query::FunctionBody::Expression(Box::new(value))))
    }

    fn check_result<'sql>(
        &self,
        resolver: Resolver<'_, '_>,
        query: query::Query<'sql>,
    ) -> error::Result<query::Query<'sql>> {
        let fields = if self.result.is_composite() {
            if let [target] = query.projection.as_slice() {
                if target.expression.sql_type().as_ref() == Some(self.result) {
                    return Ok(query);
                }
            }
            Some(resolver.composite_fields(self.result.oid())?)
        } else {
            None
        };
        let snapshot = Snapshot::new((), Parameters::Simple, resolver);
        let width = fields.as_ref().map_or(self.outputs.len().max(1), Vec::len);
        if query.projection.len() != width {
            return Err(self.mismatch(&snapshot));
        }
        let expected = |i: usize| match &fields {
            Some(fields) => fields[i].1.clone(),
            None => self.outputs.get(i).map_or_else(|| self.result.without_typmod(), |(_, ty)| ty.clone()),
        };
        let mut columns = Vec::with_capacity(width);
        let mut changed = false;
        for (i, target) in query.projection.iter().enumerate() {
            let ty = expected(i);
            let actual = target.sql_type.clone().or_else(|| target.expression.sql_type())
                .ok_or_else(|| self.mismatch(&snapshot))?;
            let matches = actual.oid() == ty.oid() && (ty.typmod() == -1 || actual.typmod() == ty.typmod());
            let input = query::Expr::Column(query::ColumnRef::Column(query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Output(query::OutputOrdinal(i)),
                column_type: sql_types::ColumnDesc::new(actual, target.expression.nullable()),
                width: target.expression.width(),
                generated: false,
            }));
            columns.push(if matches {
                input
            } else {
                changed = true;
                self.assign(&snapshot, input, ty)?
            });
        }
        let projection = if fields.is_some() {
            let record = query::Expr::Call {
                function: query::Function::Record,
                sql: None,
                operands: columns.into(),
                return_type: self.result.clone(),
                nullable: false,
            };
            vec![result_target(record, Default::default())]
        } else if changed {
            columns.into_iter().zip(&query.projection)
                .map(|(expr, target)| result_target(expr, target.display_name.clone()))
                .collect()
        } else {
            return Ok(query);
        };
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
            result: self.result.oid(),
            stored,
            scalar: false,
        })
    }
}

/// Rebuild the scalar fast path from prosrc. If a name no longer resolves
/// or now requires a query, let the execution binder issue its diagnostic.
pub(crate) fn bind_quoted_expression(
    resolver: Resolver<'_, '_>, source: &str, def: &query::SqlFunction,
) -> Option<query::Expr> {
    let mut settings = crate::CompileSettings::default();
    settings.sql_mode = settings.sql_mode.with_pipes_as_concat().with_standard_strings();
    let parsed = parse(source.as_bytes(), settings).ok()?;
    let (expr, count) = parsed.sql_function_body()?;
    let schema = resolver.current_schema().ok()?.unwrap_or("pg_catalog");
    let (scope, aliases) = super::routine::argument_scope(&def.names, &def.args, schema.as_bytes()).ok()?;
    let rewritten;
    let expr = if count == 0 {
        expr
    } else {
        rewritten = expr.with_sql_function_parameters(&aliases)?;
        &rewritten
    };
    let signature = RoutineQuery {
        name: &def.name, names: &def.names, types: &def.args, result: &def.result, outputs: &def.outputs,
    };
    // Stored views and indexes can load a function without the caller's
    // path. Leave names outside the signature to the execution binder.
    fn needs_caller(expr: &query::Expr, def: &query::SqlFunction) -> bool {
        matches!(expr, query::Expr::Call {
            function: query::Function::RegclassLiteral | query::Function::RegprocLiteral, ..
        }) || expr.try_return_type().is_some_and(|ty| !ty.oid().is_builtin()
            && !def.args.iter().chain([&def.result])
                .any(|a| a.oid() == ty.oid() || a.record_element() == Some(ty.oid())))
            || expr.any_child(|e| needs_caller(e, def))
    }
    match signature.try_expression(settings, resolver, scope, expr).ok()?? {
        query::FunctionBody::Expression(value) if !needs_caller(&value, def) => Some(*value),
        _ => None,
    }
}

fn result_target(expression: query::Expr, name: std::borrow::Cow<'_, [u8]>) -> query::TargetEntry<'_> {
    query::TargetEntry {
        sql_type: expression.sql_type(),
        expression,
        source_name: name.clone(),
        original_name: None,
        display_name: name,
        from_star: false,
        explicit_alias: false,
        parameter_template: None,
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
            result: &def.result,
            outputs: &def.outputs,
        };
        let resolver = access.resolver()?;
        if let query::FunctionBody::Query {
            stored: Some(data), ..
        } = &def.body
        {
            let (tree, refs) = query::codec::decode_routine_query(data.as_str(), &def.args, &resolver)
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

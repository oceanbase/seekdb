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

//! Validate the declaration and construct the catalog row. A language
//! compiler receives the resolved signature and produces only the body.
use super::{function_volatility, signature, Compiler, Definition, Notices};
use crate::host::Execution;
use catalog::{FunctionDefinition, Oid, Resolver};
use parser::RoutineTarget;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::{ProcedureKind, RoutineLanguage, Volatility};
use sql_types::SqlType;

/// Inputs to a language compiler after checking the signature. Parameter
/// defaults are bound before names can enter the body's scope.
pub struct Body<'a, H> {
    pub syntax: &'a parser::SqlBodySyntax<'a>,
    pub args: &'a [SqlType],
    pub names: &'a [String],
    pub result: &'a SqlType,
    pub outputs: Vec<(String, Oid)>,
    pub bindings: Vec<query::PlOutput>,
    pub procedure: bool,
    pub polymorphic_sql: bool,
    pub polymorphic_block: bool,
    pub volatility: Volatility,
    pub has_defaults: bool,
    pub settings: &'a [String],
    pub module: Option<&'a str>,
    pub handler: Option<H>,
}

/// Language-specific executable content and the source text to store with it.
pub struct CompiledBody<'a, V> {
    pub validation: Option<V>,
    pub body: query::FunctionBody,
    pub language: RoutineLanguage,
    pub source: &'a [u8],
    pub assertions: Vec<query::FunctionAssertion>,
    pub notices: Vec<query::FunctionNotice>,
}

impl Definition<'_> {
    fn defaults(
        &self,
        compiler: &impl Execution,
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'_>,
    ) -> error::Result<Vec<query::Expr>> {
        // Parameter defaults are analyzed without the routine's argument
        // namespace. Only the body can refer to other input parameters.
        let mut defaults = Vec::new();
        for (node, ty) in self.body.defaults.iter().zip(&self.parameters.args) {
            if let Some(node) = node {
                let scope = catalog_types::Table {
                    id: Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    columns: Vec::new(),
                };
                defaults.push(binding::bind_row_expression(
                    node,
                    scope,
                    name.table.as_bytes(),
                    compiler.binding(name.schema),
                    &binding::state::Binder::simple(resolver),
                    query::RowExpressionKind::Assignment(ty.clone()),
                )?);
            } else if !defaults.is_empty() {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "input parameters after one with a default value must also have defaults",
                )
                .into());
            }
        }
        Ok(defaults)
    }

    fn input_names(&self) -> error::Result<Vec<String>> {
        let mut names = Vec::with_capacity(self.parameters.args.len());
        for (arg, _) in self.syntax.args.iter().take(self.parameters.args.len()) {
            let arg = std::str::from_utf8(arg.unwrap_or_default()).map_err(|_| sql_error::syntax())?;
            if !arg.is_empty() && names.iter().any(|n| n == arg) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{arg}\" used more than once"),
                )
                .into());
            }
            names.push(arg.to_string());
        }
        Ok(names)
    }

    pub(super) fn install(
        self,
        ddl: &crate::Ddl<'_, impl catalog_storage::SchemaChange>,
        compiler: &(impl Compiler + Execution),
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'_>,
        notices: &mut Notices,
        extension: Option<Oid>,
    ) -> error::Result<()> {
        let body = &self.body;
        let syntax = &self.syntax;
        let parameters = &self.parameters;
        let procedure = syntax.target == RoutineTarget::Procedure;
        let kind = if procedure {
            ProcedureKind::Procedure
        } else if body.window {
            ProcedureKind::Window
        } else {
            ProcedureKind::Function
        };
        let previous = if body.replace {
            resolver.typed_function_oid(Some(name.schema), name.table, &parameters.args)?
        } else {
            None
        };
        if let Some(previous) = previous {
            let old = resolver.routine_kind(previous)?;
            if old != kind {
                let object = match old {
                    ProcedureKind::Aggregate => "an aggregate function",
                    ProcedureKind::Function => "a function",
                    ProcedureKind::Procedure => "a procedure",
                    ProcedureKind::Window => "a window function",
                };
                let mut error =
                    Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind");
                error.detail = Some(format!(r#""{}" is {object}."#, name.table));
                return Err(error.into());
            }
        }
        let declared = if procedure {
            Some(Oid::VOID)
        } else {
            binding::declaration::declared_type_oid(resolver, body.result)?
        };
        let handler = body
            .language
            .filter(|_| body.plpgsql)
            .map(|language| compiler.handler(resolver, language))
            .transpose()?;
        let signature::Returns {
            outputs,
            bindings,
            output_parameters,
            variadic,
            polymorphic_sql,
            polymorphic_block,
            result,
        } = signature::returns(
            resolver,
            syntax,
            body,
            parameters,
            declared,
            handler.is_some(),
            notices,
        )?;
        if let Some(previous) = previous.filter(|_| kind == ProcedureKind::Function) {
            let (old_result, _) = resolver.routine_result_and_volatility(previous)?;
            if old_result != result.oid() {
                let mut error = Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "cannot change return type of existing function",
                );
                let signature = resolver.object_name(Oid::REGPROCEDURE, previous)?;
                error.hint = Some(format!("Use DROP FUNCTION {signature} first."));
                return Err(error.into());
            }
        }
        let defaults = self.defaults(compiler, resolver, name)?;
        let names = self.input_names()?;
        let Self { body, parameters, config, cost, module, .. } = self;
        let args = parameters.args;
        let volatility = function_volatility(&body.volatility);
        let input = Body {
            syntax: &body,
            args: &args,
            names: &names,
            result: &result,
            outputs,
            bindings,
            procedure,
            polymorphic_sql,
            polymorphic_block,
            volatility,
            has_defaults: !defaults.is_empty(),
            settings: &config,
            module,
            handler,
        };
        let CompiledBody { body: compiled, language, source, assertions, notices: body_notices, validation } =
            compiler.compile(resolver, name, input, notices)?;
        let source = std::str::from_utf8(source).map_err(|_| sql_error::syntax())?.to_owned();
        let definition = FunctionDefinition {
            variadic,
            outputs: output_parameters,
            kind,
            replace: body.replace,
            defaults,
            standard: body.standard,
            atomic: body.atomic,
            language,
            internal: body.internal,
            security_definer: body.security_definer,
            config,
            strict: body.strict,
            assertions,
            leakproof: body.leakproof,
            parallel: body.parallel,
            cost,
            notices: body_notices,
            args,
            names,
            result,
            returns_set: body.returns_set,
            volatility,
            source,
            body: compiled,
        };
        if let Some(oid) = previous {
            if resolver.has_index_dependency(oid)? {
                match &definition.body {
                    query::FunctionBody::Block { .. } => {
                        compiler.validate_index_routine(resolver, name.table, &definition)?;
                    }
                    query::FunctionBody::Expression(expr) if definition.language.is_procedural() => {
                        if definition.volatility
                            != sql_types::postgres::routines::Volatility::Immutable
                            || definition.returns_set
                        {
                            return Err(catalog::Error::DependentObjects.into());
                        }
                        if query::is_unsupported_index_procedural_expression(
                            expr,
                            &definition.assertions,
                        ) || definition
                            .defaults
                            .iter()
                            .any(query::Expr::has_setting_sensitive_cast)
                        {
                            return Err(catalog::Error::UnsupportedConstraint.into());
                        }
                        if definition.result.builtin().is_some() {
                            compiler.validate_index_routine(resolver, name.table, &definition)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        ddl.create_function(name, definition, extension)?;
        if let Some(oid) = previous {
            compiler.invalidate(oid);
        }
        if let Some(validation) = validation {
            compiler.validate_created(name.table, body.source, validation)?;
        }
        Ok(())
    }
}

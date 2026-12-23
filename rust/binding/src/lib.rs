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

mod diagnostic;
pub use diagnostic::suggest_column;
mod overload;
pub use overload::{aggregate_callback, aggregate_seed};
mod function;
pub use overload::{can_assign, column_type, input_type, procedure_input, regtype_input, type_input};
mod case;
pub mod catalog;
pub mod state;
mod boolean;
mod comparison;
mod constraint;
mod cte;
pub mod ddl;
mod defaults;
mod expressions;
pub use expressions::{bind_trigger_condition, bind_row_expression, bind_scalar_expression, bind_table_expression, ScalarUse};
mod delete;
mod grouping;
mod outer_aggregate;
pub mod index_expression;
mod insert;
mod load;
mod load_source;
mod lock;
mod namespace;
mod options;
mod output;
mod parameters;
mod partition;
pub mod partition_expression;
mod predicate;
mod projection;
mod scalar;
mod schema_expression;
mod set;
mod sources;
mod statement;
mod tail;
mod temporal;
mod type_rules;
pub use temporal::{TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue};
pub mod types;
pub use type_rules::assignment_expression;
mod subscript;
mod update;
mod values;
mod view;
mod window;
mod window_frame;

#[cfg(test)]
mod tests;

use crate::namespace::LookupError;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
};

use catalog::{CatalogSnapshot, Column, ColumnVisibility, RelationLookup, TableName};
pub use delete::BoundDelete;
pub use cte::{CommonTableExpr, CommonTableRef, recursive_terms, traversal_columns, ordered_ctes, check_alias_count};
use cte::CteScope;
use parser::{query::NamedTable, Node, NodeKind};

pub use query::Aggregate;
pub use case::CaseExpr;
pub use grouping::{BindingWarning, Grouping};
pub use insert::{BoundInsert, BoundInsertSource, InsertAssignments, InsertRow, InsertRows, WriteColumn};
pub use load::{
    bind_load_assignment_target, bind_load_fields, BoundLoadColumn, BoundLoadField,
    bind_load_hints, BoundLoadHints, LoadHintWarning, LoadColumn, LoadColumnIdentity, LoadFieldError,
    LoadFieldScope, LoadFileFormat, LoadNames,
};
pub use load_source::{BoundLoadSource, LoadPaths, LoadSourceError};
pub use lock::QueryLock;
pub use partition::PartitionSelection;
pub use output::{FileField, FileFieldKind, FileOutput, OutputTarget};
pub use options::{SelectOptionError, SelectOptions, bind_select_options};
use namespace::Namespace;
pub use parameters::{
    BoundParameter, ParameterFacts, ParameterInference, ParameterLookup, ProjectionTemplate,
};
use predicate::Conditions;
pub use predicate::{Comparison, LogicalOperator, Predicate};
use scalar::OperandInput;
pub use set::{SetOperation, SetInput};
use sources::{BoundFrom, SourceInput};
pub use statement::{BoundStatement, BoundWriteFrom};
pub(crate) use statement::{
    Query, RangeTableEntry, RelationRef, ValuesColumn,
    TargetEntry, Source, Sources,
};
pub(crate) use query::{CatalogColumnId, ColumnIdentity, OutputOrdinal, ColumnScope, Expr, Literal, Var, LiteralForm, RelationIndex, SourceId, ColumnRef};
pub use tail::{Limit, SortKey, BoundTail, LimitValue, OrderParameter};
pub use update::{AssignmentValue, BoundAssignment, BoundUpdate};
pub use view::ViewDefinitions;
use view::ViewScope;
pub use query::{Window, WindowSpec};

fn source_range(node: &Node) -> std::ops::Range<usize> {
    let span = node.span();
    span.start..span.end
}

pub(crate) trait BindingCatalog: CatalogSnapshot + ParameterFacts {}
impl<C: CatalogSnapshot + ParameterFacts> BindingCatalog for C {}

/// Name resolution and type rules supplied to the binder.
#[derive(Clone, Copy)]
pub struct BindingContext<'a> {
    pub temporal_converter: Option<&'a dyn TemporalConverter>,
    pub(crate) native_parallel_hint: bool,
    catalog_types: bool,
    pub retain_column_labels: bool,
    defer_predicate_rewrite: bool,
    copy_where: bool,
    pub sql_auto_is_null: bool,
    pub view_definitions: Option<&'a ViewDefinitions>,
    pub no_backslash_escapes: bool,
    pub inlist_rewrite_threshold: usize,
    pub order_parameter: OrderParameter,
    pub(crate) unicode_column_names: bool,
    pub default_schema: &'a [u8],
    pub case_sensitive_table_names: bool,
    pub lowercase_table_names: bool,
    pub(crate) identifier_names_equal: fn(&[u8], &[u8]) -> bool,
    pub(crate) fold_identifier: fn(&[u8]) -> Vec<u8>,
    pub allow_union_values: bool,
    pub values_source_max_columns: usize,
    pub generated_source_sequence: Option<&'a Cell<i64>>,
    pub anonymous_view_sequence: Option<&'a Cell<i64>>,
    pub max_query_block_name_len: usize,
    pub allow_inserted_values: bool,
    pub allow_into: bool,
    pub(crate) into_restriction: IntoRestriction,
    pub allow_found_rows: bool,
    /// The query is defining a view and uses view expression rules.
    pub view_definition: bool,
    /// The caller has installed the hidden-rowid option for this generated query.
    pub hidden_rowid_visible: bool,
    pub allow_stored_rowid_hint: bool,
    /// The resolved target of the enclosing CREATE VIEW, including during stored view expansion.
    pub creating_view: Option<TableName<'a>>,
    pub values_target: &'a [ValuesTargetColumn<'a>],
    pub connection_collation: charset::TextCollation,
    pub cast_default_collation: charset::TextCollation,
}

impl<'a> BindingContext<'a> {
    fn set_catalog_mode(&mut self, native: bool) {
        self.catalog_types = native;
        if native {
            // The PostgreSQL lexer has already folded unquoted identifiers.
            self.case_sensitive_table_names = true;
            self.lowercase_table_names = false;
            self.unicode_column_names = true;
            self.identifier_names_equal = <[u8]>::eq;
        }
    }

    fn projection_type(self, expression: &Expr) -> Option<::sql_types::SqlType> {
        if self.catalog_types {
            expression.sql_type().or_else(|| {
                set::is_null_output(expression).then(|| ::sql_types::Oid::TEXT.sql_type())
            })
        } else {
            expression.projection_column().map(|column| column.sql_type)
        }
    }

    pub fn for_session(default_schema: &'a [u8], native_parallel_hint: bool) -> Self {
        Self { default_schema, native_parallel_hint, ..Self::default() }
    }
}

impl Default for BindingContext<'_> {
    fn default() -> Self {
        Self {
            native_parallel_hint: false,temporal_converter:None,
            catalog_types: false,
            retain_column_labels: false,
            defer_predicate_rewrite: false,
            sql_auto_is_null: false,
            view_definitions: None,
            no_backslash_escapes: false,
            inlist_rewrite_threshold: usize::MAX,
            order_parameter: OrderParameter::Unsupported,
            unicode_column_names: false,
            default_schema: &[],
            case_sensitive_table_names: false,
            lowercase_table_names: false,
            identifier_names_equal: <[u8]>::eq_ignore_ascii_case,
            fold_identifier: <[u8]>::to_ascii_lowercase,
            allow_union_values: true,
            values_source_max_columns: 4096,
            generated_source_sequence: None,
            anonymous_view_sequence: None,
            max_query_block_name_len: 20,
            allow_inserted_values: false,
            allow_into: true,
            into_restriction: IntoRestriction::None,
            allow_found_rows: true,
            view_definition: false,
            copy_where: false,
            hidden_rowid_visible: false,
            allow_stored_rowid_hint: false,
            creating_view: None,
            values_target: &[],
            connection_collation: charset::TextCollation::DEFAULT,
            cast_default_collation: charset::TextCollation::DEFAULT,
        }
    }
}

pub struct ValuesTargetColumn<'a> {
    pub table: &'a [u8],
    pub name: &'a [u8],
    pub generated: bool,
}

pub struct StatementContext<'a> {
    /// The relation already resolved and authorized as the DML target.
    /// A nested SELECT must not inherit it as its own target.
    pub target: Option<&'a catalog_types::Table>,
    pub query: BindingContext<'a>,
    pub safe_updates: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryUse {
    Select,
    Derived,
    SetBranch,
    Scalar,
    Set,
    Exists,
}

#[derive(Clone, Copy)]
pub(crate) enum IntoRestriction {
    None,
    Derived,
}

impl QueryUse {
    fn rejects_into(self, context: BindingContext<'_>) -> bool {
        match (self, context.into_restriction) {
            (Self::Select, _) => false,
            (Self::Derived, IntoRestriction::Derived) => true,
            _ => context.allow_into,
        }
    }
}

fn bind_statement<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: StatementContext<'sql>,
    catalog: &C,
) -> error::Result<Option<BoundStatement<'sql>>> {
    let mut context = context;
    context.query.set_catalog_mode(catalog.builtins().is_some());
    match syntax.kind() {
        NodeKind::Select => bind_query(syntax, original_sql, context.query, catalog)
            .map(|query| query.map(BoundStatement::Query)),
        NodeKind::Delete => {
            delete::bind_delete(syntax, original_sql, context, catalog).map(|delete| delete.map(BoundStatement::Delete))
        }
        NodeKind::Insert => insert::bind_insert(syntax, original_sql, context.query, context.target, catalog)
            .map(|insert| insert.map(BoundStatement::Insert)),
        NodeKind::Update => update::bind_update(syntax, original_sql, context.query, context.target, catalog)
            .map(|update| update.map(BoundStatement::Update)),
        _ => Ok(None),
    }
}

pub fn native_read_options(query: parser::query::Query<'_>) -> Option<(bool, Option<u64>)> {
    let mut parallel = false;
    let mut timeout = None;
    for hint in query.hints() {
        if !parallel && hint.explicit_parallel_hint_degree() == Some(2) {
            parallel = true;
        } else if hint.kind() == parser::NodeKind::QueryTimeout && timeout.is_none() {
            timeout = Some(hint.positive_timeout_us()?);
        } else {
            return None;
        }
    }
    if query.is_approximate() {
        return None;
    }
    Some((parallel, timeout))
}

/// A write resolves untyped output parameters against target columns.
pub fn bind_write_source<'sql, C: CatalogSnapshot + ParameterFacts>(
    node: &'sql parser::Node,
    source: &'sql [u8],
    mut context: BindingContext<'sql>,
    catalog: &C,
) -> error::Result<Option<Query<'sql>>> {
    context.set_catalog_mode(catalog.builtins().is_some());
    context.defer_predicate_rewrite = true;
    let Some(bound) = bind_query(node, source, context, catalog)
        .map_err(namespace::finish_lookup)?
    else {
        return Ok(None);
    };
    if !context.view_definition && node.with_clause().is_recursive()
        && matches!(bound.relations.as_slice(), [RangeTableEntry::CommonTable { .. }])
    {
        return Ok(None);
    }
    Ok(Some(bound))
}

/// Bind a read for native planning and defer predicate normalization to rewrite.
pub fn bind_native_read<'sql, C: CatalogSnapshot + ParameterFacts>(
    node: &'sql parser::Node,
    source: &'sql [u8],
    context: BindingContext<'sql>,
    catalog: &C,
) -> error::Result<Option<Query<'sql>>> {
    let Some(mut bound) = bind_write_source(node, source, context, catalog)? else {
        return Ok(None);
    };
    for column in &mut bound.projection {
        if let Expr::Parameter(BoundParameter::Prepare { index, sql_type }) = &mut column.expression {
            if sql_type.is_none() {
                // A bare output contributes text at its own use site. A later
                // cast to another type must report the conflicting inference.
                let text = ::sql_types::Oid::TEXT.sql_type();
                if let Some(builtins) = catalog.builtins() {
                    builtins.parameter_inference().infer(*index, &text).map_err(|error| {
                        // A later expression may already have assigned this slot a
                        // different type. Point at the bare output that conflicts.
                        let source = node.as_query().and_then(|query| {
                            query.projections().map(|item| item.expression().as_node()).find(|arg| {
                                arg.literal().is_some_and(|lit| lit.kind == parser::LiteralKind::Placeholder
                                    && lit.integer as usize == *index)
                            })
                        });
                        match (source, error.downcast::<sql_error::Diagnostic>()) {
                            (Some(source), Ok(report)) => report.at_offset(boolean::offset(source)).into(),
                            (None, Ok(report)) => report.into(),
                            (_, Err(error)) => error,
                        }
                    })?;
                }
                *sql_type = Some(text);
            }
            column.sql_type = sql_type.clone();
        }
    }
    if let Some(builtins) = catalog.builtins() {
        builtins.parameter_inference().check()?;
    }
    Ok(Some(bound))
}

/// Binds a query using the original SQL for field names.
/// During migration, unsupported query shapes return `Ok(None)`.
fn bind_query<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    catalog: &C,
) -> error::Result<Option<Query<'sql>>> {
    bind_root_query(syntax, original_sql, context, catalog, None)
}

fn bind_root_query<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    catalog: &C,
    insert: Option<&mut insert::InsertSelect<'sql>>,
) -> error::Result<Option<Query<'sql>>> {
    let output_target = if context.allow_into && insert.is_none() {
        let Some(target) = output::bind_target(syntax, context) else {
            return Ok(None);
        };
        target
    } else {
        None
    };
    let deferred_child_checks = Cell::new(false);
    let result = bind_query_with_output(
        syntax, original_sql, context, catalog, 0, &deferred_child_checks, None, None,
        ViewScope::root(context.view_definitions), QueryUse::Select, insert, output_target,
    );
    // Once both aggregates have resolved to the same query level, the
    // grouping error belongs to the binder even across a scalar subquery.
    let grouping_error = context.catalog_types && result.as_ref().err()
        .and_then(sql_error::Diagnostic::from_error)
        .is_some_and(|d| d.state == sql_error::SqlState::GROUPING_ERROR);
    if result.is_err() && deferred_child_checks.get() && !grouping_error {
        // Preserve diagnostics that the host can raise before the bound error.
        Ok(None)
    } else {
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_query_block<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'_>,
    catalog: &C,
    depth: usize,
    deferred_child_checks: &Cell<bool>,
    parent: Option<namespace::ParentScope<'_, 'sql>>,
    ctes: Option<&CteScope<'_, 'sql>>,
    view: ViewScope<'_, 'sql>,
    usage: QueryUse,
) -> error::Result<Option<Query<'sql>>> {
    bind_query_with_output(
        syntax, original_sql, context, catalog, depth, deferred_child_checks, parent, ctes,
        view, usage, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn bind_query_with_output<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'_>,
    catalog: &C,
    depth: usize,
    deferred_child_checks: &Cell<bool>,
    parent: Option<namespace::ParentScope<'_, 'sql>>,
    ctes: Option<&CteScope<'_, 'sql>>,
    view: ViewScope<'_, 'sql>,
    usage: QueryUse,
    insert: Option<&mut insert::InsertSelect<'sql>>,
    output_target: Option<OutputTarget<'sql>>,
) -> error::Result<Option<Query<'sql>>> {
    if depth >= 32 {
        return Ok(None);
    }
    let Some(query) = syntax.as_query() else {
        return Ok(None);
    };
    let placement_error = if query.has_only_binding_clauses(output_target.is_some()) {
        None
    } else {
        let Some(error) = output::into_placement_error(usage.rejects_into(context), false) else {
            return Ok(None);
        };
        if !query.has_only_binding_clauses(true) {
            return Ok(None);
        }
        Some(error)
    };
    if query.is_approximate() {
        return Ok(None);
    }
    let state = ParseState::default();
    let query_scope = namespace::QueryScope {
        original_sql, depth, deferred_child_checks, deferred_fulltext_checks: deferred_child_checks,
        state: &state, parent, ctes, view,
    };
    if context.catalog_types && (usage == QueryUse::SetBranch || query.set_query().is_some()) {
        lock::check_set(query)?;
    }
    if let Some(set) = query.set_query() {
        if let Some(error) = placement_error {
            return Err(error);
        }
        // Set statements validate the file target before resolving their branches.
        if matches!(&output_target, Some(OutputTarget::File(file))
            if file.charset.is_some() || file.invalid_delimiter
                || !file.options.is_empty() || !file.csv.is_empty())
        {
            deferred_child_checks.set(true);
        }
        if !query.hints().is_empty() {
            return Ok(None);
        }
        return set::bind_set(query, set, query_scope, context, catalog).map(|result| {
            result.map(|mut bound| {
                bound.output_target = output_target;
                bound
            })
        });
    }
    let Some(hints) = options::bind_query_hints(
        query.hints(), context.max_query_block_name_len, context.hidden_rowid_visible,
        context.allow_stored_rowid_hint && view.inside_definition(), context.native_parallel_hint,
    ) else {
        return Ok(None);
    };
    if !hints.items.is_empty() || hints.enable_hidden_rowid {
        // Hint warnings and catalog name diagnostics precede errors from the query body.
        deferred_child_checks.set(true);
    }
    let allow_found_rows = context.allow_found_rows;
    let context = BindingContext {
        allow_found_rows: false,
        unicode_column_names: true,
        hidden_rowid_visible: context.hidden_rowid_visible || hints.enable_hidden_rowid,
        ..context
    };
    let Some(filter) = Conditions::read(query.filter().map(parser::AstExpr::as_node), context) else {
        return Ok(None);
    };
    if context.catalog_types { lock::check_grouping(query)?; }
    let grouping = match query.grouping() {
        Some(grouping) => {
            let Some(grouping) = grouping::GroupingInput::read(grouping, context) else {
                return Ok(None);
            };
            Some(grouping)
        }
        None => None,
    };
    let Some(having) = Conditions::read(query.having().map(parser::AstExpr::as_node), context) else {
        return Ok(None);
    };
    let Some(tail) = tail::TailInput::read(
        query.order(),
        query.limit(),
        context,
        tail::TailScope::Select,
    ) else {
        return Ok(None);
    };
    if context.generated_source_sequence.is_none()
        && query.sources().iter().any(|node| node.as_values_rows().is_some())
        && query.order().any(|sort| {
            // A qualified name can refer to the table name generated by the host.
            sort.expression.literal().is_none()
                && !sort.expression.column_path().is_some_and(|path| path.len() == 1)
        })
    {
        return Ok(None);
    }
    let Some(sources) = SourceInput::read(query.sources(), context, true) else {
        return Ok(None);
    };
    let has_sources = !query.sources().is_empty();
    // Catalog binding diagnoses missing references even without a FROM
    // clause. Keep the early fallback for the non-catalog binder.
    let no_column_scope = !context.catalog_types && !has_sources && parent.is_none();
    if no_column_scope && filter.references_column() {
        return Ok(None);
    }
    let mut expressions = Vec::with_capacity(query.projections().len());
    for item in query.projections() {
        let node = item.expression().as_node();
        if usage == QueryUse::Exists
            && node.wildcard_path().is_some_and(|path| !path.is_empty() || !has_sources)
        {
            expressions.push(ProjectionInput::ExistsStar);
        } else if let Some(base) = node.record_star().filter(|_| context.catalog_types && item.alias().is_none()) {
            let Some(value) = OperandInput::read(base, context) else { return Ok(None) };
            expressions.push(ProjectionInput::RecordStar(value));
        } else if let Some(operand) = OperandInput::read_operand(node, context, 0) {
            if !context.catalog_types && !has_sources && parent.is_none() && operand.references_column() {
                return Ok(None);
            }
            expressions.push(ProjectionInput::Expression(operand));
        } else if let Some(qualifiers) = node.wildcard_path().filter(|path| {
            path.len() <= 2 && path.iter().all(|part| supported_identifier(part.as_text())
                || (context.catalog_types && parser::query::identifier_is_quoted(part)))
        }) {
            expressions.push(ProjectionInput::Star(qualifiers));
        } else {
            return Ok(None);
        }
    }
    let mut query_scope = query_scope;
    let Some(common_tables) = cte::bind_common_tables(query.with_clause(), query_scope, context, catalog)?
    else {
        return Ok(None);
    };
    let mut options = bind_select_options(query.options(), allow_found_rows)
        .map_err(|_| sql_error::syntax())?;
    options.values_list = query.values_list();
    let local_ctes = CteScope::definitions(&common_tables, ctes);
    if !common_tables.is_empty() {
        query_scope.ctes = Some(&local_ctes);
    }
    let Some(from) = sources.bind(query_scope, context, catalog, query.has_write_target())? else {
        return Ok(None);
    };
    let Some(namespace) = from.select_namespace(query_scope) else { return Ok(None) };
    // The PostgreSQL target list precedes WHERE. Preserve the original
    // lookup order for the non-catalog binder.
    let early_filter = if context.catalog_types {
        None
    } else {
        let Some(bound) = filter.bind(&namespace, context, ColumnScope::Where, catalog)? else {
            return Ok(None);
        };
        Some(bound)
    };
    let Some(windows) = window::bind_named_windows(query.named_windows(), &namespace, context, catalog)?
    else {
        return Ok(None);
    };
    let namespace = Namespace { named_windows: &windows, ..namespace };
    let mut projection = Vec::with_capacity(expressions.len());
    let mut has_bare_star = false;
    for (item, input) in query.projections().zip(expressions) {
        let (expression, column_name) = match input {
            ProjectionInput::ExistsStar => {
                projection.push(TargetEntry {
                    sql_type: Some(::sql_types::Oid::INT4.sql_type()),
                    expression: Expr::SignedInteger { value: 1, length: 1, precision: 1 },
                    source_name: Cow::Borrowed(b"1"),
                    original_name: None,
                    display_name: Cow::Borrowed(b"1"),
                    from_star: false,
                    explicit_alias: false,
                    parameter_template: None,
                });
                continue;
            }
            ProjectionInput::Expression(input) => {
                let fields = Namespace { output: Some(&projection), ..namespace };
                let Some(value) =
                    input.bind(&fields, context, ColumnScope::FieldList, catalog)?
                else {
                    return Ok(None);
                };
                let name = match (&input, &value) {
                    (OperandInput::Field(_, name, _), Expr::Call { function: query::Function::Field(_), .. }) =>
                        Some(name.as_bytes()),
                    (OperandInput::Column(path), Expr::Column(ColumnRef::Column(_))) => {
                        path.last().map(Node::as_text)
                    }
                    (OperandInput::Column(path), Expr::OuterColumn { value: ColumnRef::Column(_), .. })
                        if parent.is_some_and(namespace::ParentScope::within_lateral) =>
                    {
                        path.last().map(Node::as_text)
                    }
                    _ => None,
                };
                (value, name)
            }
            ProjectionInput::RecordStar(input) => {
                let Some(value) = input.bind(&namespace, context, ColumnScope::FieldList, catalog)? else {
                    return Ok(None);
                };
                let ty = value.sql_type().ok_or_else(sql_error::unsupported)?;
                let fields = if let Some(fields) = ty.record_fields() {
                    fields.to_vec()
                } else {
                    catalog.builtins().ok_or_else(sql_error::unsupported)?.composite_fields(ty.base_type().oid())?
                };
                for (slot, (name, ty)) in fields.into_iter().enumerate() {
                    let name: Cow<[u8]> = Cow::Owned(name.into_bytes());
                    projection.push(TargetEntry {
                        sql_type: Some(ty.clone()),
                        expression: overload::call(query::Function::Field(slot), vec![value.clone()], ty)?,
                        source_name: name.clone(),
                        original_name: None,
                        display_name: name,
                        from_star: true,
                        explicit_alias: false,
                        parameter_template: None,
                    });
                }
                continue;
            }
            ProjectionInput::Star(qualifiers) => {
                if qualifiers.is_empty() && std::mem::replace(&mut has_bare_star, true) {
                    return Err(sql_error::syntax());
                }
                if qualifiers.is_empty() && namespace.tables.is_empty() {
                    return Err(sql_error::unsupported());
                }
                if qualifiers.is_empty() {
                    if let Some(row) = &from.row {
                        projection.extend(
                            row.columns
                                .iter()
                                .filter(|column| column.visible)
                                .map(|column| star_column(&column.name, column.star_value.clone())),
                        );
                        continue;
                    }
                }
                if let ([alias], Some(row)) = (qualifiers, &from.row) {
                    let start = projection.len();
                    for column in &row.columns {
                        if column.using_aliases.iter().any(|a| table_name_matches(a, alias.as_text(), context)) {
                            projection.push(star_column(&column.name, column.value.clone()));
                        }
                    }
                    if projection.len() > start {
                        continue;
                    }
                }
                let mut matched = false;
                for table in namespace.tables {
                    if (table.qualified_only && qualifiers.is_empty())
                        || !matches_qualifiers(qualifiers, &table.relation, context) {
                        continue;
                    }
                    if matched && context.catalog_types && !qualifiers.is_empty() {
                        return Err(namespace::LookupError::AmbiguousTable(
                            table.relation.visible_name().to_vec(), qualifiers[0].span().start).into());
                    }
                    matched = true;
                    for column in table
                        .columns
                        .iter()
                        .filter(|column| column.visibility == ColumnVisibility::Visible)
                    {
                        if !qualifiers.is_empty() {
                            namespace.check_qualifier(table, &column.name)?;
                        }
                        projection.push(star_column(
                            &column.name,
                            ColumnRef::Column(table.column_ref(column)),
                        ));
                    }
                }
                if !matched && context.catalog_types && !qualifiers.is_empty() {
                    let mut parent = query_scope.parent;
                    let mut levels = 1;
                    while let Some(frame) = parent {
                        for table in frame.namespace.tables {
                            if !matches_qualifiers(qualifiers, &table.relation, context) {continue;}
                            if matched {
                                return Err(namespace::LookupError::AmbiguousTable(
                                    table.relation.visible_name().to_vec(), qualifiers[0].span().start).into());
                            }
                            frame.namespace.check_lateral(table.id.0, qualifiers[0].span().start)?;
                            matched = true;
                            for column in table.columns.iter().filter(|c| c.visibility == ColumnVisibility::Visible) {
                                frame.namespace.check_qualifier(table, &column.name)?;
                                let value = ColumnRef::Column(table.column_ref(column));
                                let mut entry = star_column(&column.name, value.clone());
                                entry.expression = Expr::OuterColumn { levels, value };
                                projection.push(entry);
                            }
                        }
                        if matched {break;}
                        parent = frame.namespace.query.and_then(|scope| scope.parent);
                        levels += 1;
                    }
                }
                if !matched {
                    if context.catalog_types && !qualifiers.is_empty() {
                        return Err(namespace::missing_from_entry(qualifiers, &namespace, context));
                    }
                    return Err(crate::diagnostic::undefined_table(&qualified_name(
                        qualifiers,
                        if context.lowercase_table_names {
                            qualifiers.len()
                        } else {
                            0
                        },
                        context,
                    ))
                    .into());
                }
                continue;
            }
        };
        let span = item.expression().span();
        let source = original_sql
            .get(span.start..span.end)
            .ok_or_else(crate::diagnostic::invalid_span)?;
        let parameter_template = if expression.uses_parameter() {
            catalog.projection_template(item.node()).map(Box::new)
        } else {
            None
        };
        let null_template = parameter_template
            .as_ref()
            .is_some_and(|template| template.null_literal);
        let names =
            projection::names(item, source, null_template);
        let label = if names.has_alias {
            Cow::Borrowed(names.explicit_alias)
        } else if let Some(name) = column_name {
            Cow::Borrowed(name)
        } else if context.catalog_types {
            // Indirection inherits the label of a scalar sublink, including
            // explicit child aliases. A cast or a function stops the walk.
            let mut base = &expression;
            while let Expr::Call {function: query::Function::ArrayElement | query::Function::ArraySubscript(_), operands, ..} = base {
                let Some(input) = operands.first() else { break };
                base = input;
            }
            if let Expr::Subquery { index, kind: query::SubqueryKind::Scalar, .. } = base {
                let children = state.subqueries.borrow();
                let column = children.get(*index).and_then(|q| q.projection.first()).ok_or_else(sql_error::unsupported)?;
                column.display_name.clone()
            } else {
                Cow::Borrowed(projection::target_name(item.expression().as_node(), &expression))
            }
        } else {
            Cow::Borrowed(names.alias)
        };
        // Preserve the scalar subquery's column name before assigning a
        // correlated aggregate to its owning query level.
        let expression = if context.catalog_types {
            outer_aggregate::promote(expression, &mut state.subqueries.borrow_mut())
        } else { expression };
        projection.push(TargetEntry {
            sql_type: context.projection_type(&expression),
            expression,
            source_name: Cow::Borrowed(names.expression),
            original_name: column_name.map(Cow::Borrowed),
            display_name: label,
            from_star: false,
            explicit_alias: names.has_alias,
            parameter_template,
        });
    }
    let filter = if let Some(bound) = early_filter {
        bound
    } else {
        let Some(bound) = filter.bind(&namespace, context, ColumnScope::Where, catalog)? else {
            return Ok(None);
        };
        bound
    };
    let warnings = RefCell::new(Vec::new());
    let output = Namespace {
        output: Some(&projection),
        grouping: Some(grouping::GroupScope {
            warnings: &warnings,
            keys: &[],
        }),
        ..namespace
    };
    let Some((mut grouping, having, tail::BoundTail { order, limit })) =
        (|| -> error::Result<_> {
            // PostgreSQL resolves ordering expressions before grouping keys.
            let order_first = if context.catalog_types {
                let Some(bound) = tail.bind(&output, context, catalog)? else { return Ok(None) };
                Some(bound)
            } else {
                None
            };
            let grouping = if let Some(grouping) = grouping {
                let Some(grouping) = grouping.bind(&output, context, catalog, query)? else {
                    return Ok(None);
                };
                Some(grouping)
            } else {
                None
            };
            let output = Namespace {
                grouping: Some(grouping::GroupScope {
                    warnings: &warnings,
                    keys: grouping.as_ref().map_or(&[], |group| &group.keys),
                }),
                ..output
            };
            let Some(having) = having.bind(&output, context, ColumnScope::Having, catalog)? else {
                return Ok(None);
            };
            let mut tail = match order_first {
                Some(bound) => bound,
                None => {
                    let Some(bound) = tail.bind(&output, context, catalog)? else { return Ok(None) };
                    bound
                }
            };
            if query.distinct_on().len() > 0 {
                let Some(keys) = tail::TailInput::read(query.distinct_on(), None, context, tail::TailScope::Select)
                    else { return Ok(None) };
                let Some(keys) = keys.bind(&output, context, catalog)? else { return Ok(None) };
                options.requested_order = tail.order.len();
                let offsets = query.distinct_on().map(|key| key.expression.span().start);
                options.distinct_on = tail::distinct_prefix(&mut tail.order, keys.order, offsets, &projection)?;
            }
            Ok(Some((grouping, having, tail)))
        })().or_else(|error| {
            // Preserve earlier warnings when a later clause fails until diagnostics can carry both.
            if warnings.borrow().is_empty() { Err(error) } else { Ok(None) }
        })?
    else {
        return Ok(None);
    };
    if let Some(error) = placement_error {
        return if warnings.borrow().is_empty() {
            Err(error)
        } else {
            Ok(None)
        };
    }
    if let Some(insert) = insert {
        insert.bind(&namespace, query_scope, context, catalog);
    }
    if context.catalog_types {
        grouping::check_grouping_arguments(&projection, grouping.as_ref(), &having, &order)?;
        if let Some(builtins) = catalog.builtins() {
            grouping::check_columns(query, &output, grouping.as_mut(), &having, &order, builtins)?;
        }
        if let Some(group) = &grouping {
            set::check_group_keys("GROUP BY", group.keys.iter().filter_map(|key| set::group_key_type(output.target(&key.expression))))?;
        }
        lock::check_output(query, options.distinct, projection.iter().map(|item| &item.expression)
            .chain(order.iter().map(|key| &key.expression)))?;
        if options.distinct && options.distinct_on == 0 {
            set::check_group_keys("DISTINCT", projection.iter().filter_map(|item| set::group_key_type(&item.expression)))?;
        }
    }
    // A nested probe can carry an aggregate owned by a grandparent.
    // Give that parent a chance to diagnose nesting before falling back.
    if context.catalog_types && parent.is_none()
        && state.subqueries.borrow().iter().any(outer_aggregate::unresolved)
        && !outer_aggregate::grouped_parameter(&projection, &state.subqueries.borrow())
    {
        return Ok(None);
    }
    let lock_targets = lock::check_targets(query, &from.scope, &from.sources, context)?;
    // An unqualified row mark does not reach through a WITH reference.
    let cte_only = context.catalog_types && query.lock_targets().is_empty()
        && !from.scope.is_empty() && from.scope.iter().all(|table| match &table.relation {
            query::RangeTableEntry::CommonTable { .. } => true,
            query::RangeTableEntry::Table(t) => t.id == catalog_types::Oid::INVALID,
            _ => false,
        });
    Ok(Some(Query {
        options,
        hints,
        lock: if cte_only { None } else { lock::bind_query_lock(query) },
        lock_targets,
        output_target,
        projection,
        relations: from.scope.into_entries(),
        sources: from.sources,
        filter,
        named_window_columns: window::named_window_columns(&windows),
        grouping,
        having,
        warnings: warnings.into_inner(),
        order,
        limit,
        subqueries: state.subqueries.into_inner(),
        common_tables,
        set: None,
    }))
}

fn star_column(name: &[u8], value: ColumnRef) -> TargetEntry<'static> {
    TargetEntry {
        sql_type: Some(value.descriptor().sql_type.clone()),
        expression: Expr::Column(value),
        source_name: Cow::Owned(name.to_vec()),
        original_name: Some(Cow::Owned(name.to_vec())),
        display_name: Cow::Owned(name.to_vec()),
        from_star: true,
        explicit_alias: false,
        parameter_template: None,
    }
}

type Scope<'sql> = [ScopedTable<'sql>];

/// One slot per occurrence, even for a self join. A namespace may hide
/// slots, but it must never renumber columns already bound against them.
#[derive(Default)]
struct RangeTable<'sql> {
    entries: Vec<ScopedTable<'sql>>,
    joined_input: bool,
}

impl<'sql> RangeTable<'sql> {
    fn with_capacity(size: usize) -> Self { Self { entries: Vec::with_capacity(size), joined_input: false } }

    fn register(&mut self, relation: RangeTableEntry<'sql>, columns: Vec<Column>) -> RelationIndex {
        let id = RelationIndex(self.entries.len());
        self.entries.push(ScopedTable { id, relation, columns, qualified_only: false, joined: false, null_extended: false });
        id
    }

    fn into_single(mut self) -> Option<ScopedTable<'sql>> {
        debug_assert!(self.entries.len() <= 1);
        self.entries.pop()
    }

    fn into_entries(self) -> Vec<RangeTableEntry<'sql>> {
        self.entries.into_iter().map(|table| table.relation).collect()
    }
}

impl<'sql> std::ops::Deref for RangeTable<'sql> {
    type Target = Scope<'sql>;
    fn deref(&self) -> &Self::Target { &self.entries }
}

impl std::ops::DerefMut for RangeTable<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.entries }
}

struct ScopedTable<'sql> {
    id: RelationIndex,
    relation: RangeTableEntry<'sql>,
    columns: Vec<Column>,
    qualified_only: bool,
    // An explicit join exposes ordinary output fields, but its input
    // system attributes remain accessible only by table qualification.
    joined: bool,
    null_extended: bool,
}

impl ScopedTable<'_> {
    fn requires_qualifier(&self, column: &Column) -> bool {
        self.joined && matches!(self.relation, RangeTableEntry::Table(_)) && (column.id as i64) < 0
    }

    fn column_ref(&self, column: &Column) -> Var {
        let mut column_type = column.column_type.clone();
        column_type.nullable |= self.null_extended;
        Var {
            relation: self.id,
            identity: match self.relation {
                RangeTableEntry::Table(_) => ColumnIdentity::Catalog(CatalogColumnId(column.id)),
                _ => ColumnIdentity::Output(OutputOrdinal(column.id as usize)),
            },
            column_type,
            width: column.width,
            generated: column.generated,
        }
    }
}

struct SourceName<'sql> {
    only: bool,
    offset: Option<usize>,
    schema: Vec<u8>,
    name: Vec<u8>,
    alias: Option<&'sql [u8]>,
    schema_explicit: bool,
    index_hints: Option<options::TableIndexHints<'sql>>,
    sampling: Option<options::Sampling>,
}

/// Per query block, including UPDATE/DELETE and recursive CTEs. Namespace
/// borrows only the sources visible in the clause currently being bound.
#[derive(Default)]
struct ParseState<'sql> {
    deferred_child_checks: Cell<bool>,
    deferred_fulltext_checks: Cell<bool>,
    fulltext: Cell<namespace::FulltextMatches>,
    subqueries: RefCell<Vec<Query<'sql>>>,
    correlated_aggregates: RefCell<Vec<Option<usize>>>,
}

impl<'sql> ParseState<'sql> {
    fn common_tables<C: BindingCatalog>(
        &self,
        syntax: &'sql Node,
        frame: namespace::QueryScope<'_, 'sql>,
        context: BindingContext<'sql>,
        catalog: &C,
    ) -> error::Result<Option<Vec<CommonTableExpr<'sql>>>> {
        let definitions = cte::bind_common_tables(syntax.with_clause(), frame, context, catalog);
        if self.deferred_child_checks.get() { Ok(None) } else { definitions }
    }

    fn frame<'a>(&'a self, original_sql: &'sql [u8], view: ViewScope<'a, 'sql>) -> namespace::QueryScope<'a, 'sql> {
        namespace::QueryScope {
            original_sql,
            depth: 0,
            deferred_child_checks: &self.deferred_child_checks,
            deferred_fulltext_checks: &self.deferred_fulltext_checks,
            state: self,
            parent: None,
            ctes: None,
            view,
        }
    }
}

impl<'sql> BoundFrom<'sql> {
    fn select_namespace<'scope>(&'scope self, frame: namespace::QueryScope<'scope, 'sql>) -> Option<Namespace<'scope, 'sql>> {
        // An anti join retains its right input for probing, but only exposes
        // columns from its left input after ON has been bound.
        let tables = match self.sources.single_root() {
            Some(Source::Join { kind: query::JoinKind::Anti, right, .. }) => {
                // FROM binds ranges in source order. For a joined probe
                // input the first table delimits the entire hidden subtree.
                let mut probe = self.sources.get(*right)?;
                loop {
                    match probe {
                        Source::Table(id) => break &self.scope[..id.0],
                        Source::Join { left, .. } => probe = self.sources.get(*left)?,
                    }
                }
            }
            _ => &self.scope[..],
        };
        Some(Namespace {
            tables,
            query_aggregates: true,
            query_windows: true,
            ..self.source_namespace(frame)
        })
    }

    fn source_namespace<'scope>(&'scope self, frame: namespace::QueryScope<'scope, 'sql>) -> Namespace<'scope, 'sql> {
        Namespace {
            rows: self.row.as_ref().map(|row| [row.columns.as_slice(), &[]]),
            full_keys: self.row.as_ref().map_or(&[], |row| row.full_keys.as_slice()),
            query: Some(frame),
            ..Namespace::from_tables(&self.scope)
        }
    }

    fn into_write_from(
        self,
        common_tables: Vec<CommonTableExpr<'sql>>,
        subqueries: Vec<Query<'sql>>,
    ) -> BoundWriteFrom<'sql> {
        BoundWriteFrom {
            common_tables,
            relations: self.scope.into_entries(),
            sources: self.sources,
            subqueries,
        }
    }
}

fn bind_write_from<'sql, C: BindingCatalog>(
    sources: &'sql [Node],
    frame: namespace::QueryScope<'_, 'sql>,
    context: BindingContext<'sql>,
    mode: view::WriteTargetMode,
    resolved: Option<&catalog_types::Table>,
    catalog: &C,
) -> error::Result<Option<BoundFrom<'sql>>> {
    let named = match sources {
        [source] => source.as_named_table(),
        _ => None,
    };
    if let Some(target) = named.filter(|_| resolved.is_some() || frame.ctes.is_none()) {
        return Ok(bind_write_target(target, frame.original_sql, context, mode, resolved, catalog)?
            .map(|table| BoundFrom {
                scope: RangeTable { entries: vec![table], joined_input: false },
                sources: Sources { nodes: Vec::new(), roots: Vec::new() },
                row: None,
            }));
    }
    let Some(input) = SourceInput::read(sources, context, false) else {
        return Ok(None);
    };
    // Apply the INTO restriction while binding write sources.
    let context = BindingContext { into_restriction: IntoRestriction::Derived, ..context };
    let result = input.bind(frame, context, catalog, context.catalog_types);
    if frame.deferred_child_checks.get() || (frame.deferred_fulltext_checks.get() && result.is_err()) {
        return Ok(None);
    }
    Ok(result?.filter(|from| {
        !from.scope.is_empty()
    }))
}

fn bound_write_target(relation: &RangeTableEntry<'_>, mode: view::WriteTargetMode) -> bool {
    match relation {
        RangeTableEntry::Table(_) => true,
        RangeTableEntry::View { query, .. } => view::has_write_sources(query, mode),
        _ => false,
    }
}

fn bind_write_target<'sql, C: BindingCatalog>(
    target: NamedTable<'sql>,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    mode: view::WriteTargetMode,
    resolved: Option<&catalog_types::Table>,
    catalog: &C,
) -> error::Result<Option<ScopedTable<'sql>>> {
    let Some(source) = source_names(target, context) else {
        return Ok(None);
    };
    let lookup = match resolved {
        Some(table) => Ok(RelationLookup::Table(table.clone())),
        None => read_catalog_tables([&source], catalog, false, false).pop().expect("one write target"),
    };
    let Some(mut table) = bind_catalog_write_target(
        source, lookup, original_sql, ViewScope::root(context.view_definitions), context, mode, catalog,
    )? else {
        return Ok(None);
    };
    if bind_source_partitions(&mut table.relation, target.partitions, catalog).is_none() {
        return Ok(None);
    }
    Ok(Some(table))
}

fn bind_source_partitions(
    relation: &mut RangeTableEntry<'_>,
    partitions: &[Node],
    catalog: &impl CatalogSnapshot,
) -> Option<()> {
    if !partitions.is_empty() {
        if let RangeTableEntry::Table(table) = relation {
            table.partitions = Some(Box::new(partition::bind_partition_selection(
                partitions,
                |name| catalog.fold_partition_name(name),
                |name| catalog.read_partition_ids(table.id, name).ok_or(()),
            ).ok()?));
        }
    }
    Some(())
}

fn bind_catalog_write_target<'sql, C: BindingCatalog>(
    source: SourceName<'sql>,
    lookup: error::Result<RelationLookup>,
    original_sql: &'sql [u8],
    view_scope: ViewScope<'_, 'sql>,
    context: BindingContext<'_>,
    mode: view::WriteTargetMode,
    catalog: &C,
) -> error::Result<Option<ScopedTable<'sql>>> {
    let mut tables = RangeTable::with_capacity(1);
    match lookup {
        Ok(RelationLookup::View(view)) => {
            let state = ParseState::default();
            let frame = namespace::QueryScope {
                deferred_fulltext_checks: &state.deferred_child_checks,
                ..state.frame(original_sql, view_scope)
            };
            view::bind_view(source, view, &mut tables, frame, context, catalog)?;
            if state.deferred_child_checks.get() {
                return Ok(None);
            }
            Ok(tables.into_single().filter(|table| {
                matches!(&table.relation, RangeTableEntry::View { query, .. } if view::has_write_sources(query, mode))
            }))
        }
        lookup => {
            append_relation(&mut tables, source, lookup, context)?;
            Ok(tables.into_single())
        }
    }
}

fn read_catalog_tables<'a, 'sql: 'a, C: CatalogSnapshot>(
    sources: impl IntoIterator<Item = &'a SourceName<'sql>>,
    catalog: &C,
    in_view: bool,
    hidden_rowid_visible: bool,
) -> Vec<error::Result<RelationLookup>> {
    let names: Vec<_> = sources.into_iter()
        .map(|source| TableName {
            schema_explicit: source.schema_explicit,
            schema: &source.schema,
            name: &source.name,
        })
        .collect();
    let lookups = if names.is_empty() {
        Vec::new()
    } else if in_view {
        catalog.read_view_tables(&names, hidden_rowid_visible)
    } else if hidden_rowid_visible {
        catalog.read_hybrid_tables(&names)
    } else {
        catalog.read_tables(&names)
    };
    assert_eq!(names.len(), lookups.len());
    lookups
}

fn bind_schema_expression(
    node: &Node,
    tables: &Scope<'_>,
    context: BindingContext<'_>,
    catalog: &(impl CatalogSnapshot + ParameterFacts),
    preserve_position: bool,
) -> error::Result<Expr> {
    let scope = Namespace::from_tables(tables);
    let operand = OperandInput::read(node, context).ok_or_else(sql_error::unsupported)?;
    operand
        .bind(&scope, context, ColumnScope::Where, catalog)
        .map_err(|error| diagnostic::schema_lookup(error, tables, preserve_position))?
        .ok_or_else(sql_error::unsupported)
}

fn append_relation<'sql>(
    scope: &mut crate::RangeTable<'sql>,
    source: SourceName<'sql>,
    lookup: error::Result<RelationLookup>,
    context: BindingContext<'_>,
) -> error::Result<Option<RelationIndex>> {
    let SourceName {
        only,
        offset,
        schema,
        name,
        alias,
        schema_explicit,
        index_hints,
        sampling,
    } = source;
    // Dependency errors can share a SQLSTATE with reference errors but have no cursor.
    let table = match lookup.map_err(|error| match error.downcast::<catalog::SourceReferenceError>() {
        Ok(report) => diagnostic::locate(report.0.into(), offset),
        Err(error) => error,
    })? {
        RelationLookup::Table(table) => table,
        RelationLookup::Missing => return Err(LookupError::MissingTable(name, offset).into()),
        RelationLookup::View(_) | RelationLookup::Unsupported => return Ok(None),
    };
    let schema = if table.schema.is_empty() { schema } else { table.schema };
    if schema.is_empty() && table.id != catalog_types::Oid::INVALID {
        return Err(crate::diagnostic::no_schema());
    }
    if !context.catalog_types && table
        .columns
        .iter()
        .any(|column| !ordinary_identifier(&column.name)
            && !(context.unicode_column_names && unicode_identifier(&column.name)))
    {
        return Ok(None);
    }
    let visible_name = alias.unwrap_or(&name);
    let namespace = if context.catalog_types && alias.is_some() { &[][..] } else { &schema };
    sources::check_table_alias(scope, namespace, visible_name, context)?;
    let id = scope.register(RangeTableEntry::Table(RelationRef {
            returning_image: false,
            only,
            id: table.id,
            version: table.version,
            schema,
            name,
            alias: alias.map(Cow::Borrowed),
            schema_explicit,
            index_hints,
            sampling: sampling.map(query::SampleClause::Fixed),
            snapshot: None,
            partitions: None,
            column_labels: None,
        }),
        table.columns);
    Ok(Some(id))
}

fn source_names<'sql>(
    source: NamedTable<'sql>,
    context: BindingContext<'_>,
) -> Option<SourceName<'sql>> {
    let schema = source
        .schema
        .map_or(context.default_schema, Node::as_text);
    let name = source.name.as_text();
    let alias = source.alias.map(Node::as_text);
    if !context.catalog_types && ((!schema.is_empty() && !supported_identifier(schema))
        || !supported_identifier(name)
        || alias.is_some_and(|name| !supported_identifier(name)))
    {
        return None;
    }
    let (schema, name) = if context.lowercase_table_names {
        ((context.fold_identifier)(schema), (context.fold_identifier)(name))
    } else {
        (schema.to_vec(), name.to_vec())
    };
    Some(SourceName {
        only: source.only,
        offset: Some(source.schema.unwrap_or(source.name).span().start),
        schema,
        name,
        alias,
        schema_explicit: source.schema.is_some(),
        index_hints: options::bind_table_index_hints(source.index_hints),
        sampling: source.sampling.filter(|s| !parser::query::is_table_sample(s))
            .map(options::bind_sampling).transpose().ok()?,
    })
}

enum ProjectionInput<'a> {
    Expression(OperandInput<'a>),
    RecordStar(OperandInput<'a>),
    Star(&'a [Node]),
    ExistsStar,
}

fn ordinary_column_path(node: &Node, hidden_rowid_visible: bool) -> Option<&[Node]> {
    column_path(node, hidden_rowid_visible, ordinary_identifier)
}

fn unicode_column_path(node: &Node, hidden_rowid_visible: bool) -> Option<&[Node]> {
    column_path(node, hidden_rowid_visible, supported_identifier)
}

fn column_path(node: &Node, hidden_rowid_visible: bool, valid_name: fn(&[u8]) -> bool) -> Option<&[Node]> {
    let path = node.column_path()?;
    let [qualifier @ .., name] = path else { return None };
    let column = name.as_text();
    (qualifier.len() <= 2 && qualifier.iter().all(|part| valid_name(part.as_text()))
        && valid_name(column)
        && !column.eq_ignore_ascii_case(b"ora_rowscn")
        && (hidden_rowid_visible || !column.eq_ignore_ascii_case(b"__pk_increment"))).then_some(path)
}

fn supported_identifier(name: &[u8]) -> bool {
    ordinary_identifier(name) || unicode_identifier(name)
}

fn unicode_identifier(name: &[u8]) -> bool {
    !name.is_ascii() && std::str::from_utf8(name).is_ok_and(|name| {
        name.chars().count() <= 64 && name.chars().all(|character| character.is_alphanumeric() || character == '_')
    })
}

fn ordinary_identifier(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn qualified_name(path: &[Node], lowercase: usize, context: BindingContext<'_>) -> Vec<u8> {
    let mut name = Vec::new();
    for (index, part) in path.iter().enumerate() {
        if index != 0 {
            name.push(b'.');
        }
        if index < lowercase {
            name.extend_from_slice(&(context.fold_identifier)(part.as_text()));
        } else {
            name.extend_from_slice(part.as_text());
        }
    }
    name
}

pub fn table_name_matches(a: &[u8], b: &[u8], context: BindingContext<'_>) -> bool {
    if context.case_sensitive_table_names {
        a == b
    } else {
        (context.identifier_names_equal)(a, b)
    }
}

fn is_unaliased_relation(relation: &RangeTableEntry<'_>) -> bool {
    matches!(relation, RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. }
        if table.alias.is_none())
}

fn matches_qualifiers(
    qualifier: &[Node],
    relation: &RangeTableEntry<'_>,
    context: BindingContext<'_>,
) -> bool {
    let matches = |a: &[u8], b: &[u8]| table_name_matches(a, b, context);
    let visible_table = relation.visible_name();
    match qualifier {
        [] => true,
        [table] => matches(table.as_text(), visible_table),
        [schema, table] => {
            (!context.catalog_types || is_unaliased_relation(relation))
                && matches(schema.as_text(), relation.schema())
                && matches(table.as_text(), visible_table)
        }
        _ => unreachable!("column path has at most three parts"),
    }
}

mod write;
pub use write::{write_target, WriteKind, WriteTarget};

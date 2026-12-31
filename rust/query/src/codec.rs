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

//! Catalog form of an analyzed query. Resolve relation identities against
//! one database snapshot. Never consult the current search path on load.

use crate::*;
pub use catalog_types::Oid;
use ::sql_types::{postgres::routines::Routine, SqlType};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

mod format;
mod walk;

/// Live pg_attribute.attnum keys are positive for ordinary attributes
/// and negative for system attributes. Dropped columns leave gaps.
pub struct Relation {
    pub row_type: Oid,
    pub schema: Vec<u8>,
    pub name: Vec<u8>,
    pub version: NonZeroU64,
    pub attributes: BTreeMap<i16, (CatalogColumnId, SqlType)>,
}

#[derive(Clone)]
pub struct RecordFields {
    pub relation: Oid,
    pub slots: Vec<Option<SqlType>>,
}

pub trait Catalog {
    type Error;
    fn record_assignment(&self, from: &SqlType, to: &SqlType) -> Result<bool, Self::Error>;
    fn record_array_oid(&self, element: Oid) -> Result<Option<Oid>, Self::Error>;
    fn enum_type(&self, oid: Oid) -> Result<SqlType, Self::Error>;
    fn domain_type(&self, oid: Oid) -> Result<Option<SqlType>, Self::Error>;
    fn record_fields(&self, oid: Oid) -> Result<RecordFields, Self::Error>;
    fn grouping_constraint(&self, table: Oid, keys: &[i16]) -> Result<Option<Oid>, Self::Error>;
    fn relation_exists(&self, oid: Oid) -> Result<bool, Self::Error>;
    fn relation_by_oid(&self, oid: Oid) -> Result<Relation, Self::Error>;
    fn check_cast(&self, cast: ::sql_types::postgres::routines::Cast) -> Result<(), Self::Error>;
    /// Return the validated signature on the same snapshot as the stored definition.
    fn resolve_procedure(&self, procedure: ProcedureRef) -> Result<Routine, Self::Error>;
    fn operator_procedure(&self, oid: Oid) -> Result<Oid, Self::Error>;
    fn ordered_aggregate_kernel(&self, oid: Oid) -> Result<Option<Oid>, Self::Error>;
    fn aggregate_candidate(&self, oid: Oid) -> Result<Candidate, Self::Error>;
    fn user_procedure(&self, oid: Oid) -> Result<bool, Self::Error>;
    fn sql_function(&self, oid: Oid) -> Result<std::sync::Arc<SqlFunction>, Self::Error>;
    fn check_collation(&self, source: &SqlType, target: &SqlType) -> Result<(), Self::Error>;
}

#[derive(Debug)]
pub enum Error<E> {
    Catalog(E),
    StaleDefinition,
    InvalidDefinition,
    Unsupported,
    InvalidEncoding(serde_json::Error),
    UnknownFormat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Store,
    Load,
}

/// A format tag belongs to the stored tree, independent of the current
/// transaction, schema revision and plan. One catalog row holds one tree.
/// Q9 and the expression formats below store the conversion method and
/// call-site context of each catalog cast.
const FORMAT: &[u8] = b"Q9\n";

/// One entry per base relation, even for SELECT 1 FROM t. A nonempty
/// set names exactly the attributes used across all scopes and aliases.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct References {
    pub relations: BTreeMap<Oid, BTreeSet<i16>>,
    pub operators: BTreeSet<Oid>,
    pub procedures: BTreeSet<Oid>,
    pub constraints: BTreeSet<Oid>,
    pub row_types: BTreeSet<Oid>,
}

impl References {
    pub fn merge(&mut self, extra: Self) {
        self.constraints.extend(extra.constraints);
        self.row_types.extend(extra.row_types);
        self.operators.extend(extra.operators);
        self.procedures.extend(extra.procedures);
        for (rel, columns) in extra.relations {
            self.relations.entry(rel).or_default().extend(columns);
        }
    }
}

pub fn encode_atomic_select<C: Catalog>(
    mut query: Query<'_>, slots: Vec<usize>, args: &[SqlType], catalog: &C,
) -> Result<crate::AtomicSelect, Error<C::Error>> {
    let mut context = Context::new(catalog, Direction::Store);
    context.parameters = slots.iter().map(|&slot| args.get(slot).cloned()
        .ok_or(Error::InvalidDefinition)).collect::<Result<_, _>>()?;
    context.query(&mut query)?;
    let bytes = format::write_query(FORMAT, &query).map_err(Error::InvalidEncoding)?;
    let query = String::from_utf8(bytes).map_err(|_| Error::InvalidDefinition)?;
    Ok(crate::AtomicSelect {
        query,
        slots,
        preceding: Vec::new(),
        returns: false,
    })
}

pub fn decode_atomic_select<C: Catalog>(
    select: &crate::AtomicSelect, args: &[SqlType], catalog: &C,
) -> Result<(Query<'static>, References), Error<C::Error>> {
    let data = select.query.as_bytes().strip_prefix(FORMAT).ok_or(Error::UnknownFormat)?;
    let mut query = format::read_query(data).map_err(Error::InvalidEncoding)?;
    let mut context = Context::new(catalog, Direction::Load);
    context.parameters = select.slots.iter().map(|&slot| args.get(slot).cloned()
        .ok_or(Error::InvalidDefinition)).collect::<Result<_, _>>()?;
    context.query(&mut query)?;
    Ok((query, context.references))
}

pub fn encode<C: Catalog>(query: Query<'_>, catalog: &C) -> Result<Vec<u8>, Error<C::Error>> {
    encode_definition(query, catalog).map(|(bytes, _)| bytes)
}

pub fn encode_definition<C: Catalog>(
    mut query: Query<'_>,
    catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let mut context = Context::new(catalog, Direction::Store);
    context.query(&mut query)?;
    let bytes = format::write_query(FORMAT, &query).map_err(Error::InvalidEncoding)?;
    Ok((bytes, context.references))
}

pub fn decode<C: Catalog>(data: &[u8], catalog: &C) -> Result<Query<'static>, Error<C::Error>> {
    decode_definition(data, catalog).map(|(query, _)| query)
}

pub fn is_query_definition(data: &[u8]) -> bool {
    data.starts_with(FORMAT)
}

pub fn decode_definition<C: Catalog>(
    data: &[u8],
    catalog: &C,
) -> Result<(Query<'static>, References), Error<C::Error>> {
    let data = data.strip_prefix(FORMAT).ok_or(Error::UnknownFormat)?;
    let mut query = format::read_query(data).map_err(Error::InvalidEncoding)?;
    let mut context = Context::new(catalog, Direction::Load);
    context.query(&mut query)?;
    Ok((query, context.references))
}

#[derive(Clone, Copy)]
struct RangeColumn {
    index: Option<usize>,
    attribute: i16,
    relation: Option<Oid>,
    ty: Option<::sql_types::Oid>,
}

enum Slot {
    ArgumentDefault,
    Arguments(Vec<SqlType>),
    DomainValue(Vec<SqlType>),
    Base(Oid),
    Function(RecordFields, bool),
    RowsFrom(Vec<RangeColumn>),
    Output(usize),
}

struct Scope {
    slots: Vec<Slot>,
    targets: usize,
    subqueries: Vec<Vec<Option<SqlType>>>,
    // Only a WITH clause adds a level to a CommonTableRef.
    cte_widths: Vec<usize>,
}

struct Context<'a, C> {
    parameters: Vec<SqlType>,
    catalog: &'a C,
    direction: Direction,
    row_expression: bool,
    extension_body: Option<&'static sql_types::postgres::builtins::ProcedureSignature>,
    trigger_type: Option<Oid>,
    column_map: Option<&'a BTreeMap<u64, u64>>,
    relations: BTreeMap<Oid, Relation>,
    references: References,
    attribute_numbers: BTreeMap<(Oid, u64), i16>,
    levels: Vec<Scope>,
}

impl<'a, C: Catalog> Context<'a, C> {
    fn new(catalog: &'a C, direction: Direction) -> Self {
        Self {
            catalog,
            direction,
            row_expression: false,
            extension_body: None,
            parameters: Vec::new(),
            trigger_type: None,
            column_map: None,
            relations: BTreeMap::new(),
            references: References::default(),
            attribute_numbers: BTreeMap::new(),
            levels: Vec::new(),
        }
    }

    fn table(&mut self, table: &mut RelationRef<'_>) -> Result<(), Error<C::Error>> {
        if table.index_hints.is_some()
            || table.partitions.is_some()
            || table.sampling.is_some()
            || table.snapshot.is_some()
        {
            return Err(Error::Unsupported);
        }
        let oid = table.id;
        self.register(oid)?;
        let relation = &self.relations[&oid];
        match self.direction {
            Direction::Store if table.version != relation.version => {
                return Err(Error::InvalidDefinition)
            }
            Direction::Store => {}
            Direction::Load => {
                table.version = relation.version;
                table.schema.clone_from(&relation.schema);
                table.name.clone_from(&relation.name);
            }
        }
        Ok(())
    }

    fn scope(&self, levels: usize) -> Result<&Scope, Error<C::Error>> {
        self.levels
            .iter()
            .rev()
            .nth(levels)
            .ok_or(Error::InvalidDefinition)
    }

    // Renaming or adding a label changes the enum declaration, not the
    // identity of the column or type. Keep the exact check for other types.
    fn column_type(&self, stored: &mut SqlType, expected: &SqlType) -> Result<(), Error<C::Error>> {
        if self.direction == Direction::Load && stored.oid() == expected.oid()
            && ((stored.base_type().is_named_enum() && expected.base_type().is_named_enum()
                    && stored.base_type().oid() == expected.base_type().oid())
                || (stored.base_type().oid() == expected.base_type().oid()
                    && stored.base_type().enum_element().zip(expected.base_type().enum_element())
                        .is_some_and(|(a, b)| a.oid() == b.oid() && a.base_type().oid() == b.base_type().oid())))
        {
            *stored = expected.clone();
        }
        if stored != expected { return Err(Error::InvalidDefinition); }
        Ok(())
    }

    fn column(&mut self, reference: &mut ColumnRef, levels: usize) -> Result<(), Error<C::Error>> {
        let scope = self.scope(levels)?;
        let ColumnRef::Column(var) = reference else {
            return Ok(());
        };
        let slot = scope
            .slots
            .get(var.relation.0)
            .ok_or(Error::InvalidDefinition)?;
        let oid = match slot {
            Slot::ArgumentDefault => return Err(Error::InvalidDefinition),
            Slot::Arguments(types) | Slot::DomainValue(types) => {
                let slot = match (self.direction, var.identity) {
                    (Direction::Store, ColumnIdentity::Catalog(id)) => {
                        usize::try_from(id.0).ok().and_then(|id| id.checked_sub(1))
                            .ok_or(Error::InvalidDefinition)?
                    }
                    (Direction::Load, ColumnIdentity::Output(OutputOrdinal(index))) => index,
                    _ => return Err(Error::InvalidDefinition),
                };
                let expected = types.get(slot).ok_or(Error::InvalidDefinition)?;
                self.column_type(&mut var.column_type.sql_type, expected)?;
                var.identity = match self.direction {
                    Direction::Store => ColumnIdentity::Output(OutputOrdinal(slot)),
                    Direction::Load => ColumnIdentity::Catalog(CatalogColumnId(slot as u64 + 1)),
                };
                return Ok(());
            }
            Slot::Base(oid) => oid,
            Slot::RowsFrom(fields) => {
                let ColumnIdentity::Output(ordinal) = var.identity else {
                    return Err(Error::InvalidDefinition);
                };
                let field = *fields.get(ordinal.0).ok_or(Error::InvalidDefinition)?;
                if let Some(relation) = field.relation {
                    self.references
                        .relations
                        .entry(relation)
                        .or_default()
                        .insert(field.attribute);
                }
                let current = field.ty;
                var.identity = match field.index {
                    Some(index) if current == Some(var.column_type.sql_type.oid()) => {
                        ColumnIdentity::Output(OutputOrdinal(index))
                    }
                    _ if self.direction == Direction::Load => ColumnIdentity::Stale {
                        number: field.attribute,
                        current,
                    },
                    _ => return Err(Error::StaleDefinition),
                };
                return Ok(());
            }
            Slot::Function(record, ordinality) => {
                if *ordinality {
                    let width = record.slots.iter().flatten().count();
                    match (self.direction, var.identity) {
                        (Direction::Store, ColumnIdentity::Output(i)) if i.0 == width => {
                            if var.column_type.sql_type.oid() != sql_types::Oid::INT8 {
                                return Err(Error::InvalidDefinition);
                            }
                            return Ok(());
                        }
                        (Direction::Load, ColumnIdentity::Output(_)) => {
                            if var.column_type.sql_type.oid() != sql_types::Oid::INT8 {
                                return Err(Error::InvalidDefinition);
                            }
                            var.identity = ColumnIdentity::Output(OutputOrdinal(width));
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let relation = record.relation;
                let mut live = record.slots.iter().enumerate().filter_map(|(i, t)| t.as_ref().map(|t| (i, t)));
                let number = match (self.direction, var.identity) {
                    (Direction::Store, ColumnIdentity::Output(index)) => {
                        let (i, ty) = live.nth(index.0).ok_or(Error::InvalidDefinition)?;
                        if ty.oid() != var.column_type.sql_type.oid() { return Err(Error::StaleDefinition); }
                        let number = i16::try_from(i + 1).map_err(|_| Error::InvalidDefinition)?;
                        var.identity = ColumnIdentity::Attribute(number);
                        number
                    }
                    (Direction::Load, ColumnIdentity::Attribute(number)) if number > 0 => {
                        let i = number as usize - 1;
                        let current = record.slots.get(i).ok_or(Error::InvalidDefinition)?.as_ref().map(SqlType::oid);
                        var.identity = if current == Some(var.column_type.sql_type.oid()) {
                            ColumnIdentity::Output(OutputOrdinal(live.take_while(|(n, _)| *n < i).count()))
                        } else {
                            ColumnIdentity::Stale { number, current }
                        };
                        number
                    }
                    _ => return Err(Error::InvalidDefinition),
                };
                self.references.relations.entry(relation).or_default().insert(number);
                return Ok(());
            }
            Slot::Output(width) => {
                return match var.identity {
                    ColumnIdentity::Output(index) if index.0 < *width => Ok(()),
                    _ => Err(Error::InvalidDefinition),
                }
            }
        };
        let columns = &self.relations[oid].attributes;
        let num = match (self.direction, var.identity) {
            (Direction::Store, ColumnIdentity::Catalog(id)) => {
                let id = match self.column_map {
                    // System attributes keep their negative attribute numbers
                    // when a row expression is projected onto another table.
                    Some(_) if self.attribute_numbers.get(&(*oid, id.0)).is_some_and(|n| *n < 0) => id.0,
                    Some(map) => *map.get(&id.0).ok_or(Error::InvalidDefinition)?,
                    None => id.0,
                };
                *self.attribute_numbers.get(&(*oid, id)).ok_or(Error::InvalidDefinition)?
            }
            (Direction::Load, ColumnIdentity::Attribute(num)) => num,
            _ => return Err(Error::InvalidDefinition),
        };
        let (id, declaration) = columns.get(&num).ok_or(Error::InvalidDefinition)?;
        if num == 0 { return Err(Error::InvalidDefinition); }
        self.column_type(&mut var.column_type.sql_type, declaration)?;
        let oid = *oid;
        let columns = self.references.relations.entry(oid).or_default();
        // Adding a clustered key drops the physical locator. Persist that
        // dependency so a stored view cannot outlive its input attribute.
        if num > 0 || num == catalog_types::ROWID_ATTRIBUTE {
            columns.insert(num);
        }
        var.identity = match self.direction {
            Direction::Store if self.column_map.is_none() => ColumnIdentity::Attribute(num),
            _ => ColumnIdentity::Catalog(*id),
        };
        Ok(())
    }
}

/// A list of scalar expressions evaluated on one row of the owning relation.
/// The owner already lives in the enclosing catalog tuple.
const EXPRESSIONS: &[u8] = b"E2\n";

/// Retarget the variables of an analyzed row expression without resolving
/// its functions or operators again. The target must have matching types.
pub fn project_expression<C: Catalog>(
    owner: Oid,
    mut value: Expr,
    columns: &BTreeMap<u64, u64>,
    catalog: &C,
) -> Result<Expr, Error<C::Error>> {
    let mut context = Context::new(catalog, Direction::Store);
    context.column_map = Some(columns);
    context.row(owner, std::slice::from_mut(&mut value))?;
    Ok(value)
}

/// Check the bound column identities without serializing a second copy of
/// a stored definition. ALTER uses these to verify its rebound expressions.
pub fn expression_references<C: Catalog>(
    owner: Oid,
    mut values: Vec<Expr>,
    catalog: &C,
) -> Result<References, Error<C::Error>> {
    Context::new(catalog, Direction::Store).row(owner, &mut values)
}

/// Defaults have no input row. Walk them with an empty scope so stored
/// column references cannot resolve, even when an owner relation exists.
pub fn encode_default<C: Catalog>(
    value: Expr, catalog: &C,
) -> Result<Vec<u8>, Error<C::Error>> {
    encode_default_definition(value, catalog).map(|(data, _)| data)
}

pub fn encode_default_definition<C: Catalog>(
    mut value: Expr, catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let mut context = Context::new(catalog, Direction::Store);
    context.row_expression = true;
    context.expr(&mut value)?;
    let bytes = format::write_expression(EXPRESSIONS, &value).map_err(Error::InvalidEncoding)?;
    Ok((bytes, context.references))
}

pub fn decode_default<C: Catalog>(
    data: &[u8], catalog: &C,
) -> Result<Expr, Error<C::Error>> {
    decode_default_definition(data, catalog).map(|(expr, _)| expr)
}

pub fn decode_default_definition<C: Catalog>(
    data: &[u8], catalog: &C,
) -> Result<(Expr, References), Error<C::Error>> {
    let data = data.strip_prefix(EXPRESSIONS).ok_or(Error::UnknownFormat)?;
    let mut value = format::read_expression(data).map_err(Error::InvalidEncoding)?;
    let mut context = Context::new(catalog, Direction::Load);
    context.row_expression = true;
    context.expr(&mut value)?;
    Ok((value, context.references))
}

// A domain predicate has a single typed VALUE slot and no owning relation.
const DOMAIN_CHECK: &[u8] = b"D2\n";

pub fn encode_domain_check<C: Catalog>(
    mut value: Expr,
    base: SqlType,
    catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let refs = Context::new(catalog, Direction::Store).domain_predicate(&mut value, base)?;
    Ok((domain_bytes(&value).map_err(Error::InvalidEncoding)?, refs))
}

fn domain_bytes(value: &Expr) -> serde_json::Result<Vec<u8>> {
    format::write_expression(DOMAIN_CHECK, value)
}

/// During bootstrap the catalog snapshot predates pg_operator. Resolve the
/// integer comparison from the same built-in signatures used to seed it.
/// The only input is the domain VALUE slot. Startup decodes and validates
/// the stored expression against the installed catalog like any other CHECK.
pub fn builtin_int4_check(comparison: Comparison, bound: i32) -> Option<Vec<u8>> {
    let op = ::sql_types::postgres::builtins::OPERATORS.iter().find(|op| {
        op.procedure.comparison == Some(comparison) && op.procedure.args() == [Oid::INT4, Oid::INT4]
    })?;
    let function = ProcedureRef::try_from((op.procedure.oid, Some(op.oid), false, false)).ok()?;
    let value = Var {
        relation: RelationIndex(0),
        identity: ColumnIdentity::Output(OutputOrdinal(0)),
        column_type: ::sql_types::ColumnDesc::new(Oid::INT4.sql_type(), true),
        width: catalog_types::ColumnWidth::Default,
        generated: false,
    };
    let length = bound.to_string().len() as i16;
    domain_bytes(&Expr::Predicate(Box::new(Predicate::Compare {
        operator: ComparisonOperator::Catalog(function),
        comparison_type: ComparisonType::Value,
        left: Expr::Column(ColumnRef::Column(value)),
        right: Expr::SignedInteger { value: bound.into(), length, precision: length - i16::from(bound < 0) },
    }))).ok()
}

pub fn decode_domain_check<C: Catalog>(
    data: &[u8],
    base: SqlType,
    catalog: &C,
) -> Result<(Expr, References), Error<C::Error>> {
    let data = data.strip_prefix(DOMAIN_CHECK).ok_or(Error::UnknownFormat)?;
    let mut value = format::read_expression(data).map_err(Error::InvalidEncoding)?;
    let refs = Context::new(catalog, Direction::Load).domain_predicate(&mut value, base)?;
    Ok((value, refs))
}

const ARGUMENT_DEFAULTS: &[u8] = b"A2\n";

fn argument_defaults<C: Catalog>(
    values: &mut [Expr], catalog: &C, direction: Direction,
) -> Result<References, Error<C::Error>> {
    let mut refs = References::default();
    for value in values {
        refs.merge(Context::new(catalog, direction).scalar_program(value, Slot::ArgumentDefault)?);
    }
    Ok(refs)
}

/// Bootstrap has no resolver yet. Built-in defaults contain only literals.
pub fn builtin_default(value: ::sql_types::postgres::routines::ArgumentDefault) -> Expr {
    use ::sql_types::postgres::routines::ArgumentDefault;
    match value {
        ArgumentDefault::Jsonb(v) => Expr::Call {
            function: Function::Cast,
            sql: None,
            operands: vec![builtin_default(ArgumentDefault::Text(v))].into(),
            nullable: false,
            return_type: Oid::JSONB.sql_type(),
        },
        ArgumentDefault::Double(v) => Expr::Literal(Box::new(Literal {
            bytes: v.as_bytes().into(),
            return_type: Oid::FLOAT8.sql_type(),
            form: LiteralForm::Double,
        })),
        ArgumentDefault::Boolean(v) => Expr::Boolean(v),
        ArgumentDefault::Text(v) => Expr::Literal(Box::new(Literal {
            bytes: v.as_bytes().into(), return_type: Oid::TEXT.sql_type(), form: LiteralForm::Text,
        })),
    }
}

pub fn encode_builtin_defaults(defaults: &[::sql_types::postgres::routines::ArgumentDefault]) -> String {
    let values = defaults.iter().copied().map(builtin_default).collect::<Vec<_>>();
    let bytes = format::write_expressions(ARGUMENT_DEFAULTS, &values)
        .expect("literal defaults have bounded depth");
    String::from_utf8(bytes).expect("JSON and the argument-defaults header are UTF-8")
}

pub fn encode_argument_defaults<C: Catalog>(
    mut values: Vec<Expr>, catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let refs = argument_defaults(&mut values, catalog, Direction::Store)?;
    let bytes = format::write_expressions(ARGUMENT_DEFAULTS, &values).map_err(Error::InvalidEncoding)?;
    Ok((bytes, refs))
}

pub fn decode_argument_defaults<C: Catalog>(
    data: &[u8], catalog: &C,
) -> Result<(Vec<Expr>, References), Error<C::Error>> {
    let data = data.strip_prefix(ARGUMENT_DEFAULTS).ok_or(Error::UnknownFormat)?;
    let mut values = format::read_expressions(data).map_err(Error::InvalidEncoding)?;
    let references = argument_defaults(&mut values, catalog, Direction::Load)?;
    Ok((values, references))
}

const BODY: &[u8] = b"F3\n";

#[derive(serde::Serialize, serde::Deserialize)]
pub struct RoutineBody {
    #[serde(default)]
    pub cost: Option<f32>,
    pub atomic: bool,
    pub result: FunctionBody,
    pub notices: Vec<FunctionNotice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<FunctionAssertion>,
}

impl RoutineBody {
    fn references<C: Catalog>(
        &mut self, args: &[SqlType], catalog: &C, direction: Direction,
    ) -> Result<References, Error<C::Error>> {
        let mut refs = Context::new(catalog, direction).routine_body(self, args)?;
        let mut bind = |expr: &mut Expr| {
            refs.merge(Context::new(catalog, direction).body(expr, args)?);
            Ok(())
        };
        for assertion in &mut self.assertions {
            bind(&mut assertion.condition)?;
            if let Some(message) = &mut assertion.message {
                bind(message)?;
            }
        }
        Ok(refs)
    }
}

pub fn encode_body<C: Catalog>(
    mut value: RoutineBody,
    args: &[SqlType],
    catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let refs = value.references(args, catalog, Direction::Store)?;
    let bytes = format::write_body(BODY, &value).map_err(Error::InvalidEncoding)?;
    Ok((bytes, refs))
}

pub fn decode_body<C: Catalog>(
    data: &[u8],
    args: &[SqlType],
    catalog: &C,
) -> Result<(RoutineBody, References), Error<C::Error>> {
    let data = data.strip_prefix(BODY).ok_or(Error::UnknownFormat)?;
    let mut value = format::read_body(data).map_err(Error::InvalidEncoding)?;
    for notice in &value.notices {
        if notice.parts.len() != notice.arguments.len() + 1 || notice.arguments.iter().any(|arg| {
            use sql_types::postgres::NoticeArgument;
            match arg {
                NoticeArgument::Input(i) => *i >= args.len(),
                NoticeArgument::RowJson { input, .. } => !args.get(*input).is_some_and(SqlType::is_composite),
                NoticeArgument::Setting(_) => false,
            }
        }) {
            return Err(Error::InvalidDefinition);
        }
    }
    let refs = value.references(args, catalog, Direction::Load)?;
    Ok((value, refs))
}

/// A trigger qualification has two tuple variables backed by the same
/// relation. Persist attribute numbers while retaining each image's range
/// index. Whole-row references expand against the current descriptor.
pub fn encode_trigger<C: Catalog>(
    owner: Oid, mut condition: Expr, catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let references = Context::new(catalog, Direction::Store).trigger(owner, &mut condition)?;
    let bytes = format::write_expression(TRIGGER, &condition).map_err(Error::InvalidEncoding)?;
    Ok((bytes, references))
}

const TRIGGER: &[u8] = b"T1
";

pub fn decode_trigger<C: Catalog>(
    owner: Oid, data: &[u8], catalog: &C,
) -> Result<(Expr, References), Error<C::Error>> {
    let data = data.strip_prefix(TRIGGER).ok_or(Error::UnknownFormat)?;
    let mut condition = format::read_expression(data).map_err(Error::InvalidEncoding)?;
    let references = Context::new(catalog, Direction::Load).trigger(owner, &mut condition)?;
    Ok((condition, references))
}

pub fn encode_expressions<C: Catalog>(
    owner: Oid,
    mut values: Vec<Expr>,
    catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let references = Context::new(catalog, Direction::Store).row(owner, &mut values)?;
    let bytes = format::write_expressions(EXPRESSIONS, &values).map_err(Error::InvalidEncoding)?;
    Ok((bytes, references))
}

pub fn decode_expressions<C: Catalog>(
    owner: Oid,
    data: &[u8],
    catalog: &C,
) -> Result<(Vec<Expr>, References), Error<C::Error>> {
    let data = data.strip_prefix(EXPRESSIONS).ok_or(Error::UnknownFormat)?;
    let mut values = format::read_expressions(data).map_err(Error::InvalidEncoding)?;
    let references = Context::new(catalog, Direction::Load).row(owner, &mut values)?;
    Ok((values, references))
}

impl<C: Catalog> Context<'_, C> {
    fn register(&mut self, oid: Oid) -> Result<(), Error<C::Error>> {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.relations.entry(oid) {
            let relation = self.catalog.relation_by_oid(oid).map_err(Error::Catalog)?;
            if self.direction == Direction::Store {
                for (&number, (id, _)) in &relation.attributes {
                    if self.attribute_numbers.insert((oid, id.0), number).is_some() {
                        return Err(Error::InvalidDefinition);
                    }
                }
            }
            self.references.relations.entry(oid).or_default();
            entry.insert(relation);
        }
        Ok(())
    }

    fn routine_body(
        mut self,
        value: &mut RoutineBody,
        args: &[SqlType],
    ) -> Result<References, Error<C::Error>> {
        match &mut value.result {
            FunctionBody::Expression(expr) => {
                self.extension_body = expr.extension_procedure();
                self.body(expr, args)
            }
            FunctionBody::SqlQuery {
                insert: Some(insert),
                select,
                outputs,
                updates,
                result,
            } => {
                if !value.atomic
                    || *result != Oid::VOID
                    || !outputs.is_empty()
                    || select.is_some()
                    || !updates.is_empty()
                    || insert.rows.is_empty() != insert.select.is_some()
                    || insert.columns.is_empty()
                {
                    return Err(Error::InvalidDefinition);
                }
                self.register(insert.relation)?;
                let relation = &self.relations[&insert.relation];
                if insert
                    .columns
                    .iter()
                    .any(|n| *n <= 0 || !relation.attributes.contains_key(n))
                {
                    return Err(Error::StaleDefinition);
                }
                self.references
                    .relations
                    .entry(insert.relation)
                    .or_default()
                    .extend(&insert.columns);
                if let Some(select) = &insert.select {
                    let (tree, refs) = decode_atomic_select(select, args, self.catalog)?;
                    if tree.projection.len() != insert.columns.len()
                        || !select.preceding.is_empty()
                        || select.returns
                        || !insert.slots.is_empty()
                    {
                        return Err(Error::InvalidDefinition);
                    }
                    self.references.merge(refs);
                }
                self.parameters = insert
                    .slots
                    .iter()
                    .map(|&slot| args.get(slot).cloned().ok_or(Error::InvalidDefinition))
                    .collect::<Result<_, _>>()?;
                for row in &mut insert.rows {
                    if row.len() != insert.columns.len() {
                        return Err(Error::InvalidDefinition);
                    }
                    for expr in row {
                        self.expr(expr)?;
                    }
                }
                Ok(self.references)
            }
            FunctionBody::SqlQuery {
                select: Some(select),
                updates,
                outputs,
                ..
            } => {
                if !updates.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
                let (tree, mut refs) = decode_atomic_select(select, args, self.catalog)?;
                for previous in &select.preceding {
                    if !value.atomic || !previous.preceding.is_empty() {
                        return Err(Error::InvalidDefinition);
                    }
                    refs.merge(decode_atomic_select(previous, args, self.catalog)?.1);
                }
                if !outputs.is_empty() && tree.projection.len() != outputs.len() {
                    return Err(Error::InvalidDefinition);
                }
                Ok(refs)
            }
            FunctionBody::SqlQuery { result, updates, .. } if !updates.is_empty() => {
                if !value.atomic || *result != sql_types::Oid::VOID || !args.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
                let mut refs = self.references;
                for (i, update) in updates.iter().enumerate() {
                    let (tree, read) = decode_definition(update.query.as_bytes(), self.catalog)?;
                    let Some(RangeTableEntry::Table(target)) = tree.relations.first() else {
                        return Err(Error::InvalidDefinition);
                    };
                    if update.cte.is_some() != (i+1 < updates.len()) || update.columns.is_empty()
                        || update.columns.len() > tree.projection.len() {
                        return Err(Error::InvalidDefinition);
                    }
                    if let Some(start) = update.merge_insert_start {
                        if start == 0
                            || start >= update.columns.len()
                            || update.cte.is_some()
                            || tree.projection.len() != update.columns.len()
                            || tree.relations.len() != 2
                            || tree.filter.is_empty()
                            || !update.aliases.is_empty()
                        {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    let relation = self.catalog.relation_by_oid(target.id).map_err(Error::Catalog)?;
                    if update.columns.iter().any(|n| *n <= 0 || !relation.attributes.contains_key(n)) {
                        return Err(Error::StaleDefinition);
                    }
                    refs.merge(read);
                    refs.relations.entry(target.id).or_default().extend(&update.columns);
                }
                Ok(refs)
            }
            _ => Ok(self.references),
        }
    }

    fn body(self, value: &mut Expr, args: &[SqlType]) -> Result<References, Error<C::Error>> {
        let refs = self.scalar_program(value, Slot::Arguments(args.to_vec()))?;
        if !refs.procedures.is_empty() { return Err(Error::Unsupported); }
        Ok(refs)
    }

    fn domain_predicate(self, value: &mut Expr, base: SqlType) -> Result<References, Error<C::Error>> {
        let refs = self.scalar_program(value, Slot::DomainValue(vec![base]))?;
        if value.sql_type().and_then(|ty| ty.builtin()) != Some(sql_types::Oid::BOOL) {
            return Err(Error::InvalidDefinition);
        }
        Ok(refs)
    }

    fn scalar_program(mut self, value: &mut Expr, slot: Slot) -> Result<References, Error<C::Error>> {
        self.row_expression = true;
        self.levels.push(Scope {
            slots: vec![slot],
            targets: 0,
            subqueries: Vec::new(),
            cte_widths: Vec::new(),
        });
        self.expr(value)?;
        if value.contains_set_returning_call() {
            return Err(Error::Unsupported);
        }
        Ok(self.references)
    }

    fn trigger(mut self, oid: Oid, value: &mut Expr) -> Result<References, Error<C::Error>> {
        self.register(oid)?;
        self.row_expression = true;
        self.trigger_type = Some(self.relations[&oid].row_type);
        self.levels.push(Scope {
            slots: vec![Slot::Base(oid), Slot::Base(oid)],
            targets: 0,
            subqueries: Vec::new(),
            cte_widths: Vec::new(),
        });
        self.expr(value)?;
        if value.sql_type().and_then(|ty| ty.builtin()) != Some(sql_types::Oid::BOOL)
            || value.contains_set_returning_call() {
            return Err(Error::InvalidDefinition);
        }
        Ok(self.references)
    }

    fn row(mut self, oid: Oid, values: &mut [Expr]) -> Result<References, Error<C::Error>> {
        if values.is_empty() {
            return Err(Error::InvalidDefinition);
        }
        self.register(oid)?;
        self.row_expression = true;
        self.levels.push(Scope {
            slots: vec![Slot::Base(oid)],
            targets: 0,
            subqueries: Vec::new(),
            cte_widths: Vec::new(),
        });
        for value in values {
            // A standalone field key follows the field's type. Only a
            // surrounding operator or routine has a bound input signature.
            self.visit_expr(value, false)?;
        }
        Ok(self.references)
    }
}

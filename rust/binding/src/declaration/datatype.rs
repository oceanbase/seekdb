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

//! Type declarations for columns, domains, routines and prepared parameters.
//! A named type is completed against the statement snapshot after syntax binding.
use ::catalog::Resolver;
use catalog_types::column_history::ColumnKind;
use charset::TextCollation;
use parser::{Node, NodeKind, TypeName};
use sql_error::{Diagnostic, SqlState};
use sql_types::declaration::IntegerDeclarationInput;
use sql_types::{Oid, SqlType};

/// The declaration carries the catalog kind and declared width, without a
/// column identity, default, nullability or other table-specific properties.
pub struct DeclaredType {
    pub kind: ColumnKind,
    pub size: u32,
    pub sql_type: Option<SqlType>,
}

impl DeclaredType {
    fn new(kind: ColumnKind, size: u32) -> Self {
        Self {
            kind,
            size,
            sql_type: kind.declared_type(size),
        }
    }

    fn from_type(ty: SqlType) -> Option<Self> {
        let (kind, size) = ColumnKind::from_type(&ty)?;
        Some(Self {
            kind,
            size,
            sql_type: Some(ty),
        })
    }

    pub fn parse(data_type: &Node, allow_lobs: bool, case_sensitive: bool) -> Option<Self> {
        let syntax = parser::expression::type_syntax(data_type);
        if case_sensitive
            && syntax.name == TypeName::Named
            && syntax.argument_count == 1
            && matches!(
                parser::expression::declared_type_name(data_type),
                Some((None | Some("pg_catalog"), "interval"))
            )
        {
            let size = u32::try_from(syntax.length).ok()?;
            let ty = Oid::INTERVAL.declared(size)?;
            return Self::from_type(ty);
        }
        if case_sensitive && syntax.name == TypeName::Time && syntax.argument_count <= 1 {
            let oid = match parser::expression::declared_type_name(data_type) {
                Some((_, "timetz")) => Oid::TIME_WITH_TIME_ZONE,
                _ => Oid::TIME,
            };
            let ty = if syntax.has_scale {
                oid.declared(syntax.scale.min(6) as u32)?
            } else {
                oid.sql_type()
            };
            return Self::from_type(ty);
        }
        if case_sensitive && syntax.name == TypeName::Bit {
            let oid = if syntax.spelling == "varbit" {
                Oid::VARBIT
            } else {
                Oid::BIT
            };
            let ty = if syntax.has_length {
                oid.declared(syntax.length.try_into().ok()?)
            } else if oid == Oid::BIT {
                oid.declared(1)
            } else {
                Some(oid.sql_type())
            }?;
            return Self::from_type(ty);
        }
        if case_sensitive
            && syntax.name == TypeName::Decimal
            && !syntax.is_unsigned
            && !syntax.zerofill
        {
            if syntax.has_precision {
                let scale = if syntax.has_scale { syntax.scale } else { 0 };
                let precision = u16::try_from(syntax.precision).ok()?;
                let scale = i16::try_from(scale as i64).ok()?;
                return Self::from_type(SqlType::numeric(precision, scale)?);
            }
            return Self::from_type(Oid::NUMERIC.sql_type());
        }
        let integer = syntax
            .integer_declaration()
            .and_then(|input| input.map(IntegerDeclarationInput::bind).transpose())
            .ok()?;
        let temporal =
            if case_sensitive && syntax.name == TypeName::Timestamp && syntax.argument_count <= 1 {
                let precision = if syntax.argument_count == 0 {
                    6
                } else {
                    syntax.scale
                };
                Some(sql_types::FractionalSecondsPrecision::new(precision)?)
            } else {
                None
            };
        let text = TextCollation::resolve(
            syntax.has_charset.then_some(syntax.charset),
            syntax.has_collation.then_some(syntax.collation),
            TextCollation::DEFAULT,
        )?;
        let lob = allow_lobs
            .then(|| {
                lob_kind(
                    &syntax,
                    text,
                    !syntax.has_charset && !syntax.binary && !syntax.has_collation,
                )
            })
            .flatten();
        let (kind, size) = match (integer, temporal, lob) {
            (Some(_), _, _) if syntax.name == TypeName::Boolean => (ColumnKind::Boolean, 1),
            (Some(integer), _, _) => {
                syntax.integer_sql_type()?;
                let width = integer.integer_type;
                let kind = ColumnKind::Signed(width);
                let size = catalog_types::integer_display_precision(width) as u32;
                (
                    kind,
                    integer
                        .declared_display_width
                        .map_or(size, |width| width as u32),
                )
            }
            (None, Some(precision), _) => {
                // An omitted precision has effective scale six but no typmod.
                (
                    ColumnKind::PgTimestamp,
                    if syntax.argument_count == 0 {
                        7
                    } else {
                        precision.digits().into()
                    },
                )
            }
            (None, None, Some(lob)) => lob,
            (None, None, None)
                if syntax.argument_count == 0
                    && !syntax.is_unsigned
                    && !syntax.zerofill
                    && matches!(syntax.name, TypeName::Float | TypeName::Double) =>
            {
                if syntax.name == TypeName::Float {
                    (ColumnKind::Float4, 4)
                } else {
                    (ColumnKind::Float8, 8)
                }
            }
            (None, None, None)
                if syntax.name == TypeName::VarChar
                    && syntax.argument_count == 0
                    && case_sensitive =>
            {
                (ColumnKind::CatalogScalar(Oid::VARCHAR), u16::MAX.into())
            }
            (None, None, None)
                if case_sensitive
                    && (syntax.name == TypeName::Array
                        || (syntax.name == TypeName::Named && syntax.argument_count == 0)) =>
            {
                (ColumnKind::Composite, u16::MAX.into())
            }
            (None, None, None)
                if case_sensitive
                    && syntax.name == TypeName::Date
                    && syntax.argument_count == 0 =>
            {
                (ColumnKind::Date, 10)
            }
            (None, None, None)
                if syntax.name == TypeName::Char
                    && syntax.argument_count == 0
                    && !syntax.binary
                    && !syntax.has_charset
                    && !syntax.has_collation =>
            {
                // The catalog name bpchar omits the length constraint. Only
                // SQL CHAR and CHARACTER default to one character.
                if case_sensitive
                    && matches!(
                        parser::expression::explicit_type_name(data_type),
                        Some((_, "bpchar"))
                    )
                {
                    ColumnKind::catalog_scalar(Oid::BPCHAR)?
                } else {
                    (ColumnKind::Char(text), 1)
                }
            }
            (None, None, None) => {
                let limit = if case_sensitive
                    && matches!(syntax.name, TypeName::Char | TypeName::VarChar)
                {
                    SqlType::MAX_CHARACTERS as u64
                } else if syntax.name == TypeName::Char {
                    u64::from(SqlType::MAX_CHAR_WIDTH)
                } else {
                    u64::from(SqlType::MAX_VARBINARY_BYTES)
                };
                if !syntax.has_length
                    || syntax.argument_count != 1
                    || syntax.length == 0
                    || syntax.length > limit
                {
                    return None;
                }
                let kind = match syntax.name {
                    TypeName::VarBinary => ColumnKind::Varbinary,
                    TypeName::VarChar | TypeName::Char
                        if !syntax.binary
                            && (!syntax.has_charset
                                || syntax.charset.eq_ignore_ascii_case(b"utf8mb4"))
                            && (!syntax.has_collation
                                || TextCollation::resolve(None, Some(syntax.collation), text)
                                    .is_some()) =>
                    {
                        if syntax.name == TypeName::Char {
                            ColumnKind::Char(text)
                        } else {
                            ColumnKind::Varchar(text)
                        }
                    }
                    _ => return None,
                };
                (kind, syntax.length as u32)
            }
        };
        Some(Self::new(kind, size))
    }

    fn resolve(
        self,
        resolver: Resolver<'_, '_>,
        node: &Node,
        name: &[u8],
        oid: Option<Oid>,
    ) -> error::Result<SqlType> {
        let resolved = match oid {
            Some(oid) => resolve_named_type(resolver, node, name, oid, self.kind, self.size)?,
            None => None,
        };
        resolved
            .unwrap_or(self)
            .sql_type
            .ok_or_else(sql_error::unsupported)
    }
}

fn lob_kind(
    syntax: &parser::TypeSyntax<'_>,
    text: TextCollation,
    raw_bytes: bool,
) -> Option<(ColumnKind, u32)> {
    if syntax.argument_count != 0 {
        return None;
    }
    let (tier, binary) = match syntax.name {
        TypeName::TinyText => (::sql_types::LobSize::Tiny, false),
        TypeName::Text => (::sql_types::LobSize::Normal, false),
        TypeName::MediumText => (::sql_types::LobSize::Medium, false),
        TypeName::LongText => (::sql_types::LobSize::Long, false),
        TypeName::TinyBlob => (::sql_types::LobSize::Tiny, true),
        TypeName::Blob => (::sql_types::LobSize::Normal, true),
        TypeName::MediumBlob => (::sql_types::LobSize::Medium, true),
        TypeName::LongBlob => (::sql_types::LobSize::Long, true),
        _ => return None,
    };
    if binary {
        raw_bytes.then_some((ColumnKind::Blob(tier), tier.max_bytes()))
    } else {
        Some((ColumnKind::Text(tier, text), tier.max_bytes()))
    }
}

pub fn declared_type_oid(resolver: Resolver<'_, '_>, target: &Node) -> error::Result<Option<Oid>> {
    let mut base = target;
    while let Some(parser::CollectionChildren::Array(element)) = base.collection_children() {
        base = element;
    }
    let Some((schema, name)) = parser::expression::declared_type_name(base) else {
        if target.collection_children().is_some() {
            return Err(sql_error::unsupported());
        }
        return Ok(None);
    };
    let oid = resolver.type_oid(schema, name)?.ok_or_else(|| {
        sql_error::Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        )
        .at_offset(target.span().start)
    })?;
    let oid = if target.collection_children().is_some() {
        resolver
            .array_type_oid(oid)?
            .ok_or_else(sql_error::unsupported)?
    } else {
        oid
    };
    Ok(Some(oid))
}

// Object identity lookup reports a missing type without the declaration's source position.
pub fn identity_type(resolver: Resolver<'_, '_>, node: &Node) -> error::Result<SqlType> {
    resolve_signature_type(resolver, node, true).map_err(|err| {
        match err.downcast::<sql_error::LocatedDiagnostic>() {
            Ok(located) if located.diagnostic.state == SqlState::UNDEFINED_OBJECT => {
                located.diagnostic.into()
            }
            Ok(located) => located.into(),
            Err(err) => err,
        }
    })
}

pub fn signature_type(resolver: Resolver<'_, '_>, node: &Node) -> error::Result<SqlType> {
    resolve_signature_type(resolver, node, false)
}

fn resolve_signature_type(
    resolver: Resolver<'_, '_>,
    node: &Node,
    aggregate_identity: bool,
) -> error::Result<SqlType> {
    if node.kind() == NodeKind::Missing {
        return Err(sql_error::syntax());
    }
    let declared = declared_type_oid(resolver, node)?;
    if aggregate_identity && declared == Some(Oid::ANY) {
        return Ok(Oid::ANY.sql_type());
    }
    if let Some(
        oid @ (Oid::ANYELEMENT
        | Oid::ANYARRAY
        | Oid::ANYENUM
        | Oid::ANYCOMPATIBLE
        | Oid::ANYCOMPATIBLEARRAY),
    ) = declared
    {
        return Ok(oid.sql_type());
    }
    let syntax = DeclaredType::parse(node, true, true).ok_or_else(sql_error::unsupported)?;
    let ty = syntax.resolve(resolver, node, b"arg", declared)?;
    if ty.is_domain() || ty.is_named_enum() {
        return Ok(ty);
    }
    if let Some(t) = ty.builtin() {
        if t.pseudo() || t != ty.oid() {
            return Err(sql_error::unsupported());
        }
        return Ok(t.sql_type());
    }
    if ty.enum_members().is_none() && ty.record_element().is_none() && ty.enum_element().is_none() {
        resolver.composite_fields(ty.oid())?;
    }
    Ok(ty)
}

/// Resolve a declaration including modifiers, independent of any table.
pub fn declaration_type(
    resolver: Resolver<'_, '_>,
    node: &Node,
    name: &[u8],
) -> error::Result<SqlType> {
    let syntax = DeclaredType::parse(node, true, true).ok_or_else(sql_error::unsupported)?;
    syntax.resolve(resolver, node, name, declared_type_oid(resolver, node)?)
}

/// Return a replacement only if catalog lookup refines the parsed type.
/// Built-ins with an explicit declaration keep their original modifiers.
pub fn resolve_named_type(
    resolver: Resolver<'_, '_>,
    target: &Node,
    name: &[u8],
    oid: Oid,
    kind: ColumnKind,
    size: u32,
) -> error::Result<Option<DeclaredType>> {
    let required = |ty| {
        DeclaredType::from_type(ty)
            .map(Some)
            .ok_or_else(sql_error::unsupported)
    };
    if let Some(ty) = oid.as_builtin() {
        if ty.pseudo() {
            return Err(Diagnostic::error(
                SqlState::INVALID_TABLE_DEFINITION,
                format!(
                    r#"column "{}" has pseudo-type {}"#,
                    String::from_utf8_lossy(name),
                    ty.name()
                ),
            )
            .into());
        }
        if !ty.supports_value() {
            return Err(sql_error::unsupported());
        }
        if ty == Oid::TIMESTAMPTZ && kind == ColumnKind::PgTimestamp {
            return Ok(Some(DeclaredType::new(ColumnKind::PgTimestampTz, size)));
        }
        if matches!(ty, Oid::TEXT | Oid::BYTEA) {
            let (kind, width) =
                ColumnKind::from_type(&ty.sql_type()).ok_or_else(sql_error::unsupported)?;
            return Ok(Some(DeclaredType::new(kind, width)));
        }
        if kind != ColumnKind::Composite {
            return Ok(None);
        }
        let (kind, width) = ColumnKind::catalog_scalar(ty).ok_or_else(sql_error::unsupported)?;
        let mut resolved = DeclaredType::new(kind, width);
        if ty.accepts_time_precision() || matches!(
            ty,
            Oid::VARCHAR_ARRAY | Oid::BPCHAR_ARRAY | Oid::NUMERIC_ARRAY | Oid::BIT_ARRAY | Oid::VARBIT_ARRAY
        ) {
            if let Some(array) = array_modifier(ty, target)? {
                resolved.sql_type = Some(array);
            }
        }
        return Ok(Some(resolved));
    }
    if let Some(domain) = resolver.domain_type(oid)? {
        return required(domain);
    }
    let row = resolver
        .type_definition(oid)?
        .ok_or(catalog::Error::InvalidCatalog)?;
    if let Some(ty) = resolver.range_type(oid)? {
        return required(ty);
    }
    if matches!(row.typtype.as_str(), "r" | "m") {
        return Err(sql_error::unsupported());
    }
    let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
    if row.typtype != "e" && !ty.is_composite() && ty.record_element().is_none() {
        return Err(sql_error::unsupported());
    }
    required(ty)
}

fn array_modifier(ty: Oid, target: &Node) -> error::Result<Option<SqlType>> {
    let mut element = target;
    while let Some(parser::CollectionChildren::Array(child)) = element.collection_children() {
        element = child;
    }
    let syntax = parser::expression::type_syntax(element);
    if ty.accepts_time_precision() {
        return syntax.has_scale.then(|| {
            let precision = u32::try_from(syntax.scale).map_err(|_| sql_error::unsupported())?;
            ty.declared(precision).ok_or_else(sql_error::unsupported)
        }).transpose();
    }
    if ty == Oid::NUMERIC_ARRAY {
        if syntax.has_precision {
            let precision =
                u16::try_from(syntax.precision).map_err(|_| sql_error::unsupported())?;
            let scale = if syntax.has_scale {
                syntax.scale as i64
            } else {
                0
            };
            let scale = i16::try_from(scale).map_err(|_| sql_error::unsupported())?;
            let element = SqlType::numeric(precision, scale).ok_or_else(sql_error::unsupported)?;
            return Ok(Some(
                SqlType::from_catalog(ty, element.typmod(), ty.default_collation())
                    .ok_or_else(sql_error::unsupported)?,
            ));
        }
        return Ok(None);
    }
    let length = match syntax.argument_count {
        0 if ty == Oid::BPCHAR_ARRAY
            && parser::expression::explicit_type_name(element).is_none() =>
        {
            Some(1)
        }
        0 => None,
        1 => Some(u32::try_from(syntax.length).map_err(|_| sql_error::unsupported())?),
        _ => return Err(sql_error::unsupported()),
    };
    length
        .map(|n| ty.declared(n).ok_or_else(sql_error::unsupported))
        .transpose()
}

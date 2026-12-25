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
#[derive(Clone)]
pub(crate) enum Datum {
    Null,
    Scalar(Oid, ScalarValue),
    Named(Oid, Vec<Datum>),
    Row(Oid, Vec<Field>),
}

#[derive(Clone)]
pub(crate) struct Field {
    pub name: String,
    pub ty: SqlType,
    pub value: Datum,
}

impl Datum {
    pub(crate) fn query_row(
        resolver: Resolver<'_>,
        columns: &[sql_spi::Column],
        values: Option<Vec<ScalarValue>>,
    ) -> error::Result<Self> {
        let mut values = values.into_iter().flatten();
        let mut fields = Vec::with_capacity(columns.len());
        for column in columns {
            let ty = column.1.clone();
            let value = values.next().unwrap_or(ScalarValue::NULL);
            fields.push(Field {
                name: column.0.clone(),
                value: Self::read(resolver, ty.clone(), value)?,
                ty,
            });
        }
        Ok(Self::Row(Oid::RECORD, fields))
    }

    #[inline]
    pub(crate) fn from_scalar(ty: Oid, value: ScalarValue) -> Self {
        if value.is_null() {
            Self::Null
        } else {
            Self::Scalar(ty, value)
        }
    }

    pub(crate) fn read(
        resolver: Resolver<'_>,
        ty: SqlType,
        value: ScalarValue,
    ) -> error::Result<Self> {
        if let Some(ty) = ty.base_type().builtin() {
            return Ok(Self::from_scalar(ty, value));
        }
        if value.is_null() {
            return Ok(Self::Null);
        }
        if ty.is_named_enum() || ty.record_element().is_some() || ty.range_subtype().is_some() {
            return Ok(Self::Scalar(ty.oid(), value));
        }
        let text = resolver.output(&value, Oid::TEXT)?;
        Self::decode(resolver, ty, text, 0)
    }

    pub(crate) fn decode(
        resolver: Resolver<'_>,
        ty: SqlType,
        text: String,
        depth: usize,
    ) -> error::Result<Self> {
        if let Some(ty) = ty.builtin() {
            return Ok(Self::Scalar(ty, resolver.input(text, ty, -1)?));
        }
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        let layout = resolver.composite_slots(ty.oid())?;
        let values = if layout.iter().all(Option::is_none) && text == "()" {
            Vec::new()
        } else {
            record::parse(text.as_bytes()).map_err(|_| sql_error::invalid_row())?
        };
        let mut values = values.into_iter();
        let mut fields = Vec::with_capacity(layout.len());
        for slot in layout {
            fields.push(match slot {
                None => Self::Null,
                Some((_, field)) => match values.next().ok_or_else(sql_error::invalid_row)? {
                    None => Self::Null,
                    Some(bytes) => Self::decode(
                        resolver,
                        field,
                        std::str::from_utf8(&bytes)?.into(),
                        depth + 1,
                    )?,
                },
            });
        }
        if values.next().is_some() {
            return Err(sql_error::invalid_row());
        }
        Ok(Self::Named(ty.oid(), fields))
    }

    pub(crate) fn fields(
        &self,
        resolver: Resolver<'_>,
    ) -> error::Result<Vec<(String, SqlType, &Self)>> {
        match self {
            Self::Row(_, fields) => Ok(fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.clone(), &f.value))
                .collect()),
            Self::Named(oid, fields) => Ok(resolver
                .composite_slots(*oid)?
                .into_iter()
                .enumerate()
                .filter_map(|(i, slot)| {
                    slot.map(|(name, ty)| (name, ty, fields.get(i).unwrap_or(&Self::Null)))
                })
                .collect()),
            _ => Err(sql_error::unsupported()),
        }
    }

    pub(crate) fn display(&self, resolver: Resolver<'_>) -> error::Result<String> {
        match self {
            Self::Null => Ok("<NULL>".into()),
            Self::Scalar(Oid::BOOL, value) => Ok(resolver.diagnostic_value(value, Oid::BOOL)?),
            Self::Scalar(ty, value) if ty.as_builtin().is_none() => {
                Ok(resolver.output(value, Oid::TEXT)?)
            }
            Self::Scalar(ty, value) => Ok(resolver.output(value, *ty)?),
            _ => {
                let mut out = vec![b'('];
                for (i, (_, _, value)) in self.fields(resolver)?.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    if !matches!(value, Self::Null) {
                        record::append(&mut out, value.display(resolver)?.as_bytes());
                    }
                }
                out.push(b')');
                Ok(std::str::from_utf8(&out)?.into())
            }
        }
    }
}

impl Datum {
    pub(crate) fn into_domain(self, host: &dyn Host, domain: &SqlType) -> error::Result<Self> {
        let base = domain.base_type();
        let value = self
            .assignment(host, base.oid())?
            .apply_typmod(host.types(), base)?;
        let scalar = value.scalar()?;
        host.check_domain(domain.oid(), &scalar)?;
        Ok(value)
    }

    pub(crate) fn assignment(self, host: &dyn Host, target: Oid) -> error::Result<Self> {
        let resolver = host.types();
        let Self::Scalar(source, ref value) = self else {
            return self.cast(resolver, target);
        };
        if source == target
            || !source.is_builtin()
            || !target.as_builtin().is_some_and(|ty| !ty.pseudo())
        {
            return self.cast(resolver, target);
        }
        let Some(result) = host.assign(source, target, value)? else {
            if source == Oid::BOOL {
                let text = resolver.diagnostic_value(value, source)?;
                return Ok(Self::Scalar(target, resolver.input(text, target, -1)?));
            }
            return self.cast(resolver, target);
        };
        // SPI assignment above accepts only built-in scalar targets.
        Ok(Self::from_scalar(target, result))
    }

    pub(crate) fn cast(self, resolver: Resolver<'_>, target: Oid) -> error::Result<Self> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Row(oid, _) | Self::Named(oid, _) if target == oid || target == Oid::RECORD => {
                Ok(self)
            }
            Self::Scalar(oid, _) if target == oid => Ok(self),
            Self::Scalar(oid, value) if target.as_builtin().is_some_and(|ty| !ty.pseudo()) => {
                let text = resolver.output(&value, oid)?;
                if target == Oid::BOOL {
                    let boolean = sql_types::postgres::parse_boolean(&text).ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::INVALID_TEXT_REPRESENTATION,
                            format!(r#"invalid input syntax for type boolean: "{text}""#),
                        )
                    })?;
                    return Ok(Self::Scalar(target, ScalarValue::boolean(boolean)));
                }
                Ok(Self::Scalar(target, resolver.input(text, target, -1)?))
            }
            _ => Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "record assignment has incompatible type",
            )
            .into()),
        }
    }

    pub(crate) fn return_value(
        self,
        resolver: Resolver<'_>,
        target: Oid,
    ) -> error::Result<ScalarValue> {
        if !matches!(self, Self::Row(..) | Self::Named(..)) {
            return self.cast(resolver, target)?.scalar();
        }
        if target != Oid::RECORD && target.as_builtin().is_some() {
            let text = self.display(resolver)?;
            return Ok(resolver.input(text, target, -1)?);
        }
        if let Self::Row(_, fields) = &self {
            if target != Oid::RECORD {
                let layout = resolver.composite_fields(target)?;
                let mut mismatch = Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "returned record type does not match expected record type",
                );
                for (i, (field, (name, ty))) in fields.iter().zip(&layout).enumerate() {
                    if field.ty.oid() != ty.oid() {
                        mismatch.detail = Some(format!(
                            r#"Returned type {} does not match expected type {} in column "{name}" (position {})."#,
                            resolver.format_type(field.ty.oid(), None)?,
                            resolver.format_type(ty.oid(), None)?,
                            i + 1
                        ));
                        return Err(mismatch.into());
                    }
                }
                if fields.len() != layout.len() {
                    mismatch.detail = Some(format!("Number of returned columns ({}) does not match expected column count ({}).",fields.len(),layout.len()));
                    return Err(mismatch.into());
                }
            }
        }
        Ok(ScalarValue::binary(
            self.display(resolver)?.into_bytes().into(),
        ))
    }

    #[inline]
    pub(crate) fn scalar(&self) -> error::Result<ScalarValue> {
        match self {
            Self::Null => Ok(ScalarValue::NULL),
            Self::Scalar(_, value) => Ok(value.clone()),
            _ => Err(sql_error::unsupported()),
        }
    }
}

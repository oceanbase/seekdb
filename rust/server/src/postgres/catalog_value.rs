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

//! PostgreSQL encodings whose binary representation differs from the
//! native integer or string stored in the catalog.
use bytes::{BufMut, BytesMut};
use pgwire::types::{format::FormatOptions, ToSqlText};
use postgres_types::{to_sql_checked, IsNull, ToSql, Type};
use ::sql_types::postgres::{routines::procedure_label, Oid};
use std::error::Error;

#[derive(Debug)]
pub(super) struct Vector<'a>(pub &'a str);

type Encoded = Result<IsNull, Box<dyn Error + Sync + Send>>;

#[derive(Debug)]
pub(super) struct InternalChar(pub u8);

impl ToSql for InternalChar {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_u8(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::CHAR
    }
    to_sql_checked!();
}

impl ToSqlText for InternalChar {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        values::write_postgres_char(out, self.0)?;
        Ok(IsNull::No)
    }
}

impl ToSql for Vector<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        let small = *ty == Type::INT2_VECTOR;
        let elements = self.0.split_ascii_whitespace();
        out.put_i32(1);
        out.put_i32(0);
        out.put_u32(if small { Type::INT2 } else { Type::OID }.oid());
        out.put_i32(elements.clone().count().try_into()?);
        out.put_i32(0);
        for element in elements {
            if small {
                out.put_i32(2);
                out.put_i16(element.parse()?);
            } else {
                out.put_i32(4);
                out.put_u32(element.parse()?);
            }
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::INT2_VECTOR | Type::OID_VECTOR)
    }
    to_sql_checked!();
}

impl ToSqlText for Vector<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct Procedure(pub u32);
impl ToSql for Procedure {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_u32(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::REGPROC
    }
    to_sql_checked!();
}

impl ToSqlText for Procedure {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(procedure_label(Oid(self.0)).as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct Regtype(pub u32);

impl ToSql for Regtype {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_u32(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::REGTYPE
    }
    to_sql_checked!();
}

impl ToSqlText for Regtype {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        match Oid(self.0) {
            Oid::INVALID => out.put_slice(b"-"),
            oid if oid.is_builtin() => out.put_slice(oid.display_name().as_bytes()),
            _ => out.put_slice(self.0.to_string().as_bytes()),
        }
        Ok(IsNull::No)
    }
}

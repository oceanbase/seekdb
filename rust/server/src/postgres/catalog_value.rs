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
use sql_types::postgres::Oid;
use std::error::Error;

use sql_types::postgres::Array;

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

#[derive(Debug)]
pub(super) struct IntervalField(pub pg_interval::Interval);

impl ToSql for IntervalField {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        ToSql::to_sql(&self.0, ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::INTERVAL
    }

    to_sql_checked!();
}

impl ToSqlText for IntervalField {
    fn to_sql_text(&self, ty: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        if let Some(value) = sql::interval::infinity(&self.0) {
            out.extend_from_slice(value.as_bytes());
            return Ok(IsNull::No);
        }
        let start = out.len();
        let result = self.0.to_sql_text(ty, out, options)?;
        // pgwire pads fractions to six places in the default style.
        if options.interval_style.eq_ignore_ascii_case("postgres") && out[start..].contains(&b'.') {
            while out.last() == Some(&b'0') { out.truncate(out.len() - 1); }
            if out.last() == Some(&b'.') { out.truncate(out.len() - 1); }
        }
        Ok(result)
    }
}

#[derive(Debug)]
pub(super) struct JsonField<'a>(pub &'a str);

impl ToSql for JsonField<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        if *ty == Type::JSONB {
            out.put_u8(1);
        }
        out.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::JSON | Type::JSONB)
    }

    to_sql_checked!();
}

impl ToSqlText for JsonField<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct UuidField(pub sql_types::postgres::Uuid);

impl ToSql for UuidField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::UUID
    }

    to_sql_checked!();
}

impl ToSqlText for UuidField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.hyphenated().encode_lower(&mut [0; 36]).as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct NetworkField(pub sql_types::postgres::Network);

impl ToSql for NetworkField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        let value = self.0;
        out.put_u8(if value.address.is_ipv4() { 2 } else { 3 });
        out.put_u8(value.bits);
        out.put_u8(value.cidr.into());
        match value.address {
            std::net::IpAddr::V4(v) => { out.put_u8(4); out.put_slice(&v.octets()); }
            std::net::IpAddr::V6(v) => { out.put_u8(16); out.put_slice(&v.octets()); }
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::INET | Type::CIDR)
    }
    to_sql_checked!();
}

impl ToSqlText for NetworkField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct PointField(pub sql_types::postgres::Point);

impl ToSql for PointField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        let sql_types::postgres::Point(x, y) = self.0;
        out.put_f64(x);
        out.put_f64(y);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::POINT
    }
    to_sql_checked!();
}

impl ToSqlText for PointField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct MoneyField(pub i64);

impl ToSql for MoneyField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_i64(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::MONEY
    }
    to_sql_checked!();
}

impl ToSqlText for MoneyField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(sql_types::postgres::Money(self.0).to_string().as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct SystemId(pub i64);

impl SystemId {
    pub fn decode(ty: &Type, bytes: &[u8], binary: bool) -> Option<i64> {
        if *ty == Type::PG_LSN {
            use sql_types::postgres::Lsn;
            let value = if binary {
                Lsn(u64::from_be_bytes(bytes.try_into().ok()?))
            } else {
                Lsn::parse(std::str::from_utf8(bytes).ok()?)?
            };
            return Some(value.packed());
        }
        if binary {
            let len = match *ty { Type::TID => 6, Type::XID8 => 8, _ => 4 };
            if bytes.len() != len {
                return None;
            }
            let mut buf = [0u8; 8];
            buf[8 - len..].copy_from_slice(bytes);
            return Some(i64::from_be_bytes(buf));
        }
        let s = std::str::from_utf8(bytes).ok()?;
        if *ty == Type::TID {
            return Some(sql_types::postgres::TupleId::parse(s)?.packed());
        }
        if *ty == Type::XID8 {
            return Some(s.trim().parse::<u64>().ok()? as i64);
        }
        let n = s.trim().parse::<i64>().ok()?;
        (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n).then_some(i64::from(n as u32))
    }
}

impl ToSql for SystemId {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        if *ty == Type::TID {
            out.put_slice(&self.0.to_be_bytes()[2..]);
        } else if *ty == Type::PG_LSN {
            out.put_u64(sql_types::postgres::Lsn::unpack(self.0).0);
        } else if *ty == Type::XID8 {
            out.put_i64(self.0);
        } else {
            out.put_u32(self.0.try_into()?);
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::TID | Type::XID | Type::XID8 | Type::PG_LSN | Type::CID)
    }
    to_sql_checked!();
}

impl ToSqlText for SystemId {
    fn to_sql_text(&self, ty: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        let value = if *ty == Type::TID {
            sql_types::postgres::TupleId::unpack(self.0).ok_or("invalid tuple ID")?.to_string()
        } else if *ty == Type::XID8 {
            (self.0 as u64).to_string()
        } else if *ty == Type::PG_LSN {
            sql_types::postgres::Lsn::unpack(self.0).to_string()
        } else {
            u32::try_from(self.0)?.to_string()
        };
        out.put_slice(value.as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct ArrayField {
    pub ty: Oid,
    pub array: Array,
}

type Encoded = Result<IsNull, Box<dyn Error + Sync + Send>>;

impl ArrayField {
    /// Decode the same one-dimensional values as the binary encoder.
    /// Grow from the actual payload, never from the caller's element count.
    pub(super) fn decode_binary(bytes: &[u8], element: Oid) -> Option<Array> {
        use fallible_iterator::FallibleIterator;
        let input = postgres_protocol::types::array_from_sql(bytes).ok()?;
        if input.element_type() != element.0 {
            return None;
        }
        let mut dimensions = input.dimensions();
        let lower = match dimensions.next().ok()? {
            Some(dim) => {
                dim.lower_bound.checked_add(dim.len)?;
                if dimensions.next().ok()?.is_some() {
                    return None;
                }
                dim.lower_bound
            }
            None => 1,
        };
        let mut values = input.values();
        let mut elements = Vec::new();
        while let Some(item) = values.next().ok()? {
            let Some(raw) = item else {
                elements.push(None);
                continue;
            };
            let value = match element {
                Oid::OID | Oid::REGCLASS => u32::from_be_bytes(raw.try_into().ok()?).to_string(),
                Oid::INT2 => i16::from_be_bytes(raw.try_into().ok()?).to_string(),
                Oid::INT4 => i32::from_be_bytes(raw.try_into().ok()?).to_string(),
                Oid::FLOAT4 => sql_types::postgres::FloatText(f32::from_be_bytes(raw.try_into().ok()?)).to_string(),
                Oid::FLOAT8 => sql_types::postgres::FloatText(f64::from_be_bytes(raw.try_into().ok()?)).to_string(),
                Oid::TEXT | Oid::NAME if !raw.contains(&0) => std::str::from_utf8(raw).ok()?.to_owned(),
                Oid::CHAR if raw == [0] => String::new(),
                Oid::CHAR if raw.len() == 1 => std::str::from_utf8(raw).ok()?.to_owned(),
                _ => return None,
            };
            elements.push(Some(value));
        }
        Some(Array { lower, elements })
    }
}

impl ToSql for ArrayField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        let element = self.ty.array_element().ok_or("expected array type")?;
        let values = &self.array.elements;
        out.put_i32(i32::from(!values.is_empty()));
        out.put_i32(i32::from(values.iter().any(Option::is_none)));
        out.put_u32(element.0);
        if !values.is_empty() {
            out.put_i32(values.len().try_into()?);
            out.put_i32(self.array.lower);
        }
        for value in values {
            let Some(value) = value else {
                out.put_i32(-1);
                continue;
            };
            match element {
                Oid::FLOAT4 => { out.put_i32(4); out.put_f32(value.parse()?); }
                Oid::FLOAT8 => { out.put_i32(8); out.put_f64(value.parse()?); }
                Oid::INT2 => { out.put_i32(2); out.put_i16(value.parse()?); }
                Oid::INT4 => { out.put_i32(4); out.put_i32(value.parse()?); }
                Oid::INT8 => { out.put_i32(8); out.put_i64(value.parse()?); }
                Oid::TID => {
                    let id = sql_types::postgres::TupleId::parse(value).ok_or("invalid tuple ID")?;
                    out.put_i32(6);
                    out.put_slice(&id.packed().to_be_bytes()[2..]);
                }
                Oid::UUID => {
                    let id = sql_types::postgres::parse_uuid(value.as_bytes()).ok_or("invalid UUID")?;
                    out.put_i32(16);
                    out.put_slice(id.as_bytes());
                }
                Oid::OID | Oid::REGCLASS => { out.put_i32(4); out.put_u32(value.parse()?); }
                Oid::CHAR => { out.put_i32(1); out.put_u8(value.as_bytes().first().copied().unwrap_or(0)); }
                Oid::TEXT | Oid::NAME => {
                    out.put_i32(value.len().try_into()?);
                    out.put_slice(value.as_bytes());
                }
                _ => return Err("unsupported array element".into()),
            }
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        Oid::as_builtin(Oid(ty.oid())).and_then(Oid::array_element).is_some()
    }
    to_sql_checked!();
}

impl ToSqlText for ArrayField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        if matches!(self.ty, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            for (index, value) in self.array.elements.iter().flatten().enumerate() {
                if index > 0 { out.put_u8(b' '); }
                out.put_slice(value.as_bytes());
            }
        } else {
            out.put_slice(self.array.to_string().as_bytes());
        }
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct Object(pub u32, pub String);

impl ToSql for Object {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_u32(self.0);
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::REGCLASS | Type::REGPROC | Type::REGPROCEDURE | Type::REGOPERATOR | Type::REGROLE | Type::REGNAMESPACE | Type::REGTYPE)
    }
    to_sql_checked!();
}

impl ToSqlText for Object {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.1.as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct GeometryField(pub sql_types::postgres::Geometry);

impl ToSql for GeometryField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        use sql_types::postgres::Geometry;
        let points = self.0.points();
        if let Geometry::Path { closed, .. } = &self.0 {
            out.put_u8((*closed).into());
        }
        if matches!(self.0, Geometry::Path { .. } | Geometry::Polygon(_)) {
            out.put_i32(points.len().try_into()?);
        }
        for point in points {
            out.put_f64(point.0);
            out.put_f64(point.1);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::LSEG | Type::BOX | Type::PATH | Type::POLYGON)
    }

    to_sql_checked!();
}

impl ToSqlText for GeometryField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct SnapshotField(pub sql_types::postgres::PgSnapshot);

impl ToSql for SnapshotField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_i32(i32::try_from(self.0.xip.len())?);
        out.put_u64(self.0.xmin);
        out.put_u64(self.0.xmax);
        for &id in &self.0.xip {
            out.put_u64(id);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::PG_SNAPSHOT
    }

    to_sql_checked!();
}

impl ToSqlText for SnapshotField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.extend_from_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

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
use sql_types::postgres::integer;
use std::error::Error;

// Arrays are formatted by ArrayField. A complete scalar or record must
// reach the wire as-is, including quotes, backslashes and literal "NULL".
#[derive(Debug)]
pub(super) struct ScalarText<'a>(pub &'a str);

impl ToSql for ScalarText<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        self.0.to_sql(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        <&str as ToSql>::accepts(ty)
    }

    to_sql_checked!();
}

impl ToSqlText for ScalarText<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct NativeText<'a>(pub &'a [u8]);

impl ToSql for NativeText<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.extend_from_slice(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::TEXT
    }
    to_sql_checked!();
}

impl ToSqlText for NativeText<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        let len = self.0.iter().position(|b| *b == 0).unwrap_or(self.0.len());
        out.extend_from_slice(&self.0[..len]);
        Ok(IsNull::No)
    }
}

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
        sql_types::postgres::write_char(out, self.0)?;
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct ClockField(pub sql_types::postgres::time::Time);

impl ToSql for ClockField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_i64(self.0.micros);
        if let Some(east) = self.0.east {
            // The wire format uses seconds west of UTC.
            out.put_i32(-east);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::TIME | Type::TIMETZ)
    }

    to_sql_checked!();
}

impl ToSqlText for ClockField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.extend_from_slice(self.0.to_string().as_bytes());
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
    fn to_sql_text(&self, _ty: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        let text = sql::interval::format(self.0, &options.interval_style);
        out.extend_from_slice(text.as_bytes());
        Ok(IsNull::No)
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
pub(super) struct DateField(pub sql_types::postgres::DateValue);

impl ToSql for DateField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_i32(self.0.wire_days());
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::DATE
    }
    to_sql_checked!();
}

impl ToSqlText for DateField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        let style = sql_types::postgres::DateStyle::parse(&options.date_style);
        out.put_slice(self.0.text(style).as_bytes());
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

fn is_unsigned_id(ty: &Type) -> bool {
    *ty == Type::XID8 || ty.oid() == sql_types::Oid::OID8.0
}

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
            if is_unsigned_id(ty) {
                return Some(integer::pack_unsigned(u64::from_be_bytes(bytes.try_into().ok()?)));
            }
            let len = if *ty == Type::TID { 6 } else { 4 };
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
        } else if is_unsigned_id(ty) {
            out.put_u64(integer::unpack_unsigned(self.0));
        } else {
            out.put_u32(self.0.try_into()?);
        }
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        is_unsigned_id(ty) || matches!(*ty, Type::TID | Type::XID | Type::PG_LSN | Type::CID)
    }
    to_sql_checked!();
}

impl ToSqlText for SystemId {
    fn to_sql_text(&self, ty: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        let value = if *ty == Type::TID {
            sql_types::postgres::TupleId::unpack(self.0).ok_or("invalid tuple ID")?.to_string()
        } else if is_unsigned_id(ty) {
            integer::unpack_unsigned(self.0).to_string()
        } else if *ty == Type::PG_LSN {
            sql_types::postgres::Lsn::unpack(self.0).to_string()
        } else {
            u32::try_from(self.0)?.to_string()
        };
        out.put_slice(value.as_bytes());
        Ok(IsNull::No)
    }
}

type Encoded = Result<IsNull, Box<dyn Error + Sync + Send>>;

#[derive(Debug)]
pub(super) struct Object(pub u32, pub String);

impl ToSql for Object {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_u32(self.0);
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        ty.oid() == sql_types::Oid::REGDATABASE.0 || matches!(*ty, Type::REGCLASS | Type::REGOPER | Type::REGCOLLATION | Type::REGDICTIONARY | Type::REGPROC | Type::REGPROCEDURE | Type::REGOPERATOR | Type::REGROLE | Type::REGCONFIG | Type::REGNAMESPACE | Type::REGTYPE)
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
        matches!(*ty, Type::PG_SNAPSHOT | Type::TXID_SNAPSHOT)
    }

    to_sql_checked!();
}

impl ToSqlText for SnapshotField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.extend_from_slice(self.0.to_string().as_bytes());
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct LineField(pub sql_types::postgres::Line);

impl ToSql for LineField {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        for coefficient in self.0.coefficients() {
            out.put_f64(coefficient);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::LINE
    }
    to_sql_checked!();
}

impl ToSqlText for LineField {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        out.put_u8(b'{');
        for (i, coefficient) in self.0.coefficients().into_iter().enumerate() {
            if i > 0 { out.put_u8(b','); }
            super::numeric::Float(coefficient).to_sql_text(&Type::FLOAT8, out, options)?;
        }
        out.put_u8(b'}');
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct BitField<'a>(pub &'a [u8]);

impl ToSql for BitField<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_i32(i32::try_from(self.0.len())?);
        for chunk in self.0.chunks(8) {
            let bits = chunk.iter().fold(0u8, |a, b| (a << 1) | (b & 1));
            out.put_u8(bits << (8 - chunk.len()));
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::BIT | Type::VARBIT)
    }
    to_sql_checked!();
}

impl ToSqlText for BitField<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(self.0);
        Ok(IsNull::No)
    }
}

#[derive(Debug)]
pub(super) struct MacField<'a>(pub &'a [u8]);

impl ToSql for MacField<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        out.put_slice(self.0);
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::MACADDR | Type::MACADDR8)
    }
    to_sql_checked!();
}

impl ToSqlText for MacField<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        out.put_slice(sql_types::postgres::mac::MacAddress(self.0).to_string().as_bytes());
        Ok(IsNull::No)
    }
}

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

use super::{Error, LocalTabletId, Oid, Result};
use catalog_types::{
    column_history::{ColumnDefinition, ColumnKind},
    native_table::VersionedColumns,
};
use sql_types::IntegerWidth;
use sql_types::postgres::routines::{Coercion, ProcedureKind, Volatility};
use storage_row::{Encoder, Fields, Layout};

pub(crate) struct IndexDefinition {
    pub oid: Oid,
    pub name: &'static str,
    pub keys: &'static [&'static str],
    pub unique: bool,
    pub primary: bool,
}

pub(crate) struct Definition {
    pub indexes: &'static [IndexDefinition],
    pub oid: Oid,
    pub name: &'static str,
    pub shared: bool,
    columns: &'static [ColumnSpec],
}

/// Only the image and index keys are needed once a change has been
/// checked against the concrete row type and primary key.
pub(crate) trait RowImage {
    fn encode(&self, writer: Option<u32>) -> Result<Vec<u8>>;
    fn indexes(&self) -> Vec<(Oid, Vec<u8>)>;
}

pub(crate) trait Record: RowImage + Clone + Eq + Send + Sync + 'static {
    const DEF: Definition;
    type Key: Copy + Eq + Into<i64> + TryFrom<i64>;
    fn key(&self) -> Self::Key;
    fn heap_bytes(&self) -> usize;
    fn decode(key: i64, bytes: &[u8]) -> Result<Self>;
}

// The primary key occupies column 16 and is stored separately from the image.
const KEY_COLUMN: u32 = 16;

// Field codecs can only reject the row image. Carry this single failure
// through the field calls and build the catalog error at the row boundary.
#[derive(Debug)]
struct InvalidImage;

type ImageResult<T> = std::result::Result<T, InvalidImage>;

impl From<InvalidImage> for Error {
    fn from(_: InvalidImage) -> Self {
        Self::InvalidCatalog
    }
}

struct RowEncoder {
    fields: Encoder,
    column: u32,
}

impl RowEncoder {
    fn new() -> Self {
        Self { fields: Encoder::with_capacity(128), column: KEY_COLUMN }
    }

    fn push(&mut self, bytes: Option<&[u8]>) -> ImageResult<()> {
        self.column += 1;
        self.fields.push(self.column, bytes).ok_or(InvalidImage)
    }

    fn finish(mut self, writer: Option<u32>) -> ImageResult<Vec<u8>> {
        if let Some(xid) = writer {
            self.fields.push(Layout::WRITER_XID, Some(&xid.to_le_bytes())).ok_or(InvalidImage)?;
        }
        self.fields.finish_image(0).ok_or(InvalidImage)
    }
}

struct RowDecoder<'a> {
    fields: Fields<'a>,
    column: u32,
}

impl<'a> RowDecoder<'a> {
    fn new(bytes: &'a [u8]) -> ImageResult<Self> {
        Ok(Self { fields: Fields::new(bytes).ok_or(InvalidImage)?, column: KEY_COLUMN })
    }

    fn next(&mut self) -> ImageResult<Option<&'a [u8]>> {
        let (id, bytes) = self.fields.next_value().flatten().ok_or(InvalidImage)?;
        self.column += 1;
        if id != self.column {
            return Err(InvalidImage);
        }
        Ok(bytes)
    }

    fn read<T: Field>(&mut self) -> ImageResult<T> {
        T::parse(self.next()?).ok_or(InvalidImage)
    }

    fn finish(mut self) -> ImageResult<()> {
        let mut trailer = self.fields.next_value().flatten().ok_or(InvalidImage)?;
        if let (Layout::WRITER_XID, Some([_, _, _, _])) = trailer {
            trailer = self.fields.next_value().flatten().ok_or(InvalidImage)?;
        }
        if trailer != (Layout::GENERATION, Some(&[0; 4][..])) || self.fields.next_encoded_field() != Some(None) {
            return Err(InvalidImage);
        }
        Ok(())
    }
}

trait Field: Sized {
    const KIND: ColumnKind;
    const NULLABLE: bool = false;
    fn heap_bytes(&self) -> usize;
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()>;
    fn parse(bytes: Option<&[u8]>) -> Option<Self>;
}
// Keep the exact float4 representation for equality of catalog row images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Float4(u32);

impl Float4 {
    pub(crate) fn value(self) -> f32 {
        f32::from_bits(self.0)
    }
}

impl From<f32> for Float4 {
    fn from(value: f32) -> Self {
        Self(value.to_bits())
    }
}

impl Field for Float4 {
    const KIND: ColumnKind = ColumnKind::Float4;
    fn heap_bytes(&self) -> usize {
        0
    }
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        row.push(Some(&f64::from(self.value()).to_le_bytes()))
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some((f64::from_le_bytes(bytes?.try_into().ok()?) as f32).into())
    }
}

impl Field for i64 {
    fn heap_bytes(&self) -> usize {
        0
    }
    const KIND: ColumnKind = ColumnKind::Signed(IntegerWidth::I64);
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        row.push(Some(&self.to_le_bytes()))
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(Self::from_le_bytes(bytes?.try_into().ok()?))
    }
}
// Preserve the signed 64-bit row encoding used by the SQL row codec.
impl Field for Oid {
    const KIND: ColumnKind = i64::KIND;
    fn heap_bytes(&self) -> usize {
        0
    }
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        i64::from(*self).write_field(row)
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        i64::parse(bytes)?.try_into().ok()
    }
}
impl Field for LocalTabletId {
    const KIND: ColumnKind = i64::KIND;
    fn heap_bytes(&self) -> usize {
        0
    }
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        i64::from(self.0).write_field(row)
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(Self(i64::parse(bytes)?.try_into().ok()?))
    }
}

impl Field for String {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
    const KIND: ColumnKind = ColumnKind::Varchar(charset::TextCollation::C);
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        row.push(Some(self.as_bytes()))
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Self::from_utf8(bytes?.to_vec()).ok()
    }
}
impl Field for Vec<u8> {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
    const KIND: ColumnKind = ColumnKind::Varbinary;
    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        row.push(Some(self))
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(bytes?.to_vec())
    }
}

impl<T: Field> Field for Option<T> {
    const KIND: ColumnKind = T::KIND;
    const NULLABLE: bool = true;

    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, Field::heap_bytes)
    }

    fn write_field(&self, row: &mut RowEncoder) -> ImageResult<()> {
        match self {
            Some(value) => value.write_field(row),
            None => row.push(None),
        }
    }

    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        match bytes {
            None => Some(None),
            Some(_) => T::parse(bytes).map(Some),
        }
    }
}

struct ColumnSpec {
    name: &'static str,
    kind: ColumnKind,
    logical: Option<Oid>,
    nullable: bool,
}

impl ColumnSpec {
    const fn new<T: Field>(name: &'static str, logical: Option<Oid>) -> Self {
        Self { name, kind: T::KIND, logical, nullable: T::NULLABLE }
    }
}

impl Definition {
    pub fn includes(&self, oid: Oid) -> bool {
        self.oid == oid || self.indexes.iter().any(|i| i.oid == oid)
    }

    pub(crate) fn schema(&self) -> VersionedColumns {
        let mut columns = Vec::with_capacity(self.columns.len());
        for (slot, spec) in self.columns.iter().enumerate() {
            let mut column = ColumnDefinition::for_create(
                i64::from(KEY_COLUMN) + slot as i64,
                spec.name.as_bytes().to_vec(),
                spec.kind,
                if matches!(spec.kind, ColumnKind::Signed(_)) { 8 } else { 65535 },
                i64::from(slot == 0),
                spec.nullable,
            );
            column.sql_type = spec.logical.map(Oid::sql_type);
            column.visible = spec.logical.is_some();
            columns.push(column);
        }
        VersionedColumns::initial(columns)
    }
}

// Field order fixes the physical column IDs. Underscore fields participate in
// storage and recovery, but never in name resolution or star expansion.
macro_rules! field_type {
    (OptionalInt2) => {
        Some(Oid::INT2)
    };
    (OptionalName) => {
        Some(Oid::NAME)
    };
    (OptionalBytes) => {
        Some(Oid::BYTEA)
    };
    (OptionalTimestamptz) => {
        Some(Oid::TIMESTAMPTZ)
    };
    (OptionalText) => {
        Some(Oid::TEXT)
    };
    (OptionalCharArray) => { Some(Oid::CHAR_ARRAY) };
    (OptionalOidArray) => {
        Some(Oid::OID_ARRAY)
    };
    (OptionalInt2Array) => {
        Some(Oid::INT2_ARRAY)
    };
    (OptionalInt2Vector) => {
        Some(Oid::INT2_VECTOR)
    };
    (OptionalFloat4Array) => { Some(Oid::FLOAT4_ARRAY) };
    (OptionalAnyArray) => { Some(Oid::ANYARRAY) };
    (OptionalArray) => {
        Some(Oid::TEXT_ARRAY)
    };
    (Acl) => {
        Some(Oid::ACLITEM_ARRAY)
    };
    (OptionalNode) => {
        Some(Oid::PG_NODE_TREE)
    };
    (Filenode) => {
        Some(Oid::OID)
    };
    (HiddenInt) => {
        None
    };
    (HiddenBytes) => {
        None
    };
    ($ty:ident) => {
        Some(Oid::$ty)
    };
}

macro_rules! stored {
    (OptionalInt2) => { Option<i64> };
    (OptionalName) => { Option<String> };
    (OptionalText) => { Option<String> };
    (OptionalTimestamptz) => { Option<i64> };
    (OptionalBytes) => { Option<Vec<u8>> };
    (OptionalCharArray) => { Option<String> };
    (OptionalOidArray) => { Option<String> };
    (OptionalInt2Array) => { Option<String> };
    (OptionalInt2Vector) => { Option<String> };
    (OptionalFloat4Array) => { Option<String> };
    (OptionalAnyArray) => { Option<String> };
    (OptionalArray) => { Option<String> };
    (Acl) => { Option<String> };
    (OptionalNode) => { Option<String> };
    (TEXT) => { String };
    (Filenode) => { LocalTabletId };
    (OID) => { Oid };
    (REGPROC) => { Oid };
    (FLOAT4) => { Float4 };
    (NAME) => { String };
    (TEXT_ARRAY) => { String };
    (CHAR_ARRAY) => { String };
    (OID_ARRAY) => { String };
    (PG_NODE_TREE) => { String };
    (CHAR($domain:ident)) => { $domain };
    (CHAR) => { String };
    (INT2_VECTOR) => { String };
    (INT2_ARRAY) => { String };
    (OID_VECTOR) => { String };
    (BYTEA) => { Vec<u8> };
    (HiddenBytes) => { Vec<u8> };
    ($integer:ident) => { i64 };
}

// Catalog names and signature vectors cannot contain NUL. Terminate
// non-final text parts so a shorter name never aliases a longer name.
trait KeyPart {
    fn append_key(&self, out: &mut Vec<u8>, last: bool);
}

impl KeyPart for i64 {
    fn append_key(&self, out: &mut Vec<u8>, _: bool) {
        out.extend_from_slice(&self.to_be_bytes());
    }
}

pub(crate) fn enum_order_key(position: f32) -> u32 {
    let bits = if position == 0.0 { 0 } else { position.to_bits() };
    let sign = 1 << 31;
    if bits & sign == 0 { bits ^ sign } else { !bits }
}

impl KeyPart for Float4 {
    fn append_key(&self, out: &mut Vec<u8>, _: bool) {
        out.extend_from_slice(&enum_order_key(self.value()).to_be_bytes());
    }
}

impl KeyPart for LocalTabletId {
    fn append_key(&self, out: &mut Vec<u8>, last: bool) {
        i64::from(self.0).append_key(out, last);
    }
}

impl KeyPart for Oid {
    fn append_key(&self, out: &mut Vec<u8>, last: bool) {
        i64::from(*self).append_key(out, last);
    }
}

impl KeyPart for str {
    fn append_key(&self, out: &mut Vec<u8>, last: bool) {
        out.extend_from_slice(self.as_bytes());
        if !last {
            out.push(0);
        }
    }
}

macro_rules! key_parts {
    ($out:ident, $last:expr) => { $last.append_key(&mut $out, true) };
    ($out:ident, $head:expr, $($rest:expr),+) => {{
        $head.append_key(&mut $out, false);
        key_parts!($out, $($rest),+);
    }};
}

mod codes;
pub use codes::AggregateFinalModify;
pub(crate) use codes::*;

// The DDL model uses an empty string for an unset flag. Its PostgreSQL
// "char" representation is one zero byte, including during SQL heap scans.
fn encode_flag(flag: &str) -> ImageResult<[u8; 1]> {
    match flag.as_bytes() {
        [] => Ok([0]),
        [byte] if byte.is_ascii() && *byte != 0 => Ok([*byte]),
        _ => Err(InvalidImage),
    }
}

fn decode_flag(bytes: Option<&[u8]>) -> Option<String> {
    match bytes? {
        [0] => Some(String::new()),
        [byte] if byte.is_ascii() => Some(char::from(*byte).to_string()),
        _ => None,
    }
}

#[test]
fn catalog_flags_store_exactly_one_byte() {
    for (flag, byte) in [("", 0), ("a", b'a')] {
        let stored = encode_flag(flag).unwrap();
        assert_eq!(stored, [byte]);
        assert_eq!(decode_flag(Some(&stored)).as_deref(), Some(flag));
    }
    assert!(encode_flag("ab").is_err());
    assert!(encode_flag("\0").is_err());
    assert_eq!(decode_flag(Some(&[])), None);
    assert_eq!(decode_flag(Some(b"ab")), None);
    assert_eq!(decode_flag(None), None);
}

macro_rules! field_codec {
    (encode $row:ident, $value:expr, CHAR) => { $row.push(Some(&encode_flag(&$value)?)) };
    (decode $row:ident, CHAR) => { decode_flag($row.next()?).ok_or(InvalidImage) };
    (encode $row:ident, $value:expr, $ty:ident $(($domain:ident))?) => { $value.write_field(&mut $row) };
    (decode $row:ident, $ty:ident $(($domain:ident))?) => { $row.read::<stored!($ty $(($domain))?)>() };
}

macro_rules! relations {
    ($(table $row:ident $name:ident $oid:literal $shared:literal {
        $key:ident: $key_ty:ident, $($field:ident: $ty:ident $(($domain:ident))?,)+
    }
    $(primary $pk:literal $pkname:ident ($($pkfield:ident),+);)?
    $(index $id:literal $index:ident ($($part:ident),+) $unique:literal $(as $access:ident)?;)*
    )+) => {
        $(
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct $row { pub $key:stored!($key_ty), $(pub $field:stored!($ty $(($domain))?),)+ }
        // A lookup refers to the index declared on its row type.
        impl $row {
            $($(pub(crate) const $access: Oid = Oid($id);)?)*
        }
        impl Record for $row {
            const DEF: Definition = {
                // One named allocation per catalog, even when DEF is inlined
                // into multiple readers, writers and bootstrap paths.
                static COLUMNS: [ColumnSpec; 1 + [$(stringify!($field)),+].len()] = [
                    ColumnSpec::new::<stored!($key_ty)>(stringify!($key), field_type!($key_ty)),
                    $(ColumnSpec::new::<stored!($ty $(($domain))?)>(stringify!($field), field_type!($ty)),)+
                ];
                Definition {
                    oid:Oid($oid), name:stringify!($name), shared:$shared,
                    indexes: &[
                        $(IndexDefinition {
                            oid: Oid($pk), name: stringify!($pkname),
                            keys: &[$(stringify!($pkfield)),+], unique: true, primary: true,
                        },)?
                        $(IndexDefinition {
                            oid: Oid($id), name: stringify!($index),
                            keys: &[$(stringify!($part)),+], unique: $unique, primary: false,
                        },)*
                    ],
                    columns: &COLUMNS,
                }
            };
            type Key = stored!($key_ty);
            fn key(&self) -> Self::Key {self.$key}
            fn heap_bytes(&self) -> usize { 0 $(+ self.$field.heap_bytes())+ }
            fn decode(key: i64, bytes: &[u8]) -> Result<Self> {
                let mut row = RowDecoder::new(bytes)?;
                $(let $field = field_codec!(decode row, $ty $(($domain))?)?;)+
                row.finish()?;
                Ok(Self { $key: key.try_into().map_err(|_| Error::InvalidCatalog)?, $($field,)+ })
            }
        }
        impl RowImage for $row {
            fn indexes(&self) -> Vec<(Oid,Vec<u8>)> {
                vec![$((Oid($id), {
                    let mut bytes = Vec::new();
                    key_parts!(bytes, $(self.$part),+);
                    if !$unique {
                        self.$key.append_key(&mut bytes, true);
                    }
                    bytes
                })),*]
            }
            fn encode(&self, writer: Option<u32>) -> Result<Vec<u8>> {
                let mut row = RowEncoder::new();
                $(field_codec!(encode row, self.$field, $ty $(($domain))?)?;)+
                Ok(row.finish(writer)?)
            }
        }
        )+
        pub(crate) static TABLES: &[Definition] = &[$($row::DEF,)+];
    }
}

pub(crate) fn default_acl_key(owner: Oid, namespace: Oid, kind: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(17);
    key_parts!(bytes, owner, namespace, kind);
    bytes
}

pub(crate) fn relation_name_key(relation: Oid, name: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + name.len());
    key_parts!(bytes, relation, name);
    bytes
}

pub(crate) fn collation_key(name: &str, encoding: i64, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(name.len() + 17);
    key_parts!(bytes, name, encoding, namespace);
    bytes
}

pub(crate) fn qualified(name: &str, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(name.len() + 9);
    key_parts!(bytes, name, namespace);
    bytes
}

fn format_arguments(args: impl Iterator<Item = Oid>) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for oid in args {
        if !result.is_empty() {
            result.push(' ');
        }
        write!(result, "{oid}").expect("writing to a String cannot fail");
    }
    result
}

pub(crate) fn signature_vector(args: &[sql_types::SqlType]) -> String {
    format_arguments(args.iter().map(|arg| arg.oid()))
}

pub(crate) fn argument_vector(args: &[Oid]) -> String {
    format_arguments(args.iter().copied())
}

pub(crate) fn known_argument_vector(args: &[Option<Oid>]) -> Option<String> {
    args.iter().all(Option::is_some).then(|| format_arguments(args.iter().flatten().copied()))
}

pub(crate) fn member_key(family: Oid, input: Oid, number: i64) -> Vec<u8> {
    family_member_key(family, input, input, number)
}

pub(crate) fn family_member_key(family: Oid, left: Oid, right: Oid, number: i64) -> Vec<u8> {
    let mut bytes = Vec::new();
    key_parts!(bytes, family, left, right, number);
    bytes
}

pub(crate) fn method_key(method: Oid, name: &str, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::new();
    key_parts!(bytes, method, name, namespace);
    bytes
}

pub(crate) fn procedure_key(name: &str, args: &str, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::new();
    key_parts!(bytes, name, args, namespace);
    bytes
}

pub(crate) fn operator_key(name: &str, left: Oid, right: Oid, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::new();
    key_parts!(bytes, name, left, right, namespace);
    bytes
}

pub(crate) fn pair(left: Oid, right: i64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(16);
    key_parts!(bytes, left, right);
    bytes
}

relations! {
    table Database pg_database 1262 true {
        oid: OID, datname: NAME, datdba: OID, datistemplate: BOOL, datallowconn: BOOL, datconnlimit: INT4, dattablespace: OID,
        encoding: INT4, datlocprovider: CHAR, datcollate: TEXT, datctype: TEXT,
        datlocale: OptionalText, daticurules: OptionalText, datacl: Acl,
    }
    primary 2672 pg_database_oid_index (oid);
    index 2671 pg_database_datname_index (datname) true as NAME_INDEX;

    table Tablespace pg_tablespace 1213 true {
        oid: OID, spcname: NAME, spcowner: OID, spcacl: Acl, spcoptions: OptionalArray,
    }
    primary 2697 pg_tablespace_oid_index (oid);
    index 2698 pg_tablespace_spcname_index (spcname) true;

    table SharedDescription pg_shdescription 2396 true {
        _key: HiddenInt, objoid: OID, classoid: OID, description: TEXT,
    }
    index 2397 pg_shdescription_o_c_index (objoid, classoid) true;

    table ParameterAcl pg_parameter_acl 6243 true {
        oid: OID, parname: TEXT, paracl: Acl,
    }
    primary 6247 pg_parameter_acl_oid_index (oid);

    table Subscription pg_subscription 6100 true {
        oid: OID, subdbid: OID, subname: NAME, subowner: OID, subenabled: BOOL,
        subbinary: BOOL, substream: CHAR, subtwophasestate: CHAR, subdisableonerr: BOOL,
        subpasswordrequired: BOOL, subrunasowner: BOOL, subfailover: BOOL, subserver: OID,
        subretaindeadtuples: BOOL, submaxretention: INT8, subretentionactive: BOOL,
        subconninfo: OptionalText, subslotname: OptionalName, subsynccommit: TEXT,
        subwalrcvtimeout: TEXT, subpublications: TEXT_ARRAY, suborigin: TEXT, subskiplsn: TEXT,
    }
    primary 6114 pg_subscription_oid_index (oid);

    table Role pg_authid 1260 true {
        oid: OID, rolname: NAME, rolsuper: BOOL, rolinherit: BOOL,
        rolcreaterole: BOOL, rolcreatedb: BOOL, rolcanlogin: BOOL,
        rolreplication: BOOL, rolbypassrls: BOOL, rolconnlimit: INT4,
        rolpassword: OptionalText, rolvaliduntil: OptionalTimestamptz,
    }
    primary 2677 pg_authid_oid_index (oid);
    index 2676 pg_authid_rolname_index (rolname) true;

    table DbRoleSetting pg_db_role_setting 2964 true {
        _key: HiddenInt, setdatabase: OID, setrole: OID, setconfig: TEXT_ARRAY,
    }
    primary 2965 pg_db_role_setting_databaseid_rol_index (setdatabase, setrole);

    table Membership pg_auth_members 1261 true {
        oid: OID, roleid: OID, member: OID, grantor: OID,
        admin_option: BOOL, inherit_option: BOOL, set_option: BOOL,
    }
    primary 6303 pg_auth_members_oid_index (oid);
    index 2694 pg_auth_members_role_member_index (roleid, member, grantor) true;
    index 2695 pg_auth_members_member_role_index (member, roleid, grantor) true;
    index 6302 pg_auth_members_grantor_index (grantor) false;

    table SharedDependency pg_shdepend 1214 true {
        _key: HiddenInt, dbid: OID, classid: OID, objid: OID, objsubid: INT4, refclassid: OID, refobjid: OID,
        deptype: CHAR,
    }

    table Namespace pg_namespace 2615 false {
        oid: OID, nspname: NAME, nspowner: OID, nspacl: Acl,
    }
    primary 2685 pg_namespace_oid_index (oid);
    index 2684 pg_namespace_nspname_index (nspname) true as NAME_INDEX;

    table AccessMethod pg_am 2601 false {
        oid: OID, amname: NAME, amtype: CHAR(AccessMethodKind), amhandler: REGPROC,
    }
    primary 2652 pg_am_oid_index (oid);
    index 2651 pg_am_name_index (amname) true;

    table AccessOperator pg_amop 2602 false {
        oid: OID, amopfamily: OID, amoplefttype: OID, amoprighttype: OID, amopstrategy: INT2,
        amoppurpose: CHAR(OperatorPurpose), amopopr: OID, amopmethod: OID, amopsortfamily: OID,
    }
    primary 2756 pg_amop_oid_index (oid);
    index 2653 pg_amop_fam_strat_index (amopfamily, amoplefttype, amoprighttype, amopstrategy) true;
    index 2654 pg_amop_opr_fam_index (amopopr, amoppurpose, amopfamily) true;

    table AccessProcedure pg_amproc 2603 false {
        oid: OID, amprocfamily: OID, amproclefttype: OID, amprocrighttype: OID,
        amprocnum: INT2, amproc: REGPROC,
    }
    primary 2757 pg_amproc_oid_index (oid);
    index 2655 pg_amproc_fam_proc_index (amprocfamily, amproclefttype, amprocrighttype, amprocnum) true;

    table OperatorFamily pg_opfamily 2753 false {
        oid: OID, opfmethod: OID, opfname: NAME, opfnamespace: OID, opfowner: OID,
    }
    primary 2755 pg_opfamily_oid_index (oid);
    index 2754 pg_opfamily_am_name_nsp_index (opfmethod, opfname, opfnamespace) true;

    table OperatorClass pg_opclass 2616 false {
        oid: OID, opcmethod: OID, opcname: NAME, opcnamespace: OID, opcowner: OID,
        opcfamily: OID, opcintype: OID, opcdefault: BOOL, opckeytype: OID,
    }
    primary 2687 pg_opclass_oid_index (oid);
    index 2686 pg_opclass_am_name_nsp_index (opcmethod, opcname, opcnamespace) true;

    table Collation pg_collation 3456 false {
        oid: OID, collname: NAME, collnamespace: OID, collowner: OID,
        collprovider: CHAR, collencoding: INT4, collisdeterministic: BOOL,
        collcollate: OptionalText, collctype: OptionalText, colllocale: OptionalText, collicurules: OptionalText,
    }
    primary 3085 pg_collation_oid_index (oid);
    index 3164 pg_collation_name_enc_nsp_index (collname, collencoding, collnamespace) true as NAME_INDEX;

    table DefaultAcl pg_default_acl 826 false {
        oid: OID, defaclrole: OID, defaclnamespace: OID, defaclobjtype: CHAR, defaclacl: Acl,
    }
    primary 828 pg_default_acl_oid_index (oid);
    index 827 pg_default_acl_role_nsp_obj_index (defaclrole, defaclnamespace, defaclobjtype) true;

    table ForeignServer pg_foreign_server 1417 false {
        oid: OID, srvname: NAME, srvowner: OID, srvfdw: OID, srvtype: OptionalText,
        srvversion: OptionalText, srvacl: Acl, srvoptions: OptionalArray,
    }
    primary 113 pg_foreign_server_oid_index (oid);
    index 549 pg_foreign_server_name_index (srvname) true;

    table ForeignTable pg_foreign_table 3118 false {
        ftrelid: OID, ftserver: OID, ftoptions: OptionalArray,
    }
    primary 3119 pg_foreign_table_relid_index (ftrelid);

    table UserMapping pg_user_mapping 1418 false {
        oid: OID, umuser: OID, umserver: OID, umoptions: OptionalArray,
    }
    primary 174 pg_user_mapping_oid_index (oid);

    table ForeignDataWrapper pg_foreign_data_wrapper 2328 false {
        oid: OID, fdwname: NAME, fdwowner: OID, fdwhandler: OID, fdwvalidator: OID,
        fdwacl: Acl, fdwoptions: OptionalArray,
    }
    primary 112 pg_foreign_data_wrapper_oid_index (oid);
    index 548 pg_foreign_data_wrapper_name_index (fdwname) true;

    table Language pg_language 2612 false {
        oid: OID, lanname: NAME, lanowner: OID, lanispl: BOOL, lanpltrusted: BOOL,
        lanplcallfoid: OID, laninline: OID, lanvalidator: OID, lanacl: Acl,
    }
    primary 2682 pg_language_oid_index (oid);
    index 2681 pg_language_name_index (lanname) true;

    table EventTrigger pg_event_trigger 3466 false {
        oid: OID, evtname: NAME, evtevent: NAME, evtowner: OID, evtfoid: OID,
        evtenabled: CHAR, evttags: OptionalArray,
    }
    primary 3468 pg_event_trigger_oid_index (oid);

    table LargeObjectMetadata pg_largeobject_metadata 2995 false {
        oid: OID, lomowner: OID, lomacl: Acl, _dependency: HiddenInt,
    }
    primary 2996 pg_largeobject_metadata_oid_index (oid);

    table LargeObject pg_largeobject 2613 false {
        _key: HiddenInt, loid: OID, pageno: INT4, data: BYTEA,
    }
    primary 2683 pg_largeobject_loid_pn_index (loid, pageno);

    table Policy pg_policy 3256 false {
        oid: OID, polname: NAME, polrelid: OID, polcmd: CHAR, polpermissive: BOOL,
        polroles: OID_ARRAY, polqual: PG_NODE_TREE, polwithcheck: PG_NODE_TREE,
    }
    primary 3257 pg_policy_oid_index (oid);
    index 3258 pg_policy_polrelid_polname_index (polrelid, polname) true;

    table Statistic pg_statistic 2619 false {
        _key: HiddenInt, starelid: OID, staattnum: INT2, stainherit: BOOL,
        stanullfrac: FLOAT4, stawidth: INT4, stadistinct: FLOAT4,
        stakind1: INT2, stakind2: INT2, stakind3: INT2, stakind4: INT2, stakind5: INT2,
        staop1: OID, staop2: OID, staop3: OID, staop4: OID, staop5: OID,
        stacoll1: OID, stacoll2: OID, stacoll3: OID, stacoll4: OID, stacoll5: OID,
        stanumbers1: OptionalFloat4Array, stanumbers2: OptionalFloat4Array, stanumbers3: OptionalFloat4Array, stanumbers4: OptionalFloat4Array, stanumbers5: OptionalFloat4Array,
        stavalues1: OptionalAnyArray, stavalues2: OptionalAnyArray, stavalues3: OptionalAnyArray, stavalues4: OptionalAnyArray, stavalues5: OptionalAnyArray,
    }
    primary 2696 pg_statistic_relid_att_inh_index (starelid, staattnum, stainherit);

    table Statistics pg_statistic_ext 3381 false {
        oid: OID, stxrelid: OID, stxname: NAME, stxnamespace: OID,
        stxowner: OID, stxkeys: INT2_VECTOR, stxstattarget: OptionalInt2, stxkind: CHAR_ARRAY, stxexprs: OptionalNode,
    }
    primary 3380 pg_statistic_ext_oid_index (oid);
    index 3379 pg_statistic_ext_relid_index (stxrelid) false;
    index 3997 pg_statistic_ext_name_index (stxname, stxnamespace) true;

    table StatisticsData pg_statistic_ext_data 3429 false {
        _key: HiddenInt, stxoid: OID, stxdinherit: BOOL, stxdndistinct: OptionalText,
        stxddependencies: OptionalText, stxdmcv: OptionalBytes, stxdexpr: OptionalArray,
    }
    index 3433 pg_statistic_ext_data_stxoid_inh_index (stxoid, stxdinherit) true;

    table Publication pg_publication 6104 false {
        oid: OID, pubname: NAME, pubowner: OID, puballtables: BOOL, puballsequences: BOOL,
        pubinsert: BOOL, pubupdate: BOOL, pubdelete: BOOL, pubtruncate: BOOL,
        pubviaroot: BOOL, pubgencols: CHAR,
    }
    primary 6110 pg_publication_oid_index (oid);
    index 6111 pg_publication_pubname_index (pubname) true;

    table PublicationNamespace pg_publication_namespace 6237 false {
        oid: OID, pnpubid: OID, pnnspid: OID,
    }
    primary 6238 pg_publication_namespace_oid_index (oid);
    index 6239 pg_publication_namespace_pnnspid_pnpubid_index (pnnspid, pnpubid) true;

    table PublicationRelation pg_publication_rel 6106 false {
        oid: OID, prpubid: OID, prrelid: OID, prqual: OptionalNode, prattrs: OptionalInt2Vector, prexcept: BOOL,
    }
    primary 6112 pg_publication_rel_oid_index (oid);
    index 6113 pg_publication_rel_prrelid_prpubid_index (prrelid, prpubid) true;
    index 6116 pg_publication_rel_prpubid_index (prpubid) false;

    table Extension pg_extension 3079 false {
        oid: OID, extname: NAME, extowner: OID, extnamespace: OID, extrelocatable: BOOL,
        extversion: TEXT,
    }
    primary 3080 pg_extension_oid_index (oid);
    index 3081 pg_extension_name_index (extname) true as NAME_INDEX;

    table Description pg_description 2609 false {
        _key: HiddenInt, objoid: OID, classoid: OID, objsubid: INT4, description: TEXT,
    }
    index 2675 pg_description_o_c_o_index (objoid, classoid, objsubid) true;

    table Class pg_class 1259 false {
        oid: OID, relname: NAME, relnamespace: OID, reltype: OID, relowner: OID,
        relfilenode: Filenode, relkind: CHAR, relnatts: INT2, relhasindex: BOOL,
        relisshared: BOOL, relpersistence: CHAR, relispartition: BOOL, relhassubclass: BOOL, relhasrules: BOOL,
        relam: OID, reltuples: FLOAT4, relchecks: INT2, relhastriggers: BOOL, relrowsecurity: BOOL,
        relforcerowsecurity: BOOL, reltablespace: OID, reloftype: OID, reltoastrelid: OID,
        relreplident: CHAR, relpartbound: OptionalNode, reloptions: OptionalArray, relacl: Acl, relispopulated: BOOL,
        _revision: HiddenInt,
        _generation: HiddenInt,
        _ranges: HiddenBytes,
    }
    primary 2662 pg_class_oid_index (oid);
    index 2663 pg_class_relname_nsp_index (relname, relnamespace) true as NAME_INDEX;
    index 3455 pg_class_tblspc_relfilenode_index (reltablespace, relfilenode) false;

    table Attribute pg_attribute 1249 false {
        _key: HiddenInt, attrelid: OID, attname: NAME, atttypid: OID, attnum: INT2,
        attnotnull: BOOL, atthasdef: BOOL, attisdropped: BOOL, attislocal: BOOL, attinhcount: INT2, atttypmod: INT4, attcollation: OID, attidentity: CHAR, attgenerated: CHAR,
        attlen: INT2, attstorage: CHAR, attcompression: CHAR, attstattarget: OptionalInt2, attacl: Acl, attoptions: OptionalArray, attfdwoptions: OptionalArray,
        atthasmissing: BOOL, attmissingval: OptionalAnyArray,
        _id: HiddenInt, _kind: HiddenInt, _key_position: HiddenInt, _added: HiddenInt,
        _dropped: HiddenInt, _size: HiddenInt, _precision: HiddenInt, _scale: HiddenInt,
        _missing: HiddenBytes, _has_missing: HiddenInt, _virtual: HiddenInt,
    }
    primary 2659 pg_attribute_relid_attnum_index (attrelid, attnum);
    index 2658 pg_attribute_relid_attnam_index (attrelid, attname) true;

    table TypeDefinition pg_type 1247 false {
        oid: OID, typname: NAME, typnamespace: OID, typtype: CHAR, typrelid: OID,
        typlen: INT2, typcollation: OID, typcategory: CHAR, typispreferred: BOOL,
        typisdefined: BOOL, typinput: REGPROC, typoutput: REGPROC,
        typmodin: REGPROC, typmodout: REGPROC, typalign: CHAR,
        typelem: OID, typarray: OID, typnotnull: BOOL, typbasetype: OID, typtypmod: INT4,
        typowner: OID, typdefault: OptionalText, typdefaultbin: OptionalNode, typacl: Acl,
    }
    primary 2703 pg_type_oid_index (oid);
    index 2704 pg_type_typname_nsp_index (typname, typnamespace) true as NAME_INDEX;

    table RangeDefinition pg_range 3541 false {
        rngtypid: OID, rngsubtype: OID, rngmultitypid: OID, rngcollation: OID, rngsubopc: OID,
        rngconstruct2: REGPROC, rngconstruct3: REGPROC,
        rngmltconstruct0: REGPROC, rngmltconstruct1: REGPROC, rngmltconstruct2: REGPROC,
        rngcanonical: REGPROC, rngsubdiff: REGPROC,
    }
    primary 3542 pg_range_rngtypid_index (rngtypid);
    index 2228 pg_range_rngmultitypid_index (rngmultitypid) true;

    table EnumMember pg_enum 3501 false {
        oid: OID, enumtypid: OID, enumsortorder: FLOAT4, enumlabel: NAME,
        _created: HiddenInt,
    }
    primary 3502 pg_enum_oid_index (oid);
    index 3503 pg_enum_typid_label_index (enumtypid, enumlabel) true;
    index 3534 pg_enum_typid_sortorder_index (enumtypid, enumsortorder) true as ORDER_INDEX;

    table IndexEntry pg_index 2610 false {
        indexrelid: OID, indrelid: OID, indisunique: BOOL, indisprimary: BOOL, indisexclusion: BOOL,
        indisvalid: BOOL, indisclustered: BOOL, indisreplident: BOOL, indisready: BOOL, indislive: BOOL, indkey: INT2_VECTOR,
        indnatts: INT2, indnkeyatts: INT2, indimmediate: BOOL, indnullsnotdistinct: BOOL,
        indcollation: OID_VECTOR, indclass: OID_VECTOR, indoption: INT2_VECTOR, indpred: OptionalNode, indexprs: OptionalNode, _column: HiddenInt,
    }
    primary 2679 pg_index_indexrelid_index (indexrelid);
    index 2678 pg_index_indrelid_index (indrelid) false as RELATION_INDEX;

    table Constraint pg_constraint 2606 false {
        oid: OID, conname: NAME, connamespace: OID, contype: CHAR, conrelid: OID,
        conindid: OID, condeferrable: BOOL, condeferred: BOOL, conperiod: BOOL,
        conenforced: BOOL, convalidated: BOOL, conparentid: OID, confrelid: OID,
        confkey: OptionalInt2Array, confupdtype: CHAR, confdeltype: CHAR, confmatchtype: CHAR, confdelsetcols: OptionalInt2Array,
        conkey: INT2_ARRAY, conexclop: OptionalOidArray, connoinherit: BOOL, conislocal: BOOL, coninhcount: INT2,
        conbin: OptionalNode, contypid: OID,
    }
    primary 2667 pg_constraint_oid_index (oid);
    index 2664 pg_constraint_conname_nsp_index (conname, connamespace) false;
    index 2665 pg_constraint_conrelid_contypid_conname_index (conrelid) false as RELATION_INDEX;
    index 2666 pg_constraint_contypid_index (contypid) false;
    index 5003 pg_constraint_confrelid_index (confrelid) false;

    table Sequence pg_sequence 2224 false {
        seqrelid: OID, seqtypid: OID, seqstart: INT8, seqincrement: INT8, seqmax: INT8,
        seqmin: INT8, seqcache: INT8, seqcycle: BOOL, _first: HiddenInt, _reset_called: HiddenInt,
    }
    primary 5002 pg_sequence_seqrelid_index (seqrelid);

    table DefaultExpr pg_attrdef 2604 false {
        oid: OID, adrelid: OID, adnum: INT2, adbin: PG_NODE_TREE,
    }
    primary 2657 pg_attrdef_oid_index (oid);
    index 2656 pg_attrdef_adrelid_adnum_index (adrelid, adnum) true as ATTRIBUTE_INDEX;

    table Partitioned pg_partitioned_table 3350 false {
        partrelid: OID, partstrat: CHAR, partnatts: INT2, partdefid: OID, partattrs: INT2_VECTOR,
        partclass: OID_VECTOR, partcollation: OID_VECTOR, partexprs: OptionalNode,
    }
    primary 3351 pg_partitioned_table_partrelid_index (partrelid);

    table Inheritance pg_inherits 2611 false {
        _key: HiddenInt, inhrelid: OID, inhparent: OID, inhseqno: INT4, inhdetachpending: BOOL,
    }
    primary 2680 pg_inherits_relid_seqno_index (inhrelid, inhseqno);
    index 2187 pg_inherits_parent_index (inhparent) false;

    table Trigger pg_trigger 2620 false {
        oid: OID, tgrelid: OID, tgparentid: OID, tgname: NAME, tgfoid: OID, tgtype: INT2,
        tgenabled: CHAR, tgisinternal: BOOL, tgconstrrelid: OID, tgconstrindid: OID,
        tgconstraint: OID, tgdeferrable: BOOL, tginitdeferred: BOOL, tgnargs: INT2,
        tgattr: INT2_VECTOR, tgargs: BYTEA, tgqual: OptionalNode, tgoldtable: OptionalName,
        tgnewtable: OptionalName,
    }
    primary 2702 pg_trigger_oid_index (oid);
    index 2699 pg_trigger_tgconstraint_index (tgconstraint) false;
    index 2701 pg_trigger_tgrelid_tgname_index (tgrelid, tgname) true;

    table Rewrite pg_rewrite 2618 false {
        oid: OID, rulename: NAME, ev_class: OID, ev_type: CHAR, ev_enabled: CHAR,
        is_instead: BOOL, ev_qual: PG_NODE_TREE, ev_action: PG_NODE_TREE,
    }
    primary 2692 pg_rewrite_oid_index (oid);
    index 2693 pg_rewrite_rel_rulename_index (ev_class, rulename) true as RELATION_NAME_INDEX;

    table Dependency pg_depend 2608 false {
        _key: HiddenInt, classid: OID, objid: OID, objsubid: INT4, refclassid: OID,
        refobjid: OID, refobjsubid: INT4, deptype: CHAR,
    }
    index 2674 pg_depend_reference_index (refclassid, refobjid, refobjsubid) false as REFERENCE_INDEX;
    index 2673 pg_depend_depender_index (classid, objid, objsubid) false as DEPENDER_INDEX;

    table Proc pg_proc 1255 false {
        oid: OID, proname: NAME, pronamespace: OID, prorettype: OID, pronargs: INT2,
        proargtypes: OID_VECTOR, provariadic: OID, proisstrict: BOOL, proretset: BOOL, provolatile: CHAR(Volatility), prokind: CHAR(ProcedureKind),
        proowner: OID, proparallel: CHAR, prosecdef: BOOL, proleakproof: BOOL, proacl: Acl,
        prolang: OID, prosrc: TEXT, probin: OptionalText, proallargtypes: OptionalOidArray, proargmodes: OptionalCharArray,
        proargnames: OptionalArray, pronargdefaults: INT2,
        proargdefaults: OptionalNode, prosqlbody: OptionalNode, proconfig: OptionalArray, prosupport: REGPROC, _body: HiddenBytes,
    }
    primary 2690 pg_proc_oid_index (oid);
    index 2691 pg_proc_proname_args_nsp_index (proname, proargtypes, pronamespace) true as SIGNATURE_INDEX;

    table Aggregate pg_aggregate 2600 false {
        aggfnoid: REGPROC, aggkind: CHAR(AggregateKind), aggnumdirectargs: INT2,
        aggtransfn: REGPROC, aggfinalfn: REGPROC, aggcombinefn: REGPROC,
        aggserialfn: REGPROC, aggdeserialfn: REGPROC, aggmtransfn: REGPROC,
        aggminvtransfn: REGPROC, aggmfinalfn: REGPROC, aggfinalextra: BOOL,
        aggmfinalextra: BOOL, aggfinalmodify: CHAR(AggregateFinalModify), aggmfinalmodify: CHAR(AggregateFinalModify),
        aggsortop: OID, aggtranstype: OID, aggtransspace: INT4,
        aggmtranstype: OID, aggmtransspace: INT4, agginitval: OptionalText,
        aggminitval: OptionalText,
    }
    primary 2650 pg_aggregate_fnoid_index (aggfnoid);

    table Cast pg_cast 2605 false {
        oid: OID, castsource: OID, casttarget: OID, castfunc: OID,
        castcontext: CHAR(Coercion), castmethod: CHAR(CastMethod),
    }
    primary 2660 pg_cast_oid_index (oid);
    index 2661 pg_cast_source_target_index (castsource, casttarget) true as SOURCE_TARGET_INDEX;

    table Conversion pg_conversion 2607 false {
        oid: OID, conname: NAME, connamespace: OID, conowner: OID, conforencoding: INT4,
        contoencoding: INT4, conproc: REGPROC, condefault: BOOL,
    }
    primary 2670 pg_conversion_oid_index (oid);
    index 2669 pg_conversion_name_nsp_index (conname, connamespace) true;
    index 2668 pg_conversion_default_index (connamespace, conforencoding, contoencoding, oid) true;

    table TextParser pg_ts_parser 3601 false {
        oid: OID, prsname: NAME, prsnamespace: OID, prsstart: REGPROC, prstoken: REGPROC,
        prsend: REGPROC, prsheadline: REGPROC, prslextype: REGPROC,
    }
    primary 3607 pg_ts_parser_oid_index (oid);
    index 3606 pg_ts_parser_prsname_index (prsname, prsnamespace) true;

    table TextConfig pg_ts_config 3602 false {
        oid: OID, cfgname: NAME, cfgnamespace: OID, cfgowner: OID, cfgparser: OID,
    }
    primary 3712 pg_ts_config_oid_index (oid);
    index 3608 pg_ts_config_cfgname_index (cfgname, cfgnamespace) true;

    table TextTemplate pg_ts_template 3764 false {
        oid: OID, tmplname: NAME, tmplnamespace: OID, tmplinit: REGPROC, tmpllexize: REGPROC,
    }
    primary 3767 pg_ts_template_oid_index (oid);
    index 3766 pg_ts_template_tmplname_index (tmplname, tmplnamespace) true;

    table TextDictionary pg_ts_dict 3600 false {
        oid: OID, dictname: NAME, dictnamespace: OID, dictowner: OID, dicttemplate: OID,
        dictinitoption: OptionalText,
    }
    primary 3605 pg_ts_dict_oid_index (oid);
    index 3604 pg_ts_dict_dictname_index (dictname, dictnamespace) true;

    table Operator pg_operator 2617 false {
        oid: OID, oprname: NAME, oprnamespace: OID, oprowner: OID, oprleft: OID, oprright: OID,
        oprresult: OID, oprcode: REGPROC, oprkind: CHAR, oprrest: REGPROC, oprcom: OID, oprnegate: OID, oprcanmerge: BOOL,
    }
    primary 2688 pg_operator_oid_index (oid);
    index 2689 pg_operator_oprname_l_r_n_index (oprname, oprleft, oprright, oprnamespace) true as SIGNATURE_INDEX;

}

#[test]
fn fixed_relations_have_distinct_ids_and_valid_index_keys() {
    let mut ids = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for d in TABLES {
        assert!((2..super::FIRST).contains(&d.oid.0) && ids.insert(d.oid) && names.insert(d.name));
        let schema = d.schema();
        let mut columns = std::collections::HashSet::new();
        for column in &schema.columns {
            let def = &column.definition;
            assert!(columns.insert(def.storage.id));
            assert_eq!(def.visible, !def.name.starts_with(b"_"));
            assert_eq!(def.visible, def.sql_type.is_some());
        }
        for index in d.indexes {
            assert!((2..super::FIRST).contains(&index.oid.0));
            assert!(ids.insert(index.oid) && names.insert(index.name));
            assert!(!index.keys.is_empty());
            for key in index.keys {
                assert!(schema.columns.iter().any(|c| {
                    c.definition.name == key.as_bytes() && c.definition.sql_type.is_some()
                }));
            }
        }
    }
}

impl Inheritance {
    pub(crate) fn key(child: Oid, position: u16) -> i64 {
        (i64::from(child) << 16) | i64::from(position)
    }

    pub(crate) fn link(child: Oid, parent: Oid, position: u16) -> Self {
        Self {
            _key: Self::key(child, position),
            inhrelid: child,
            inhparent: parent,
            inhseqno: position.into(),
            inhdetachpending: 0,
        }
    }
}

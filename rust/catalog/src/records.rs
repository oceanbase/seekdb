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
use storage_row::{Encoder, Fields, Layout};

use sql_types::postgres::Builtin;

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
    pub schema: fn() -> VersionedColumns,
    pub validate: fn(super::Reader<'_>) -> Result<()>,
}

impl Definition {
    pub fn includes(&self, oid: Oid) -> bool {
        self.oid == oid || self.indexes.iter().any(|i| i.oid == oid)
    }
}

pub(crate) trait Record: Clone + Send + Sync + 'static {
    const DEF: Definition;
    type Key: Copy + Eq + Into<i64> + TryFrom<i64>;
    fn key(&self) -> Self::Key;
    fn heap_bytes(&self) -> usize;
    fn encode(&self) -> Result<Vec<u8>>;
    fn decode(key: i64, bytes: &[u8]) -> Result<Self>;
    fn indexes(&self) -> Vec<(Oid, Vec<u8>)>;
}

trait Field: Sized {
    const KIND: ColumnKind;
    const NULLABLE: bool = false;
    fn heap_bytes(&self) -> usize;
    fn field_bytes(&self) -> Option<Vec<u8>>;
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
    const KIND: ColumnKind = ColumnKind::Float32;
    fn heap_bytes(&self) -> usize {
        0
    }
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(self.0.to_le_bytes().to_vec())
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(Self(u32::from_le_bytes(bytes?.try_into().ok()?)))
    }
}

impl Field for i64 {
    fn heap_bytes(&self) -> usize {
        0
    }
    const KIND: ColumnKind = ColumnKind::Signed(IntegerWidth::Bits64);
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(self.to_le_bytes().to_vec())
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
    fn field_bytes(&self) -> Option<Vec<u8>> {
        i64::from(*self).field_bytes()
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
    fn field_bytes(&self) -> Option<Vec<u8>> {
        i64::from(self.0).field_bytes()
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(Self(i64::parse(bytes)?.try_into().ok()?))
    }
}

impl Field for String {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
    const KIND: ColumnKind = ColumnKind::Utf8mb4;
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(self.as_bytes().to_vec())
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
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(self.clone())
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

    fn field_bytes(&self) -> Option<Vec<u8>> {
        self.as_ref().and_then(Field::field_bytes)
    }

    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        match bytes {
            None => Some(None),
            Some(_) => T::parse(bytes).map(Some),
        }
    }
}

fn column<T: Field>(name: &str, slot: usize, logical: Option<Builtin>) -> ColumnDefinition {
    let kind = T::KIND;
    let mut c = ColumnDefinition::for_create(
        slot as i64 + 16,
        name.as_bytes().to_vec(),
        kind,
        if matches!(kind, ColumnKind::Signed(_)) {
            8
        } else {
            65535
        },
        i64::from(slot == 0),
        T::NULLABLE,
    );
    c.logical_type = logical.map(Builtin::type_ref);
    c.visible = logical.is_some();
    c
}

// Field order fixes the physical column IDs. Underscore fields participate in
// storage and recovery, but never in name resolution or star expansion.
macro_rules! field_type {
    (OptionalInt2) => { Some(Builtin::Int2) };
    (OptionalName) => { Some(Builtin::Name) };
    (OptionalText) => { Some(Builtin::Text) };
    (OptionalOidArray) => { Some(Builtin::OidArray) };
    (OptionalInt2Array) => { Some(Builtin::Int2Array) };
    (OptionalInt2Vector) => { Some(Builtin::Int2Vector) };
    (OptionalArray) => { Some(Builtin::TextArray) };
    (Acl) => { Some(Builtin::AclArray) };
    (OptionalNode) => { Some(Builtin::PgNodeTree) };
    (Filenode) => {
        Some(Builtin::Oid)
    };
    (HiddenInt) => {
        None
    };
    (HiddenBytes) => {
        None
    };
    ($ty:ident) => {
        Some(Builtin::$ty)
    };
}

macro_rules! stored {
    (OptionalInt2) => { Option<i64> };
    (OptionalName) => { Option<String> };
    (OptionalText) => { Option<String> };
    (OptionalOidArray) => { Option<String> };
    (OptionalInt2Array) => { Option<String> };
    (OptionalInt2Vector) => { Option<String> };
    (OptionalArray) => { Option<String> };
    (Acl) => { Option<String> };
    (OptionalNode) => { Option<String> };
    (Text) => { String };
    (Filenode) => { LocalTabletId };
    (Oid) => { Oid };
    (Regproc) => { Oid };
    (Float4) => { Float4 };
    (Name) => { String };
    (TextArray) => { String };
    (CharArray) => { String };
    (OidArray) => { String };
    (PgNodeTree) => { String };
    (Char) => { String };
    (Int2Vector) => { String };
    (Int2Array) => { String };
    (OidVector) => { String };
    (Bytea) => { Vec<u8> };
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

impl KeyPart for Float4 {
    fn append_key(&self, out: &mut Vec<u8>, last: bool) {
        // Like signed integers, use a sortable representation for numeric keys.
        let key = if self.0 >> 31 == 0 { self.0 ^ (1 << 31) } else { !self.0 };
        i64::from(key).append_key(out, last);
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

macro_rules! relations {
    ($(table $row:ident $name:ident $oid:literal $shared:literal {
        $key:ident: $key_ty:ident, $($field:ident: $ty:ident,)+
    }
    $(primary $pk:literal $pkname:ident ($($pkfield:ident),+);)?
    $(index $id:literal $index:ident ($($part:ident),+) $unique:literal;)*
    )+) => {
        $(
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(crate) struct $row { pub $key:stored!($key_ty), $(pub $field:stored!($ty),)+ }
        impl Record for $row {
            const DEF: Definition = Definition {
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
                validate: super::storage::validate_records::<$row>,
                schema: || {
                    let mut columns = vec![column::<i64>(stringify!($key), 0, field_type!($key_ty))];
                    $(columns.push(column::<stored!($ty)>(stringify!($field), columns.len(), field_type!($ty)));)+
                    VersionedColumns::initial(columns)
                }
            };
            type Key = stored!($key_ty);
            fn key(&self) -> Self::Key {self.$key}
            fn heap_bytes(&self) -> usize { 0 $(+ self.$field.heap_bytes())+ }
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
            fn encode(&self) -> Result<Vec<u8>> {
                let mut encoder = Encoder::with_capacity(128);
                let mut id = 16;
                $(id += 1;
                encoder.push(id, self.$field.field_bytes().as_deref()).ok_or(Error::InvalidCatalog)?;)+
                encoder.finish_image(0).ok_or(Error::InvalidCatalog)
            }
            fn decode(key:i64,bytes:&[u8]) -> Result<Self> {
                let bad = || Error::InvalidCatalog;
                let mut fields = Fields::new(bytes).ok_or_else(bad)?;
                let mut id = 16;
                $(id += 1;
                let (actual,raw) = fields.next_value().flatten().ok_or_else(bad)?;
                if id != actual {return Err(bad());}
                let $field = <stored!($ty)>::parse(raw).ok_or_else(bad)?;)+
                if fields.next_value().flatten() != Some((Layout::GENERATION, Some(&[0;4][..]))) || fields.next() != Some(None) {
                    return Err(bad());
                }
                Ok(Self { $key:key.try_into().map_err(|_|bad())?, $($field,)+ })
            }
        }
        )+
        pub(crate) const TABLES: &[Definition] = &[$($row::DEF,)+];
    }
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

pub(crate) fn signature_vector(args: &[sql_types::postgres::TypeRef]) -> String {
    args.iter().map(|arg| arg.oid.to_string()).collect::<Vec<_>>().join(" ")
}

pub(crate) fn argument_vector(args: &[sql_types::postgres::Builtin]) -> String {
    args.iter()
        .map(|arg| arg.oid().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn member_key(family: Oid, input: Oid, number: i64) -> Vec<u8> {
    let mut bytes = Vec::new();
    key_parts!(bytes, family, input, input, number);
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
        oid: Oid, datname: Name, datdba: Oid, datallowconn: Bool, dattablespace: Oid,
        encoding: Int4, datlocprovider: Char, datcollate: Text, datctype: Text,
        datlocale: OptionalText, daticurules: OptionalText, datacl: Acl,
    }
    primary 2672 pg_database_oid_index (oid);
    index 2671 pg_database_datname_index (datname) true;

    table Tablespace pg_tablespace 1213 true {
        oid: Oid, spcname: Name, spcowner: Oid, spcacl: Acl, spcoptions: OptionalArray,
    }
    primary 2697 pg_tablespace_oid_index (oid);
    index 2698 pg_tablespace_spcname_index (spcname) true;

    table SharedDescription pg_shdescription 2396 true {
        _key: HiddenInt, objoid: Oid, classoid: Oid, description: Text,
    }
    index 2397 pg_shdescription_o_c_index (objoid, classoid) true;

    table ParameterAcl pg_parameter_acl 6243 true {
        oid: Oid, parname: Text, paracl: Acl,
    }
    primary 6247 pg_parameter_acl_oid_index (oid);

    table Subscription pg_subscription 6100 true {
        oid: Oid, subdbid: Oid, subname: Name, subowner: Oid, subenabled: Bool,
        subbinary: Bool, substream: Char, subtwophasestate: Char, subdisableonerr: Bool,
        subpasswordrequired: Bool, subrunasowner: Bool, subfailover: Bool, subserver: Oid,
        subretaindeadtuples: Bool, submaxretention: Int8, subretentionactive: Bool,
        subconninfo: OptionalText, subslotname: OptionalName, subsynccommit: Text,
        subwalrcvtimeout: Text, subpublications: TextArray, suborigin: Text, subskiplsn: Text,
    }
    primary 6114 pg_subscription_oid_index (oid);

    table Role pg_authid 1260 true {
        oid: Oid, rolname: Name, rolsuper: Bool, rolcanlogin: Bool,
    }
    primary 2677 pg_authid_oid_index (oid);
    index 2676 pg_authid_rolname_index (rolname) true;

    table DbRoleSetting pg_db_role_setting 2964 true {
        _key: HiddenInt, setdatabase: Oid, setrole: Oid, setconfig: TextArray,
    }
    primary 2965 pg_db_role_setting_databaseid_rol_index (setdatabase, setrole);

    table Membership pg_auth_members 1261 true {
        oid: Oid, roleid: Oid, member: Oid, grantor: Oid,
        admin_option: Bool, inherit_option: Bool, set_option: Bool,
    }
    primary 6303 pg_auth_members_oid_index (oid);

    table SharedDependency pg_shdepend 1214 true {
        _key: HiddenInt, dbid: Oid, classid: Oid, objid: Oid, refclassid: Oid, refobjid: Oid,
        deptype: Char,
    }

    table Namespace pg_namespace 2615 false {
        oid: Oid, nspname: Name, nspowner: Oid, nspacl: Acl,
    }
    primary 2685 pg_namespace_oid_index (oid);
    index 2684 pg_namespace_nspname_index (nspname) true;

    table AccessMethod pg_am 2601 false {
        oid: Oid, amname: Name, amtype: Char, amhandler: Regproc,
    }
    primary 2652 pg_am_oid_index (oid);
    index 2651 pg_am_name_index (amname) true;

    table AccessOperator pg_amop 2602 false {
        oid: Oid, amopfamily: Oid, amoplefttype: Oid, amoprighttype: Oid, amopstrategy: Int2,
        amoppurpose: Char, amopopr: Oid, amopmethod: Oid, amopsortfamily: Oid,
    }
    primary 2756 pg_amop_oid_index (oid);
    index 2653 pg_amop_fam_strat_index (amopfamily, amoplefttype, amoprighttype, amopstrategy) true;
    index 2654 pg_amop_opr_fam_index (amopopr, amoppurpose, amopfamily) true;

    table AccessProcedure pg_amproc 2603 false {
        oid: Oid, amprocfamily: Oid, amproclefttype: Oid, amprocrighttype: Oid,
        amprocnum: Int2, amproc: Regproc,
    }
    primary 2757 pg_amproc_oid_index (oid);
    index 2655 pg_amproc_fam_proc_index (amprocfamily, amproclefttype, amprocrighttype, amprocnum) true;

    table OperatorFamily pg_opfamily 2753 false {
        oid: Oid, opfmethod: Oid, opfname: Name, opfnamespace: Oid, opfowner: Oid,
    }
    primary 2755 pg_opfamily_oid_index (oid);
    index 2754 pg_opfamily_am_name_nsp_index (opfmethod, opfname, opfnamespace) true;

    table OperatorClass pg_opclass 2616 false {
        oid: Oid, opcmethod: Oid, opcname: Name, opcnamespace: Oid, opcowner: Oid,
        opcfamily: Oid, opcintype: Oid, opcdefault: Bool, opckeytype: Oid,
    }
    primary 2687 pg_opclass_oid_index (oid);
    index 2686 pg_opclass_am_name_nsp_index (opcmethod, opcname, opcnamespace) true;

    table Collation pg_collation 3456 false {
        oid: Oid, collname: Name, collnamespace: Oid, collowner: Oid,
        collprovider: Char, collencoding: Int4, collisdeterministic: Bool,
        collcollate: OptionalText, collctype: OptionalText, colllocale: OptionalText, collicurules: OptionalText,
    }
    primary 3085 pg_collation_oid_index (oid);
    index 3164 pg_collation_name_enc_nsp_index (collname, collencoding, collnamespace) true;

    table DefaultAcl pg_default_acl 826 false {
        oid: Oid, defaclrole: Oid, defaclnamespace: Oid, defaclobjtype: Char, defaclacl: Acl,
    }
    primary 828 pg_default_acl_oid_index (oid);

    table ForeignServer pg_foreign_server 1417 false {
        oid: Oid, srvname: Name, srvowner: Oid, srvfdw: Oid, srvtype: OptionalText,
        srvversion: OptionalText, srvacl: Acl, srvoptions: OptionalArray,
    }
    primary 113 pg_foreign_server_oid_index (oid);

    table ForeignTable pg_foreign_table 3118 false {
        ftrelid: Oid, ftserver: Oid, ftoptions: OptionalArray,
    }
    primary 3119 pg_foreign_table_relid_index (ftrelid);

    table UserMapping pg_user_mapping 1418 false {
        oid: Oid, umuser: Oid, umserver: Oid, umoptions: OptionalArray,
    }
    primary 174 pg_user_mapping_oid_index (oid);

    table ForeignDataWrapper pg_foreign_data_wrapper 2328 false {
        oid: Oid, fdwname: Name, fdwowner: Oid, fdwhandler: Oid, fdwvalidator: Oid,
        fdwacl: Acl, fdwoptions: OptionalArray,
    }
    primary 112 pg_foreign_data_wrapper_oid_index (oid);

    table Language pg_language 2612 false {
        oid: Oid, lanname: Name, lanowner: Oid, lanispl: Bool, lanpltrusted: Bool,
        lanplcallfoid: Oid, laninline: Oid, lanvalidator: Oid, lanacl: Acl,
    }
    primary 2682 pg_language_oid_index (oid);
    index 2681 pg_language_name_index (lanname) true;

    table EventTrigger pg_event_trigger 3466 false {
        oid: Oid, evtname: Name, evtevent: Name, evtowner: Oid, evtfoid: Oid,
        evtenabled: Char, evttags: OptionalArray,
    }
    primary 3468 pg_event_trigger_oid_index (oid);

    table LargeObjectMetadata pg_largeobject_metadata 2995 false {
        oid: Oid, lomowner: Oid, lomacl: Acl,
    }
    primary 2996 pg_largeobject_metadata_oid_index (oid);

    table Policy pg_policy 3256 false {
        oid: Oid, polname: Name, polrelid: Oid, polcmd: Char, polpermissive: Bool,
        polroles: OidArray, polqual: PgNodeTree, polwithcheck: PgNodeTree,
    }
    primary 3257 pg_policy_oid_index (oid);
    index 3258 pg_policy_polrelid_polname_index (polrelid, polname) true;

    table Statistics pg_statistic_ext 3381 false {
        oid: Oid, stxrelid: Oid, stxname: Name, stxnamespace: Oid,
        stxowner: Oid, stxstattarget: Int2, stxkeys: Int2Vector, stxkind: CharArray,
    }
    primary 3380 pg_statistic_ext_oid_index (oid);
    index 3379 pg_statistic_ext_relid_index (stxrelid) false;
    index 3997 pg_statistic_ext_name_index (stxname, stxnamespace) true;

    table Publication pg_publication 6104 false {
        oid: Oid, pubname: Name, pubowner: Oid, puballtables: Bool, puballsequences: Bool,
        pubinsert: Bool, pubupdate: Bool, pubdelete: Bool, pubtruncate: Bool,
        pubviaroot: Bool, pubgencols: Char,
    }
    primary 6110 pg_publication_oid_index (oid);
    index 6111 pg_publication_pubname_index (pubname) true;

    table PublicationNamespace pg_publication_namespace 6237 false {
        oid: Oid, pnpubid: Oid, pnnspid: Oid,
    }
    primary 6238 pg_publication_namespace_oid_index (oid);
    index 6239 pg_publication_namespace_pnnspid_pnpubid_index (pnnspid, pnpubid) true;

    table PublicationRelation pg_publication_rel 6106 false {
        oid: Oid, prpubid: Oid, prrelid: Oid, prqual: OptionalNode, prattrs: OptionalInt2Vector, prexcept: Bool,
    }
    primary 6112 pg_publication_rel_oid_index (oid);
    index 6113 pg_publication_rel_prrelid_prpubid_index (prrelid, prpubid) true;
    index 6116 pg_publication_rel_prpubid_index (prpubid) false;

    table Extension pg_extension 3079 false {
        oid: Oid, extname: Name, extowner: Oid, extnamespace: Oid, extrelocatable: Bool,
        extversion: Text,
    }
    primary 3080 pg_extension_oid_index (oid);
    index 3081 pg_extension_name_index (extname) true;

    table Description pg_description 2609 false {
        _key: HiddenInt, objoid: Oid, classoid: Oid, objsubid: Int4, description: Text,
    }
    index 2675 pg_description_o_c_o_index (objoid, classoid, objsubid) true;

    table Class pg_class 1259 false {
        oid: Oid, relname: Name, relnamespace: Oid, reltype: Oid, relowner: Oid,
        relfilenode: Filenode, relkind: Char, relnatts: Int2, relhasindex: Bool,
        relisshared: Bool, relpersistence: Char, relispartition: Bool, relhassubclass: Bool, relhasrules: Bool,
        relam: Oid, reltuples: Float4, relchecks: Int2, relhastriggers: Bool, relrowsecurity: Bool,
        relforcerowsecurity: Bool, reltablespace: Oid, reloftype: Oid, reltoastrelid: Oid,
        relreplident: Char, relpartbound: OptionalNode, reloptions: OptionalArray, relacl: Acl,
        _revision: HiddenInt,
        _generation: HiddenInt,
    }
    primary 2662 pg_class_oid_index (oid);
    index 2663 pg_class_relname_nsp_index (relname, relnamespace) true;
    index 3455 pg_class_tblspc_relfilenode_index (reltablespace, relfilenode) false;

    table Attribute pg_attribute 1249 false {
        _key: HiddenInt, attrelid: Oid, attname: Name, atttypid: Oid, attnum: Int2,
        attnotnull: Bool, atthasdef: Bool, attisdropped: Bool, attislocal: Bool, attinhcount: Int2, atttypmod: Int4, attcollation: Oid, attidentity: Char, attgenerated: Char,
        attlen: Int2, attstorage: Char, attcompression: Char, attstattarget: OptionalInt2, attacl: Acl, attoptions: OptionalArray,
        _id: HiddenInt, _kind: HiddenInt, _key_position: HiddenInt, _added: HiddenInt,
        _dropped: HiddenInt, _size: HiddenInt, _precision: HiddenInt, _scale: HiddenInt,
        _missing: HiddenBytes, _has_missing: HiddenInt, _virtual: HiddenInt,
    }
    primary 2659 pg_attribute_relid_attnum_index (attrelid, attnum);
    index 2658 pg_attribute_relid_attnam_index (attrelid, attname) true;

    table Type pg_type 1247 false {
        oid: Oid, typname: Name, typnamespace: Oid, typtype: Char, typrelid: Oid,
        typlen: Int2, typcollation: Oid, typcategory: Char, typispreferred: Bool,
        typelem: Oid, typarray: Oid, typnotnull: Bool, typbasetype: Oid, typtypmod: Int4,
        typowner: Oid, typdefault: OptionalText, typacl: Acl,
    }
    primary 2703 pg_type_oid_index (oid);
    index 2704 pg_type_typname_nsp_index (typname, typnamespace) true;

    table EnumLabel pg_enum 3501 false {
        oid: Oid, enumtypid: Oid, enumsortorder: Float4, enumlabel: Name,
    }
    primary 3502 pg_enum_oid_index (oid);
    index 3503 pg_enum_typid_label_index (enumtypid, enumlabel) true;
    index 3534 pg_enum_typid_sortorder_index (enumtypid, enumsortorder) true;

    table IndexEntry pg_index 2610 false {
        indexrelid: Oid, indrelid: Oid, indisunique: Bool, indisprimary: Bool, indisexclusion: Bool,
        indisvalid: Bool, indisclustered: Bool, indisreplident: Bool, indisready: Bool, indislive: Bool, indkey: Int2Vector,
        indnatts: Int2, indnkeyatts: Int2, indimmediate: Bool, indnullsnotdistinct: Bool,
        indoption: Int2Vector, indpred: OptionalNode, indexprs: OptionalNode, _column: HiddenInt,
    }
    primary 2679 pg_index_indexrelid_index (indexrelid);
    index 2678 pg_index_indrelid_index (indrelid) false;

    table Constraint pg_constraint 2606 false {
        oid: Oid, conname: Name, connamespace: Oid, contype: Char, conrelid: Oid,
        conindid: Oid, condeferrable: Bool, condeferred: Bool, conperiod: Bool,
        conenforced: Bool, convalidated: Bool, conparentid: Oid, confrelid: Oid,
        confkey: OptionalInt2Array, confupdtype: Char, confdeltype: Char, confmatchtype: Char,
        conkey: Int2Array, conexclop: OptionalOidArray, connoinherit: Bool, conislocal: Bool, coninhcount: Int2,
        conbin: OptionalNode, contypid: Oid,
    }
    primary 2667 pg_constraint_oid_index (oid);
    index 2664 pg_constraint_conname_nsp_index (conname, connamespace) false;
    index 2665 pg_constraint_conrelid_contypid_conname_index (conrelid) false;
    index 2666 pg_constraint_contypid_index (contypid) false;
    index 5003 pg_constraint_confrelid_index (confrelid) false;

    table Sequence pg_sequence 2224 false {
        seqrelid: Oid, seqtypid: Oid, seqstart: Int8, seqincrement: Int8, seqmax: Int8,
        seqmin: Int8, seqcache: Int8, seqcycle: Bool, _first: HiddenInt, _reset_count: HiddenInt,
    }
    primary 5002 pg_sequence_seqrelid_index (seqrelid);

    table DefaultExpr pg_attrdef 2604 false {
        oid: Oid, adrelid: Oid, adnum: Int2, adbin: PgNodeTree,
    }
    primary 2657 pg_attrdef_oid_index (oid);
    index 2656 pg_attrdef_adrelid_adnum_index (adrelid, adnum) true;

    table Partitioned pg_partitioned_table 3350 false {
        partrelid: Oid, partstrat: Char, partnatts: Int2, partdefid: Oid, partattrs: Int2Vector,
        partclass: OidVector, partcollation: OidVector, partexprs: OptionalNode,
    }
    primary 3351 pg_partitioned_table_partrelid_index (partrelid);

    table Inheritance pg_inherits 2611 false {
        _key: HiddenInt, inhrelid: Oid, inhparent: Oid, inhseqno: Int4, inhdetachpending: Bool,
    }
    primary 2680 pg_inherits_relid_seqno_index (inhrelid, inhseqno);
    index 2187 pg_inherits_parent_index (inhparent) false;

    table Trigger pg_trigger 2620 false {
        oid: Oid, tgrelid: Oid, tgparentid: Oid, tgname: Name, tgfoid: Oid, tgtype: Int2,
        tgenabled: Char, tgisinternal: Bool, tgconstrrelid: Oid, tgconstrindid: Oid,
        tgconstraint: Oid, tgdeferrable: Bool, tginitdeferred: Bool, tgnargs: Int2,
        tgattr: Int2Vector, tgargs: Bytea, tgqual: OptionalNode, tgoldtable: OptionalName,
        tgnewtable: OptionalName,
    }
    primary 2702 pg_trigger_oid_index (oid);
    index 2699 pg_trigger_tgconstraint_index (tgconstraint) false;
    index 2701 pg_trigger_tgrelid_tgname_index (tgrelid, tgname) true;

    table Rewrite pg_rewrite 2618 false {
        oid: Oid, rulename: Name, ev_class: Oid, ev_type: Char, ev_enabled: Char,
        is_instead: Bool, ev_qual: PgNodeTree, ev_action: PgNodeTree,
    }
    primary 2692 pg_rewrite_oid_index (oid);
    index 2693 pg_rewrite_rel_rulename_index (ev_class, rulename) true;

    table Dependency pg_depend 2608 false {
        _key: HiddenInt, classid: Oid, objid: Oid, objsubid: Int4, refclassid: Oid,
        refobjid: Oid, refobjsubid: Int4, deptype: Char,
    }
    index 2674 pg_depend_reference_index (refclassid, refobjid, refobjsubid) false;
    index 2673 pg_depend_depender_index (classid, objid, objsubid) false;

    table Proc pg_proc 1255 false {
        oid: Oid, proname: Name, pronamespace: Oid, prorettype: Oid, pronargs: Int2,
        proargtypes: OidVector, proisstrict: Bool, proretset: Bool, provolatile: Char, prokind: Char,
        proowner: Oid, proparallel: Char, prosecdef: Bool, proleakproof: Bool, proacl: Acl,
        prolang: Oid, prosrc: Text, proargnames: OptionalArray, _body: HiddenBytes,
    }
    primary 2690 pg_proc_oid_index (oid);
    index 2691 pg_proc_proname_args_nsp_index (proname, proargtypes, pronamespace) true;

    table Cast pg_cast 2605 false {
        oid: Oid, castsource: Oid, casttarget: Oid, castfunc: Oid,
        castcontext: Char, castmethod: Char,
    }
    primary 2660 pg_cast_oid_index (oid);
    index 2661 pg_cast_source_target_index (castsource, casttarget) true;

    table Conversion pg_conversion 2607 false {
        oid: Oid, conname: Name, connamespace: Oid, conowner: Oid, conforencoding: Int4,
        contoencoding: Int4, conproc: Regproc, condefault: Bool,
    }
    primary 2670 pg_conversion_oid_index (oid);
    index 2669 pg_conversion_name_nsp_index (conname, connamespace) true;
    index 2668 pg_conversion_default_index (connamespace, conforencoding, contoencoding, oid) true;

    table TextParser pg_ts_parser 3601 false {
        oid: Oid, prsname: Name, prsnamespace: Oid, prsstart: Regproc, prstoken: Regproc,
        prsend: Regproc, prsheadline: Regproc, prslextype: Regproc,
    }
    primary 3607 pg_ts_parser_oid_index (oid);
    index 3606 pg_ts_parser_prsname_index (prsname, prsnamespace) true;

    table TextConfig pg_ts_config 3602 false {
        oid: Oid, cfgname: Name, cfgnamespace: Oid, cfgowner: Oid, cfgparser: Oid,
    }
    primary 3712 pg_ts_config_oid_index (oid);
    index 3608 pg_ts_config_cfgname_index (cfgname, cfgnamespace) true;

    table TextTemplate pg_ts_template 3764 false {
        oid: Oid, tmplname: Name, tmplnamespace: Oid, tmplinit: Regproc, tmpllexize: Regproc,
    }
    primary 3767 pg_ts_template_oid_index (oid);
    index 3766 pg_ts_template_tmplname_index (tmplname, tmplnamespace) true;

    table TextDictionary pg_ts_dict 3600 false {
        oid: Oid, dictname: Name, dictnamespace: Oid, dictowner: Oid, dicttemplate: Oid,
        dictinitoption: OptionalText,
    }
    primary 3605 pg_ts_dict_oid_index (oid);
    index 3604 pg_ts_dict_dictname_index (dictname, dictnamespace) true;

    table Operator pg_operator 2617 false {
        oid: Oid, oprname: Name, oprnamespace: Oid, oprleft: Oid, oprright: Oid,
        oprresult: Oid, oprcode: Regproc, oprkind: Char,
    }
    primary 2688 pg_operator_oid_index (oid);
    index 2689 pg_operator_oprname_l_r_n_index (oprname, oprleft, oprright, oprnamespace) true;

}

#[test]
fn fixed_relations_have_distinct_ids_and_valid_index_keys() {
    let mut ids = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for d in TABLES {
        assert!((2..super::FIRST).contains(&d.oid.0) && ids.insert(d.oid) && names.insert(d.name));
        let schema = (d.schema)();
        let mut columns = std::collections::HashSet::new();
        for column in &schema.columns {
            let def = &column.definition;
            assert!(columns.insert(def.storage.id));
            assert_eq!(def.visible, !def.name.starts_with(b"_"));
            assert_eq!(def.visible, def.logical_type.is_some());
        }
        for index in d.indexes {
            assert!((2..super::FIRST).contains(&index.oid.0));
            assert!(ids.insert(index.oid) && names.insert(index.name));
            assert!(!index.keys.is_empty());
            for key in index.keys {
                assert!(schema.columns.iter().any(|c| {
                    c.definition.name == key.as_bytes() && c.definition.logical_type.is_some()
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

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
use storage_row::{Encoder, Fields, Layout};
use sql_types::IntegerWidth;
use sql_types::postgres::routines::{Coercion, ProcedureKind, Volatility};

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
impl Field for i64 {
    fn heap_bytes(&self) -> usize {
        0
    }
    const KIND: ColumnKind = ColumnKind::Signed(IntegerWidth::I64);
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(self.to_le_bytes().to_vec())
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        Some(Self::from_le_bytes(bytes?.try_into().ok()?))
    }
}

impl Field for f32 {
    const KIND: ColumnKind = ColumnKind::Float4;
    fn heap_bytes(&self) -> usize {
        0
    }
    fn field_bytes(&self) -> Option<Vec<u8>> {
        Some(f64::from(*self).to_le_bytes().to_vec())
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        let stored = f64::from_le_bytes(bytes?.try_into().ok()?);
        let order = stored as f32;
        (order.is_finite() && f64::from(order) == stored).then_some(order)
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
    const KIND: ColumnKind = ColumnKind::Varchar(charset::TextCollation::C);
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

// A present empty string and SQL NULL have distinct row encodings.
impl Field for Option<String> {
    const KIND: ColumnKind = String::KIND;
    const NULLABLE: bool = true;

    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, String::capacity)
    }
    fn field_bytes(&self) -> Option<Vec<u8>> {
        self.as_ref().and_then(Field::field_bytes)
    }
    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        bytes.map(|raw| String::from_utf8(raw.to_vec())).transpose().ok()
    }
}

fn column<T: Field>(name: &str, slot: usize, type_oid: Option<Oid>) -> ColumnDefinition {
    let kind = T::KIND;
    let mut c = ColumnDefinition::for_create(
        slot as i64 + 16,
        name.as_bytes().to_vec(),
        kind,
        match kind {
            ColumnKind::Signed(_) => 8,
            ColumnKind::Float4 => 4,
            _ => 65535,
        },
        i64::from(slot == 0),
        T::NULLABLE,
    );
    c.sql_type = type_oid.map(Oid::sql_type);
    c.visible = type_oid.is_some();
    c
}

// Field order fixes the physical column IDs. Underscore fields participate in
// storage and recovery, but never in name resolution or star expansion.
macro_rules! field_type {
    (Filenode) => {
        Some(Oid::OID)
    };
    (NullableText) => {
        Some(Oid::TEXT)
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
    (Filenode) => { LocalTabletId };
    (OID) => { Oid };
    (REGPROC) => { Oid };
    (FLOAT4) => { f32 };
    (NAME) => { String };
    (NullableText) => { Option<String> };
    (PG_NODE_TREE) => { String };
    (CHAR($domain:ident)) => { $domain };
    (CHAR) => { String };
    (INT2_VECTOR) => { String };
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

// pg_enum uses finite sort positions, including fractions and negatives.
// Sort by numeric order and give both zeros one key.
pub(crate) fn enum_order_key(position: f32) -> u32 {
    let bits = if position == 0.0 { 0 } else { position.to_bits() };
    let sign = 1 << 31;
    if bits & sign == 0 { bits ^ sign } else { !bits }
}

impl KeyPart for f32 {
    fn append_key(&self, out: &mut Vec<u8>, _: bool) {
        out.extend_from_slice(&enum_order_key(*self).to_be_bytes());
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
pub(crate) use codes::*;

macro_rules! relations {
    ($(table $row:ident $name:ident $oid:literal $shared:literal {
        $key:ident: $key_ty:ident, $($field:ident: $ty:ident $(($domain:ident))?,)+
    }
    $(primary $pk:literal $pkname:ident ($($pkfield:ident),+);)?
    $(index $id:literal $index:ident ($($part:ident),+) $unique:literal $(as $access:ident)?;)*
    )+) => {
        $(
        #[derive(Clone, Debug, PartialEq)]
        pub struct $row { pub $key:stored!($key_ty), $(pub $field:stored!($ty $(($domain))?),)+ }
        // A lookup refers to the index declared on its row type.
        impl $row {
            $($(pub(crate) const $access: Oid = Oid($id);)?)*
        }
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
                    let mut columns = vec![column::<stored!($key_ty)>(stringify!($key), 0, field_type!($key_ty))];
                    $(columns.push(column::<stored!($ty $(($domain))?)>(stringify!($field), columns.len(), field_type!($ty)));)+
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
                let $field = <stored!($ty $(($domain))?)>::parse(raw).ok_or_else(bad)?;)+
                if fields.next_value().flatten() != Some((Layout::GENERATION, Some(&[0;4][..])))
                    || fields.next_encoded_field() != Some(None)
                {
                    return Err(bad());
                }
                Ok(Self { $key:key.try_into().map_err(|_|bad())?, $($field,)+ })
            }
        }
        )+
        pub(crate) const TABLES: &[Definition] = &[$($row::DEF,)+];
    }
}

pub(crate) fn rule_key(relation: Oid, name: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + name.len());
    key_parts!(bytes, relation, name);
    bytes
}

pub(crate) fn qualified(name: &str, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(name.len() + 9);
    key_parts!(bytes, name, namespace);
    bytes
}

pub(crate) fn collation_key(name: &str, encoding: i64, namespace: Oid) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(name.len() + 17);
    key_parts!(bytes, name, encoding, namespace);
    bytes
}

pub(crate) fn argument_vector(args: &[Oid]) -> String {
    args.iter()
        .map(Oid::to_string)
        .collect::<Vec<_>>()
        .join(" ")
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
        oid: OID, datname: NAME, datdba: OID, datallowconn: BOOL,
    }
    primary 2672 pg_database_oid_index (oid);
    index 2671 pg_database_datname_index (datname) true as NAME_INDEX;

    table Role pg_authid 1260 true {
        oid: OID, rolname: NAME, rolsuper: BOOL, rolcanlogin: BOOL,
    }
    primary 2677 pg_authid_oid_index (oid);
    index 2676 pg_authid_rolname_index (rolname) true;

    table Membership pg_auth_members 1261 true {
        oid: OID, roleid: OID, member: OID, grantor: OID,
    }
    primary 6303 pg_auth_members_oid_index (oid);

    table SharedDependency pg_shdepend 1214 true {
        _key: HiddenInt, dbid: OID, classid: OID, objid: OID, refclassid: OID, refobjid: OID,
        deptype: CHAR,
    }

    table Namespace pg_namespace 2615 false {
        oid: OID, nspname: NAME, nspowner: OID,
    }
    primary 2685 pg_namespace_oid_index (oid);
    index 2684 pg_namespace_nspname_index (nspname) true as NAME_INDEX;

    table Class pg_class 1259 false {
        oid: OID, relname: NAME, relnamespace: OID, reltype: OID, relowner: OID,
        relfilenode: Filenode, relkind: CHAR, relnatts: INT2, relhasindex: BOOL,
        relisshared: BOOL, relpersistence: CHAR, relispartition: BOOL, relhasrules: BOOL, _revision: HiddenInt,
        _generation: HiddenInt,
    }
    primary 2662 pg_class_oid_index (oid);
    index 2663 pg_class_relname_nsp_index (relname, relnamespace) true as NAME_INDEX;

    table Attribute pg_attribute 1249 false {
        _key: HiddenInt, attrelid: OID, attname: NAME, atttypid: OID, attnum: INT2,
        attnotnull: BOOL, atthasdef: BOOL, attisdropped: BOOL, atttypmod: INT4, attcollation: OID,
        _id: HiddenInt, _kind: HiddenInt, _key_position: HiddenInt, _added: HiddenInt,
        _dropped: HiddenInt, _size: HiddenInt, _precision: HiddenInt, _scale: HiddenInt,
        _missing: HiddenBytes, _has_missing: HiddenInt,
    }
    primary 2659 pg_attribute_relid_attnum_index (attrelid, attnum);
    index 2658 pg_attribute_relid_attnam_index (attrelid, attname) true;

    table TypeDefinition pg_type 1247 false {
        oid: OID, typname: NAME, typnamespace: OID, typtype: CHAR, typrelid: OID,
        typlen: INT2, typcollation: OID, typcategory: CHAR, typispreferred: BOOL,
    }
    primary 2703 pg_type_oid_index (oid);
    index 2704 pg_type_typname_nsp_index (typname, typnamespace) true as NAME_INDEX;

    table Collation pg_collation 3456 false {
        oid: OID, collname: NAME, collnamespace: OID, collprovider: CHAR,
        collisdeterministic: BOOL, collencoding: INT4,
    }
    primary 3085 pg_collation_oid_index (oid);
    index 3164 pg_collation_name_enc_nsp_index (collname, collencoding, collnamespace) true as NAME_INDEX;

    table EnumMember pg_enum 3501 false {
        oid: OID, enumtypid: OID, enumsortorder: FLOAT4, enumlabel: NAME,
    }
    primary 3502 pg_enum_oid_index (oid);
    index 3503 pg_enum_typid_label_index (enumtypid, enumlabel) true;
    index 3534 pg_enum_typid_sortorder_index (enumtypid, enumsortorder) true as ORDER_INDEX;

    table IndexEntry pg_index 2610 false {
        indexrelid: OID, indrelid: OID, indisunique: BOOL, indisprimary: BOOL,
        indisvalid: BOOL, indkey: INT2_VECTOR, _column: HiddenInt,
    }
    primary 2679 pg_index_indexrelid_index (indexrelid);
    index 2678 pg_index_indrelid_index (indrelid) false as RELATION_INDEX;

    table Constraint pg_constraint 2606 false {
        oid: OID, conname: NAME, connamespace: OID, contype: CHAR, conrelid: OID,
        conindid: OID,
    }
    primary 2667 pg_constraint_oid_index (oid);
    index 2665 pg_constraint_conrelid_contypid_conname_index (conrelid) false as RELATION_INDEX;

    table DefaultExpr pg_attrdef 2604 false {
        oid: OID, adrelid: OID, adnum: INT2, adbin: BYTEA,
    }
    primary 2657 pg_attrdef_oid_index (oid);
    index 2656 pg_attrdef_adrelid_adnum_index (adrelid, adnum) true as ATTRIBUTE_INDEX;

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
        proargtypes: OID_VECTOR, prokind: CHAR(ProcedureKind), provariadic: OID,
        proisstrict: BOOL, provolatile: CHAR(Volatility),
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
        aggmtranstype: OID, aggmtransspace: INT4, agginitval: NullableText,
        aggminitval: NullableText,
    }
    primary 2650 pg_aggregate_fnoid_index (aggfnoid);

    table Cast pg_cast 2605 false {
        oid: OID, castsource: OID, casttarget: OID, castfunc: OID,
        castcontext: CHAR(Coercion), castmethod: CHAR(CastMethod),
    }
    primary 2660 pg_cast_oid_index (oid);
    index 2661 pg_cast_source_target_index (castsource, casttarget) true as SOURCE_TARGET_INDEX;

    table AccessMethod pg_am 2601 false {
        oid: OID, amname: NAME, amtype: CHAR(AccessMethodKind),
    }
    primary 2652 pg_am_oid_index (oid);
    index 2651 pg_am_name_index (amname) true;

    table OperatorFamily pg_opfamily 2753 false {
        oid: OID, opfmethod: OID, opfname: NAME, opfnamespace: OID, opfowner: OID,
    }
    primary 2755 pg_opfamily_oid_index (oid);
    index 2754 pg_opfamily_am_name_nsp_index (opfmethod, opfname, opfnamespace) true;

    table OperatorClass pg_opclass 2616 false {
        oid: OID, opcmethod: OID, opcname: NAME, opcnamespace: OID, opcowner: OID,
        opcfamily: OID, opcintype: OID, opcdefault: BOOL,
    }
    primary 2687 pg_opclass_oid_index (oid);
    index 2686 pg_opclass_am_name_nsp_index (opcmethod, opcname, opcnamespace) true;

    table AccessMethodOperator pg_amop 2602 false {
        oid: OID, amopfamily: OID, amoplefttype: OID, amoprighttype: OID,
        amopstrategy: INT2, amoppurpose: CHAR(OperatorPurpose), amopopr: OID, amopmethod: OID, amopsortfamily: OID,
    }
    primary 2756 pg_amop_oid_index (oid);
    index 2653 pg_amop_fam_strat_index (amopfamily, amoplefttype, amoprighttype, amopstrategy) true;
    index 2654 pg_amop_opr_fam_index (amopopr, amoppurpose, amopfamily) true;

    table Operator pg_operator 2617 false {
        oid: OID, oprname: NAME, oprnamespace: OID, oprleft: OID, oprright: OID,
        oprresult: OID, oprcode: REGPROC,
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
        let schema = (d.schema)();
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

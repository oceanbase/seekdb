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

//! A view owns one SELECT rule and a row type. Its attributes describe
//! query outputs and have no underlying storage column or tablet.
use super::*;
use query::{codec, Query, TargetEntry};

use sql_types::postgres::{Builtin, TypeRef};

macro_rules! system_views {
    ($($view:ident $oid:literal $name:literal $row_type:literal $namespace:literal $fields:expr;)+) => {
        /// Built-in views have ordinary catalog identities. The session
        /// supplies their rows without a tablet or a stored SELECT rule.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u32)]
        pub enum SystemView { $($view = $oid,)+ }

        impl SystemView {
            pub(crate) const ALL: &'static [Self] = &[$(Self::$view,)+];

            pub fn oid(self) -> Oid { Oid(self as u32) }

            pub fn from_oid(oid: Oid) -> Option<Self> {
                match oid.0 { $($oid => Some(Self::$view),)+ _ => None }
            }

            pub(crate) fn class(self) -> Class {
                let (name, row_type, namespace) = match self {
                    $(Self::$view => ($name, Oid($row_type), Oid($namespace)),)+
                };
                Class::relation(self.oid(), name, namespace, LocalTabletId(0), "v", row_type, self.fields().len())
            }

            pub fn fields(self) -> &'static [(&'static str, Builtin, bool)] {
                use Builtin::*;
                match self { $(Self::$view => &$fields,)+ }
            }
        }
    }
}

// View OID, name, row type OID, namespace OID and column definitions.
system_views! {
    Locks 12078 "pg_locks" 12080 11 [
        ("locktype", Text, false), ("database", Oid, true), ("relation", Oid, true),
        ("page", Int4, true), ("tuple", Int2, true), ("virtualxid", Text, true),
        ("transactionid", Xid, true), ("classid", Oid, true), ("objid", Oid, true),
        ("objsubid", Int2, true), ("virtualtransaction", Text, false),
        ("pid", Int4, true), ("mode", Text, false), ("granted", Bool, false),
        ("fastpath", Bool, false), ("waitstart", TimestampTz, true),
    ];
    Settings 12109 "pg_settings" 12111 11 [
        ("name", Text, false),
        ("setting", Text, false),
        ("context", Text, false),
        ("vartype", Text, false),
        ("source", Text, false),
        ("pending_restart", Bool, false),
        ("unit", Text, true),
        ("short_desc", Text, false),
        ("boot_val", Text, false),
        ("reset_val", Text, false),
        ("min_val", Text, true),
        ("max_val", Text, true),
        ("enumvals", TextArray, true),
    ];
    FileSettings 12115 "pg_file_settings" 12117 11 [
        ("sourcefile", Text, false),
        ("sourceline", Int4, false),
        ("seqno", Int4, false),
        ("name", Text, false),
        ("setting", Text, true),
        ("applied", Bool, false),
        ("error", Text, true),
    ];
    Tables 12033 "pg_tables" 12035 11 [
        ("schemaname", Name, false),
        ("tablename", Name, false),
        ("tableowner", Name, false),
        ("tablespace", Name, true),
        ("hasindexes", Bool, false),
        ("hasrules", Bool, false),
        ("hastriggers", Bool, false),
        ("rowsecurity", Bool, false),
    ];
    Views 12028 "pg_views" 12030 11 [
        ("schemaname", Name, false),
        ("viewname", Name, false),
        ("viewowner", Name, false),
        ("definition", Text, true),
    ];
    Indexes 12043 "pg_indexes" 12045 11 [
        ("schemaname", Name, false),
        ("tablename", Name, false),
        ("indexname", Name, false),
        ("tablespace", Name, true),
        ("indexdef", Text, false),
    ];
    Stats 12053 "pg_stats" 12055 11 [
        ("schemaname", Name, false), ("tablename", Name, false), ("attname", Name, false),
        ("inherited", Bool, false), ("null_frac", Float4, true), ("avg_width", Int4, true),
        ("n_distinct", Float4, true), ("most_common_vals", AnyArray, true),
        ("most_common_freqs", Float4Array, true), ("histogram_bounds", AnyArray, true),
        ("correlation", Float4, true), ("most_common_elems", AnyArray, true),
        ("most_common_elem_freqs", Float4Array, true), ("elem_count_histogram", Float4Array, true),
    ];
    Activity 12083 "pg_stat_activity" 12085 11 [
        ("datid", Oid, false), ("datname", Name, false), ("pid", Int4, false),
        ("usesysid", Oid, false), ("usename", Name, false), ("state", Text, true),
        ("backend_type", Text, false),
    ];
    UserMappings 12094 "pg_user_mappings" 12096 11 [
        ("umid", Oid, false), ("srvid", Oid, false), ("srvname", Name, false),
        ("umuser", Oid, false), ("usename", Name, false), ("umoptions", TextArray, true),
    ];
    Roles 12000 "pg_roles" 12002 11 [
        ("rolname", Name, false),
        ("rolsuper", Bool, false),
        ("rolinherit", Bool, false),
        ("rolcreaterole", Bool, false),
        ("rolcreatedb", Bool, false),
        ("rolcanlogin", Bool, false),
        ("rolreplication", Bool, false),
        ("rolconnlimit", Int4, false),
        ("rolvaliduntil", TimestampTz, true),
        ("rolbypassrls", Bool, false),
        ("oid", Oid, false),
    ];
    InfoSchemata 13631 "schemata" 13633 13207 [
        ("catalog_name", Name, false),
        ("schema_name", Name, false),
        ("schema_owner", Name, false),
    ];
    InfoTables 13674 "tables" 13676 13207 [
        ("table_catalog", Name, false),
        ("table_schema", Name, false),
        ("table_name", Name, false),
        ("table_type", Text, false),
    ];
    InfoViews 13732 "views" 13734 13207 [
        ("table_catalog", Name, false),
        ("table_schema", Name, false),
        ("table_name", Name, false),
        ("view_definition", Text, true),
    ];
    InfoColumns 13545 "columns" 13547 13207 [
        ("table_catalog", Name, false),
        ("table_schema", Name, false),
        ("table_name", Name, false),
        ("column_name", Name, false),
        ("ordinal_position", Int4, false),
        ("column_default", Text, true),
        ("is_nullable", Text, false),
        ("data_type", Text, false),
        ("character_maximum_length", Int4, true),
        ("numeric_precision", Int4, true),
        ("numeric_scale", Int4, true),
        ("udt_catalog", Name, false),
        ("udt_schema", Name, false),
        ("udt_name", Name, false),
        ("is_identity", Text, false),
        ("is_generated", Text, false),
    ];
}

pub(crate) const RETURN: &str = "_RETURN";

impl Rewrite {
    pub(crate) fn select(oid: Oid, view: Oid, action: String) -> Self {
        Self {
            oid,
            rulename: RETURN.into(),
            ev_class: view,
            ev_type: "1".into(),
            ev_enabled: "O".into(),
            is_instead: 1,
            ev_qual: "<>".into(),
            ev_action: action,
            // Execution always uses the bound tree. Text is for introspection only.
        }
    }

    pub(crate) fn dependencies(
        &self,
        references: &codec::References,
    ) -> Result<Vec<DependencyEdge>> {
        let dependent = ObjectAddress::rule(self.oid);
        let mut edges = vec![DependencyEdge {
            dependent,
            referenced: ObjectAddress::relation(self.ev_class),
            kind: DependencyKind::Internal,
        }];
        edges.extend(DependencyEdge::references(
            dependent,
            references,
            None,
        )?);
        Ok(edges)
    }
}

impl Attribute {
    pub(crate) fn view_output(rel: Oid, position: usize, target: &TargetEntry<'_>) -> Result<Self> {
        let ty = target.logical_type.ok_or(Error::UnsupportedView)?;
        let name = std::str::from_utf8(&target.display_name).map_err(|_| Error::InvalidCatalog)?;
        if ty.builtin().is_none() && ty.domain_base.is_none() {
            return Self::view_column(rel, position, name, ty);
        }
        Self::computed(rel, position, name, ty)
    }

    pub(crate) fn computed(
        rel: Oid,
        position: usize,
        name: &str,
        ty: sql_types::postgres::TypeRef,
    ) -> Result<Self> {
        if ty.builtin().is_none_or(|t| t.pseudo()) {
            return Err(Error::UnsupportedView);
        }
        Self::view_column(rel, position, name, ty)
    }

    pub(crate) fn view_column(rel: Oid, position: usize, name: &str, ty: TypeRef) -> Result<Self> {
        check_name(name)?;
        let attnum = i64::from(i16::try_from(position + 1)?);
        Ok(Self {
            _key: (i64::from(rel) << 16) | attnum,
            attrelid: rel,
            attnum,
            attname: name.into(),
            atttypid: ty.oid,
            atttypmod: ty.typmod.into(),
            attcollation: ty.collation,
            attlen: ty.builtin().map_or(-1, |t| i64::from(t.len_bytes())),
            attstorage: ty.builtin().map_or("p", |t| t.storage()).into(),
            attcompression: String::new(),
            attstattarget: None,
            attoptions: None,
            attacl: None,
            attnotnull: 0,
            atthasdef: 0,
            attidentity: String::new(),
            attgenerated: String::new(),
            attislocal: 1,
            attinhcount: 0,
            attisdropped: 0,
            _id: attnum,
            _kind: 0,
            _key_position: 0,
            _added: 0,
            _dropped: 0,
            _size: 0,
            _precision: 0,
            _scale: 0,
            _missing: Vec::new(),
            _has_missing: 0,
            _virtual: 0,
        })
    }
}

impl Reader<'_> {
    pub(crate) fn select_rule(self, class: &Class) -> Result<Rewrite> {
        self.lookup::<Rewrite>(Oid(2693), &relation_name_key(class.oid, RETURN))?
            .ok_or(Error::InvalidCatalog)
    }

    pub(crate) fn view_definition(
        self,
        class: &Class,
    ) -> Result<(Query<'static>, Vec<DependencyEdge>)> {
        let rule = self.select_rule(class)?;
        if rule.oid < Oid(FIRST)
            || rule.ev_class != class.oid
            || rule.rulename != RETURN
            || rule.ev_type != "1"
            || rule.ev_enabled != "O"
            || rule.is_instead != 1
            || rule.ev_qual != "<>"
        {
            return Err(Error::InvalidCatalog);
        }
        let (query, references) =
            codec::decode_definition(rule.ev_action.as_bytes(), &self.resolver()).map_err(
                |error| match error {
                    codec::Error::Catalog(e) => e,
                    _ => Error::InvalidCatalog,
                },
            )?;
        Ok((query, rule.dependencies(&references)?))
    }
}

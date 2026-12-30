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

use sql_types::SqlType;

pub(crate) mod update;
pub use query::{ViewCheckOption, ViewColumn};
pub use update::ViewMapping;
pub(crate) use update::WriteCapabilities;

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

            pub fn fields(self) -> &'static [(&'static str, Oid, bool)] {

                match self { $(Self::$view => &$fields,)+ }
            }
        }
    }
}

impl SystemView {
    pub(crate) const SQL_IDENTIFIER: Oid = Oid(13476);

    /// Catalog attributes and virtual row layouts must retain the same
    /// domain identity, even when their physical representation is NAME.
    pub fn field_type(ty: Oid) -> SqlType {
        if ty == Self::SQL_IDENTIFIER {
            SqlType::domain(ty, Oid::NAME.sql_type()).expect("registered identifier domain")
        } else {
            ty.sql_type()
        }
    }
}

// View OID, name, row type OID, namespace OID and column definitions.
system_views! {
    SecurityLabels 12364 "pg_seclabels" 12366 11 [
        ("objoid", Oid::OID, false), ("classoid", Oid::OID, false), ("objsubid", Oid::INT4, false),
        ("objtype", Oid::TEXT, false), ("objnamespace", Oid::OID, true), ("objname", Oid::TEXT, true),
        ("provider", Oid::TEXT, false), ("label", Oid::TEXT, false),
    ];
    AvailableExtensions 12086 "pg_available_extensions" 12088 11 [
        ("name", Oid::NAME, false), ("default_version", Oid::TEXT, false),
        ("installed_version", Oid::TEXT, true), ("comment", Oid::TEXT, true),
    ];
    Locks 12078 "pg_locks" 12080 11 [
        ("locktype", Oid::TEXT, false), ("database", Oid::OID, true), ("relation", Oid::OID, true),
        ("page", Oid::INT4, true), ("tuple", Oid::INT2, true), ("virtualxid", Oid::TEXT, true),
        ("transactionid", Oid::XID, true), ("classid", Oid::OID, true), ("objid", Oid::OID, true),
        ("objsubid", Oid::INT2, true), ("virtualtransaction", Oid::TEXT, false),
        ("pid", Oid::INT4, true), ("mode", Oid::TEXT, false), ("granted", Oid::BOOL, false),
        ("fastpath", Oid::BOOL, false), ("waitstart", Oid::TIMESTAMPTZ, true),
    ];
    Settings 12109 "pg_settings" 12111 11 [
        ("name", Oid::TEXT, false),
        ("setting", Oid::TEXT, false),
        ("context", Oid::TEXT, false),
        ("vartype", Oid::TEXT, false),
        ("source", Oid::TEXT, false),
        ("pending_restart", Oid::BOOL, false),
        ("unit", Oid::TEXT, true),
        ("short_desc", Oid::TEXT, false),
        ("boot_val", Oid::TEXT, false),
        ("reset_val", Oid::TEXT, false),
        ("min_val", Oid::TEXT, true),
        ("max_val", Oid::TEXT, true),
        ("enumvals", Oid::TEXT_ARRAY, true),
    ];
    FileSettings 12115 "pg_file_settings" 12117 11 [
        ("sourcefile", Oid::TEXT, false),
        ("sourceline", Oid::INT4, false),
        ("seqno", Oid::INT4, false),
        ("name", Oid::TEXT, false),
        ("setting", Oid::TEXT, true),
        ("applied", Oid::BOOL, false),
        ("error", Oid::TEXT, true),
    ];
    Tables 12033 "pg_tables" 12035 11 [
        ("schemaname", Oid::NAME, false),
        ("tablename", Oid::NAME, false),
        ("tableowner", Oid::NAME, false),
        ("tablespace", Oid::NAME, true),
        ("hasindexes", Oid::BOOL, false),
        ("hasrules", Oid::BOOL, false),
        ("hastriggers", Oid::BOOL, false),
        ("rowsecurity", Oid::BOOL, false),
    ];
    Views 12028 "pg_views" 12030 11 [
        ("schemaname", Oid::NAME, false),
        ("viewname", Oid::NAME, false),
        ("viewowner", Oid::NAME, false),
        ("definition", Oid::TEXT, true),
    ];
    Indexes 12043 "pg_indexes" 12045 11 [
        ("schemaname", Oid::NAME, false),
        ("tablename", Oid::NAME, false),
        ("indexname", Oid::NAME, false),
        ("tablespace", Oid::NAME, true),
        ("indexdef", Oid::TEXT, false),
    ];
    Stats 12053 "pg_stats" 12055 11 [
        ("schemaname", Oid::NAME, false), ("tablename", Oid::NAME, false), ("attname", Oid::NAME, false),
        ("inherited", Oid::BOOL, false), ("null_frac", Oid::FLOAT4, true), ("avg_width", Oid::INT4, true),
        ("n_distinct", Oid::FLOAT4, true), ("most_common_vals", Oid::ANYARRAY, true),
        ("most_common_freqs", Oid::FLOAT4_ARRAY, true), ("histogram_bounds", Oid::ANYARRAY, true),
        ("correlation", Oid::FLOAT4, true), ("most_common_elems", Oid::ANYARRAY, true),
        ("most_common_elem_freqs", Oid::FLOAT4_ARRAY, true), ("elem_count_histogram", Oid::FLOAT4_ARRAY, true),
    ];
    Cursors 12082 "pg_cursors" 12084 11 [
        ("name", Oid::TEXT, false), ("statement", Oid::TEXT, false),
        ("is_holdable", Oid::BOOL, false), ("is_binary", Oid::BOOL, false),
        ("is_scrollable", Oid::BOOL, false), ("creation_time", Oid::TIMESTAMPTZ, false),
    ];
    PreparedStatements 12095 "pg_prepared_statements" 12097 11 [
        ("name", Oid::TEXT, false), ("statement", Oid::TEXT, false),
        ("parameter_types", Oid::REGTYPE_ARRAY, false), ("result_types", Oid::REGTYPE_ARRAY, true),
        ("from_sql", Oid::BOOL, false), ("generic_plans", Oid::INT8, false),
        ("custom_plans", Oid::INT8, false),
    ];
    // PostgreSQL's database statistics. Only the temporary-file counters are
    // collected today; the other columns stay at their reset values.
    StatDatabase 12116 "pg_stat_database" 12118 11 [
        ("datid", Oid::OID, false), ("datname", Oid::NAME, true),
        ("numbackends", Oid::INT4, false), ("xact_commit", Oid::INT8, false),
        ("xact_rollback", Oid::INT8, false), ("blks_read", Oid::INT8, false),
        ("blks_hit", Oid::INT8, false), ("tup_returned", Oid::INT8, false),
        ("tup_fetched", Oid::INT8, false), ("tup_inserted", Oid::INT8, false),
        ("tup_updated", Oid::INT8, false), ("tup_deleted", Oid::INT8, false),
        ("conflicts", Oid::INT8, false), ("temp_files", Oid::INT8, false),
        ("temp_bytes", Oid::INT8, false), ("deadlocks", Oid::INT8, false),
        ("checksum_failures", Oid::INT8, true), ("blk_read_time", Oid::FLOAT8, false),
        ("blk_write_time", Oid::FLOAT8, false), ("session_time", Oid::FLOAT8, false),
        ("active_time", Oid::FLOAT8, false), ("idle_in_transaction_time", Oid::FLOAT8, false),
        ("sessions", Oid::INT8, false), ("sessions_abandoned", Oid::INT8, false),
        ("sessions_fatal", Oid::INT8, false), ("sessions_killed", Oid::INT8, false),
        ("stats_reset", Oid::TIMESTAMPTZ, true),
    ];
    CopyProgress 12360 "pg_stat_progress_copy" 12362 11 [
        ("pid", Oid::INT4, false), ("datid", Oid::OID, false), ("datname", Oid::NAME, false),
        ("relid", Oid::OID, true), ("command", Oid::TEXT, true), ("type", Oid::TEXT, true),
        ("bytes_processed", Oid::INT8, true), ("bytes_total", Oid::INT8, true),
        ("tuples_processed", Oid::INT8, true), ("tuples_excluded", Oid::INT8, true),
        ("tuples_skipped", Oid::INT8, true),
    ];
    Activity 12083 "pg_stat_activity" 12085 11 [
        ("datid", Oid::OID, false), ("datname", Oid::NAME, false), ("pid", Oid::INT4, false),
        ("usesysid", Oid::OID, false), ("usename", Oid::NAME, false),
        ("wait_event_type", Oid::TEXT, true), ("wait_event", Oid::TEXT, true),
        ("state", Oid::TEXT, true), ("query_id", Oid::INT8, true), ("query", Oid::TEXT, true),
        ("backend_type", Oid::TEXT, false),
    ];
    UserMappings 12094 "pg_user_mappings" 12096 11 [
        ("umid", Oid::OID, false), ("srvid", Oid::OID, false), ("srvname", Oid::NAME, false),
        ("umuser", Oid::OID, false), ("usename", Oid::NAME, false), ("umoptions", Oid::TEXT_ARRAY, true),
    ];
    Roles 12000 "pg_roles" 12002 11 [
        ("rolname", Oid::NAME, false),
        ("rolsuper", Oid::BOOL, false),
        ("rolinherit", Oid::BOOL, false),
        ("rolcreaterole", Oid::BOOL, false),
        ("rolcreatedb", Oid::BOOL, false),
        ("rolcanlogin", Oid::BOOL, false),
        ("rolreplication", Oid::BOOL, false),
        ("rolconnlimit", Oid::INT4, false),
        ("rolpassword", Oid::TEXT, false),
        ("rolvaliduntil", Oid::TIMESTAMPTZ, true),
        ("rolbypassrls", Oid::BOOL, false),
        ("oid", Oid::OID, false),
    ];
    InfoCheckConstraints 13510 "check_constraints" 13512 13207 [
        ("constraint_catalog", Oid::NAME, false),
        ("constraint_schema", Oid::NAME, false),
        ("constraint_name", Oid::NAME, false),
        ("check_clause", Oid::VARCHAR, false),
    ];
    InfoColumnDomainUsage 13530 "column_domain_usage" 13532 13207 [
        ("domain_catalog", Oid::NAME, false),
        ("domain_schema", Oid::NAME, false),
        ("domain_name", Oid::NAME, false),
        ("table_catalog", Oid::NAME, false),
        ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false),
        ("column_name", Oid::NAME, false),
    ];
    InfoColumnUdtUsage 13540 "column_udt_usage" 13542 13207 [
        ("udt_catalog", SystemView::SQL_IDENTIFIER, false),
        ("udt_schema", SystemView::SQL_IDENTIFIER, false),
        ("udt_name", SystemView::SQL_IDENTIFIER, false),
        ("table_catalog", SystemView::SQL_IDENTIFIER, false),
        ("table_schema", SystemView::SQL_IDENTIFIER, false),
        ("table_name", SystemView::SQL_IDENTIFIER, false),
        ("column_name", SystemView::SQL_IDENTIFIER, false),
    ];
    InfoDomainConstraints 13560 "domain_constraints" 13562 13207 [
        ("constraint_catalog", Oid::NAME, false),
        ("constraint_schema", Oid::NAME, false),
        ("constraint_name", Oid::NAME, false),
        ("domain_catalog", Oid::NAME, false),
        ("domain_schema", Oid::NAME, false),
        ("domain_name", Oid::NAME, false),
        ("is_deferrable", Oid::VARCHAR, false),
        ("initially_deferred", Oid::VARCHAR, false),
    ];
    InfoDomains 13569 "domains" 13571 13207 [
        ("domain_catalog", Oid::NAME, false),
        ("domain_schema", Oid::NAME, false),
        ("domain_name", Oid::NAME, false),
        ("data_type", Oid::VARCHAR, false),
        ("character_maximum_length", Oid::INT4, true),
        ("character_octet_length", Oid::INT4, true),
        ("character_set_catalog", Oid::NAME, true),
        ("character_set_schema", Oid::NAME, true),
        ("character_set_name", Oid::NAME, true),
        ("collation_catalog", Oid::NAME, true),
        ("collation_schema", Oid::NAME, true),
        ("collation_name", Oid::NAME, true),
        ("numeric_precision", Oid::INT4, true),
        ("numeric_precision_radix", Oid::INT4, true),
        ("numeric_scale", Oid::INT4, true),
        ("datetime_precision", Oid::INT4, true),
        ("interval_type", Oid::VARCHAR, true),
        ("interval_precision", Oid::INT4, true),
        ("domain_default", Oid::VARCHAR, true),
        ("udt_catalog", Oid::NAME, false),
        ("udt_schema", Oid::NAME, false),
        ("udt_name", Oid::NAME, false),
        ("scope_catalog", Oid::NAME, true),
        ("scope_schema", Oid::NAME, true),
        ("scope_name", Oid::NAME, true),
        ("maximum_cardinality", Oid::INT4, true),
        ("dtd_identifier", Oid::NAME, false),
    ];
    InfoParameters 13583 "parameters" 13585 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("ordinal_position", Oid::INT4, true),
        ("parameter_mode", Oid::VARCHAR, true),
        ("is_result", Oid::VARCHAR, true),
        ("as_locator", Oid::VARCHAR, true),
        ("parameter_name", SystemView::SQL_IDENTIFIER, true),
        ("data_type", Oid::VARCHAR, true),
        ("character_maximum_length", Oid::INT4, true),
        ("character_octet_length", Oid::INT4, true),
        ("character_set_catalog", SystemView::SQL_IDENTIFIER, true),
        ("character_set_schema", SystemView::SQL_IDENTIFIER, true),
        ("character_set_name", SystemView::SQL_IDENTIFIER, true),
        ("collation_catalog", SystemView::SQL_IDENTIFIER, true),
        ("collation_schema", SystemView::SQL_IDENTIFIER, true),
        ("collation_name", SystemView::SQL_IDENTIFIER, true),
        ("numeric_precision", Oid::INT4, true),
        ("numeric_precision_radix", Oid::INT4, true),
        ("numeric_scale", Oid::INT4, true),
        ("datetime_precision", Oid::INT4, true),
        ("interval_type", Oid::VARCHAR, true),
        ("interval_precision", Oid::INT4, true),
        ("udt_catalog", SystemView::SQL_IDENTIFIER, true),
        ("udt_schema", SystemView::SQL_IDENTIFIER, true),
        ("udt_name", SystemView::SQL_IDENTIFIER, true),
        ("scope_catalog", SystemView::SQL_IDENTIFIER, true),
        ("scope_schema", SystemView::SQL_IDENTIFIER, true),
        ("scope_name", SystemView::SQL_IDENTIFIER, true),
        ("maximum_cardinality", Oid::INT4, true),
        ("dtd_identifier", SystemView::SQL_IDENTIFIER, true),
        ("parameter_default", Oid::VARCHAR, true),
    ];
    InfoRoutineColumnUsage 13597 "routine_column_usage" 13599 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_catalog", SystemView::SQL_IDENTIFIER, true),
        ("routine_schema", SystemView::SQL_IDENTIFIER, true),
        ("routine_name", SystemView::SQL_IDENTIFIER, true),
        ("table_catalog", SystemView::SQL_IDENTIFIER, true),
        ("table_schema", SystemView::SQL_IDENTIFIER, true),
        ("table_name", SystemView::SQL_IDENTIFIER, true),
        ("column_name", SystemView::SQL_IDENTIFIER, true),
    ];
    InfoRoutineRoutineUsage 13611 "routine_routine_usage" 13613 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_catalog", SystemView::SQL_IDENTIFIER, true),
        ("routine_schema", SystemView::SQL_IDENTIFIER, true),
        ("routine_name", SystemView::SQL_IDENTIFIER, true),
    ];
    InfoRoutineSequenceUsage 13616 "routine_sequence_usage" 13618 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_catalog", SystemView::SQL_IDENTIFIER, true),
        ("routine_schema", SystemView::SQL_IDENTIFIER, true),
        ("routine_name", SystemView::SQL_IDENTIFIER, true),
        ("sequence_catalog", SystemView::SQL_IDENTIFIER, true),
        ("sequence_schema", SystemView::SQL_IDENTIFIER, true),
        ("sequence_name", SystemView::SQL_IDENTIFIER, true),
    ];
    InfoRoutineTableUsage 13621 "routine_table_usage" 13623 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_catalog", SystemView::SQL_IDENTIFIER, true),
        ("routine_schema", SystemView::SQL_IDENTIFIER, true),
        ("routine_name", SystemView::SQL_IDENTIFIER, true),
        ("table_catalog", SystemView::SQL_IDENTIFIER, true),
        ("table_schema", SystemView::SQL_IDENTIFIER, true),
        ("table_name", SystemView::SQL_IDENTIFIER, true),
    ];
    InfoRoutines 13626 "routines" 13628 13207 [
        ("specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("specific_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_catalog", SystemView::SQL_IDENTIFIER, true),
        ("routine_schema", SystemView::SQL_IDENTIFIER, true),
        ("routine_name", SystemView::SQL_IDENTIFIER, true),
        ("routine_type", Oid::VARCHAR, true),
        ("module_catalog", SystemView::SQL_IDENTIFIER, true),
        ("module_schema", SystemView::SQL_IDENTIFIER, true),
        ("module_name", SystemView::SQL_IDENTIFIER, true),
        ("udt_catalog", SystemView::SQL_IDENTIFIER, true),
        ("udt_schema", SystemView::SQL_IDENTIFIER, true),
        ("udt_name", SystemView::SQL_IDENTIFIER, true),
        ("data_type", Oid::VARCHAR, true),
        ("character_maximum_length", Oid::INT4, true),
        ("character_octet_length", Oid::INT4, true),
        ("character_set_catalog", SystemView::SQL_IDENTIFIER, true),
        ("character_set_schema", SystemView::SQL_IDENTIFIER, true),
        ("character_set_name", SystemView::SQL_IDENTIFIER, true),
        ("collation_catalog", SystemView::SQL_IDENTIFIER, true),
        ("collation_schema", SystemView::SQL_IDENTIFIER, true),
        ("collation_name", SystemView::SQL_IDENTIFIER, true),
        ("numeric_precision", Oid::INT4, true),
        ("numeric_precision_radix", Oid::INT4, true),
        ("numeric_scale", Oid::INT4, true),
        ("datetime_precision", Oid::INT4, true),
        ("interval_type", Oid::VARCHAR, true),
        ("interval_precision", Oid::INT4, true),
        ("type_udt_catalog", SystemView::SQL_IDENTIFIER, true),
        ("type_udt_schema", SystemView::SQL_IDENTIFIER, true),
        ("type_udt_name", SystemView::SQL_IDENTIFIER, true),
        ("scope_catalog", SystemView::SQL_IDENTIFIER, true),
        ("scope_schema", SystemView::SQL_IDENTIFIER, true),
        ("scope_name", SystemView::SQL_IDENTIFIER, true),
        ("maximum_cardinality", Oid::INT4, true),
        ("dtd_identifier", SystemView::SQL_IDENTIFIER, true),
        ("routine_body", Oid::VARCHAR, true),
        ("routine_definition", Oid::VARCHAR, true),
        ("external_name", Oid::VARCHAR, true),
        ("external_language", Oid::VARCHAR, true),
        ("parameter_style", Oid::VARCHAR, true),
        ("is_deterministic", Oid::VARCHAR, true),
        ("sql_data_access", Oid::VARCHAR, true),
        ("is_null_call", Oid::VARCHAR, true),
        ("sql_path", Oid::VARCHAR, true),
        ("schema_level_routine", Oid::VARCHAR, true),
        ("max_dynamic_result_sets", Oid::INT4, true),
        ("is_user_defined_cast", Oid::VARCHAR, true),
        ("is_implicitly_invocable", Oid::VARCHAR, true),
        ("security_type", Oid::VARCHAR, true),
        ("to_sql_specific_catalog", SystemView::SQL_IDENTIFIER, true),
        ("to_sql_specific_schema", SystemView::SQL_IDENTIFIER, true),
        ("to_sql_specific_name", SystemView::SQL_IDENTIFIER, true),
        ("as_locator", Oid::VARCHAR, true),
        ("created", Oid::TIMESTAMPTZ, true),
        ("last_altered", Oid::TIMESTAMPTZ, true),
        ("new_savepoint_level", Oid::VARCHAR, true),
        ("is_udt_dependent", Oid::VARCHAR, true),
        ("result_cast_from_data_type", Oid::VARCHAR, true),
        ("result_cast_as_locator", Oid::VARCHAR, true),
        ("result_cast_char_max_length", Oid::INT4, true),
        ("result_cast_char_octet_length", Oid::INT4, true),
        ("result_cast_char_set_catalog", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_char_set_schema", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_char_set_name", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_collation_catalog", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_collation_schema", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_collation_name", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_numeric_precision", Oid::INT4, true),
        ("result_cast_numeric_precision_radix", Oid::INT4, true),
        ("result_cast_numeric_scale", Oid::INT4, true),
        ("result_cast_datetime_precision", Oid::INT4, true),
        ("result_cast_interval_type", Oid::VARCHAR, true),
        ("result_cast_interval_precision", Oid::INT4, true),
        ("result_cast_type_udt_catalog", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_type_udt_schema", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_type_udt_name", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_scope_catalog", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_scope_schema", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_scope_name", SystemView::SQL_IDENTIFIER, true),
        ("result_cast_maximum_cardinality", Oid::INT4, true),
        ("result_cast_dtd_identifier", SystemView::SQL_IDENTIFIER, true),
    ];
    InfoSchemata 13631 "schemata" 13633 13207 [
        ("catalog_name", Oid::NAME, false),
        ("schema_name", Oid::NAME, false),
        ("schema_owner", Oid::NAME, false),
    ];
    Sequences 12048 "pg_sequences" 12050 11 [
        ("schemaname", Oid::NAME, false), ("sequencename", Oid::NAME, false),
        ("sequenceowner", Oid::NAME, false), ("data_type", Oid::REGTYPE, false),
        ("start_value", Oid::INT8, false), ("min_value", Oid::INT8, false),
        ("max_value", Oid::INT8, false), ("increment_by", Oid::INT8, false),
        ("cycle", Oid::BOOL, false), ("cache_size", Oid::INT8, false),
        ("last_value", Oid::INT8, true),
    ];
    InfoSequences 13635 "sequences" 13637 13207 [
        ("sequence_catalog", Oid::NAME, false), ("sequence_schema", Oid::NAME, false),
        ("sequence_name", Oid::NAME, false), ("data_type", Oid::TEXT, false),
        ("numeric_precision", Oid::INT4, false), ("numeric_precision_radix", Oid::INT4, false),
        ("numeric_scale", Oid::INT4, false), ("start_value", Oid::TEXT, false),
        ("minimum_value", Oid::TEXT, false), ("maximum_value", Oid::TEXT, false),
        ("increment", Oid::TEXT, false), ("cycle_option", Oid::TEXT, false),
    ];
    InfoApplicableRoles 14219 "applicable_roles" 14221 13207 [
        ("grantee", Oid::NAME, false), ("role_name", Oid::NAME, false), ("is_grantable", Oid::TEXT, false),
    ];
    InfoEnabledRoles 14308 "enabled_roles" 14310 13207 [
        ("role_name", Oid::NAME, false),
    ];
    InfoTablePrivileges 14400 "table_privileges" 14402 13207 [
        ("grantor", Oid::NAME, false), ("grantee", Oid::NAME, false),
        ("table_catalog", Oid::NAME, false), ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false), ("privilege_type", Oid::TEXT, false),
        ("is_grantable", Oid::TEXT, false), ("with_hierarchy", Oid::TEXT, false),
    ];
    InfoTables 13674 "tables" 13676 13207 [
        ("table_catalog", Oid::NAME, false),
        ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false),
        ("table_type", Oid::TEXT, false),
        ("is_insertable_into", Oid::TEXT, false),
    ];
    InfoTriggers 13689 "triggers" 13691 13207 [
        ("trigger_catalog", Oid::NAME, false), ("trigger_schema", Oid::NAME, false),
        ("trigger_name", Oid::NAME, false), ("event_manipulation", Oid::TEXT, false),
        ("event_object_catalog", Oid::NAME, false), ("event_object_schema", Oid::NAME, false),
        ("event_object_table", Oid::NAME, false), ("action_order", Oid::INT4, false),
        ("action_condition", Oid::TEXT, true), ("action_statement", Oid::TEXT, false),
        ("action_orientation", Oid::TEXT, false), ("action_timing", Oid::TEXT, false),
        ("action_reference_old_table", Oid::NAME, true), ("action_reference_new_table", Oid::NAME, true),
        ("action_reference_old_row", Oid::NAME, true), ("action_reference_new_row", Oid::NAME, true),
        ("created", Oid::TIMESTAMPTZ, true),
    ];
    InfoViews 13732 "views" 13734 13207 [
        ("table_catalog", Oid::NAME, false),
        ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false),
        ("view_definition", Oid::TEXT, true),
        ("check_option", Oid::TEXT, false),
        ("is_updatable", Oid::TEXT, false),
        ("is_insertable_into", Oid::TEXT, false),
        ("is_trigger_updatable", Oid::TEXT, false),
        ("is_trigger_deletable", Oid::TEXT, false),
        ("is_trigger_insertable_into", Oid::TEXT, false),
    ];
    InfoColumnColumnUsage 13525 "column_column_usage" 13527 13207 [
        ("table_catalog", Oid::NAME, false),
        ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false),
        ("column_name", Oid::NAME, false),
        ("dependent_column", Oid::NAME, false),
    ];
    InfoColumns 13545 "columns" 13547 13207 [
        ("table_catalog", Oid::NAME, false),
        ("table_schema", Oid::NAME, false),
        ("table_name", Oid::NAME, false),
        ("column_name", Oid::NAME, false),
        ("ordinal_position", Oid::INT4, false),
        ("column_default", Oid::TEXT, true),
        ("is_nullable", Oid::TEXT, false),
        ("data_type", Oid::TEXT, false),
        ("character_maximum_length", Oid::INT4, true),
        ("numeric_precision", Oid::INT4, true),
        ("numeric_scale", Oid::INT4, true),
        ("udt_catalog", Oid::NAME, false),
        ("udt_schema", Oid::NAME, false),
        ("udt_name", Oid::NAME, false),
        ("is_identity", Oid::TEXT, false),
        ("identity_generation", Oid::TEXT, true),
        ("identity_start", Oid::TEXT, true),
        ("identity_increment", Oid::TEXT, true),
        ("identity_maximum", Oid::TEXT, true),
        ("identity_minimum", Oid::TEXT, true),
        ("identity_cycle", Oid::TEXT, false),
        ("is_generated", Oid::TEXT, false),
        ("generation_expression", Oid::TEXT, true),
        ("is_updatable", Oid::TEXT, false),
    ];
}

pub(crate) const RETURN: &str = "_RETURN";

impl Rewrite {
    pub(crate) fn view_kind(&self, reader: Reader<'_>) -> Result<&'static str> {
        Ok(match reader.require::<Class>(self.ev_class)?.relkind.as_str() {
            "v" => "view",
            _ => return Err(Error::InvalidCatalog),
        })
    }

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
        let ty = target.sql_type.clone().ok_or(Error::UnsupportedView)?;
        let name = std::str::from_utf8(&target.display_name).map_err(|_| Error::InvalidCatalog)?;
        if ty.builtin().is_none() {
            return Self::view_column(rel, position, name, ty);
        }
        Self::computed(rel, position, name, ty)
    }

    pub(crate) fn computed(rel: Oid, position: usize, name: &str, ty: sql_types::SqlType) -> Result<Self> {
        if ty.builtin().is_none_or(|t| t.pseudo()) {
            return Err(Error::UnsupportedView);
        }
        Self::view_column(rel, position, name, ty)
    }

    pub(crate) fn view_column(rel: Oid, position: usize, name: &str, ty: SqlType) -> Result<Self> {
        check_name(name)?;
        let attnum = i64::from(i16::try_from(position + 1)?);
        Ok(Self {
            _key: (i64::from(rel) << 16) | attnum,
            attrelid: rel,
            attnum,
            attname: name.into(),
            atttypid: ty.oid(),
            atttypmod: ty.typmod().into(),
            attcollation: ty.collation_oid(),
            attlen: ty.builtin().map_or(-1, |t| i64::from(t.len_bytes())),
            attalign: ty.base_type().builtin().map_or(if ty.is_composite() { "d" } else { "i" }, Oid::alignment).into(),
            attstorage: ty.builtin().map_or(if ty.is_composite() { "x" } else { "p" }, |t| t.storage()).into(),
            attcompression: String::new(),
            attstattarget: None,
            attoptions: None,
            attfdwoptions: None,
            attacl: None,
            attnotnull: 0,
            atthasdef: 0,
            atthasmissing: 0,
            attmissingval: None,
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
    pub(crate) fn view_default(self, field: &Attribute) -> Result<Option<query::Expr>> {
        if field.atthasdef == 0 {
            return Ok(None);
        }
        let d = self.lookup::<DefaultExpr>(Oid(2656), &pair(field.attrelid, field.attnum))?
            .ok_or(Error::InvalidCatalog)?;
        query::codec::decode_default(d.adbin.as_bytes(), &self.resolver())
            .map(Some).map_err(|_| Error::InvalidCatalog)
    }

    pub(crate) fn select_rule(self, class: &Class) -> Result<Rewrite> {
        self.rewrite_rule(class.oid, RETURN)?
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

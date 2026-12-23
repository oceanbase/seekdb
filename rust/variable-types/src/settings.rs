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

use crate::TimeZone;
use charset::{CharacterSet, TextCollation};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Dynamic,
    Restart,
    Bootstrap,
    SessionDefault,
    ReadOnly,
}

struct Definition {
    key: Key,
    name: &'static str,
    mode: Mode,
    default: Value,
    kind: Kind,
    description: &'static str,
    report: bool,
    unit: Option<&'static str>,
}

macro_rules! settings {
    (@unit) => { None };
    (@unit $unit:literal) => { Some($unit) };
    ($($key:ident => $name:ident $(.$suffix:ident)?: $mode:ident, $ty:ident($value:expr) $({ $($field:ident: $arg:expr),+ })?, $description:literal $(, report = $report:literal)? $(, unit = $unit:literal)?;)+) => {
        #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
        pub enum Key { $($key,)+ }

        static CATALOG: &[Definition] = &[$(Definition {
            key: Key::$key,
            description: $description,
            report: false $(|| $report)?,
            unit: settings!(@unit $($unit)?),
            name: concat!(stringify!($name) $(, ".", stringify!($suffix))?),
            mode: Mode::$mode,
            default: Value::$ty($value),
            kind: Kind::$ty $({ $($field: $arg),+ })?,
        },)+];

        const _: () = validate(CATALOG);
    };
}

const fn validate(entries: &[Definition]) {
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        if i > 0 {
            let a = entries[i - 1].name.as_bytes();
            let b = entry.name.as_bytes();
            let mut j = 0;
            while j < a.len() && j < b.len() && a[j] == b[j] {
                j += 1;
            }
            assert!(
                j < b.len() && (j == a.len() || a[j] < b[j]),
                "setting names must be unique and sorted"
            );
        }
        if let (Kind::Integer { min, max, .. }, Value::Integer(value)) =
            (&entry.kind, &entry.default)
        {
            assert!(
                *min <= *value && *value <= *max,
                "default outside setting range"
            );
        }
        i += 1;
    }
}

settings! {
    AllowInPlaceTablespaces => allow_in_place_tablespaces: SessionDefault, Bool(false), "allow tablespaces inside the data directory";
    AllowSystemTableMods => allow_system_table_mods: ReadOnly, Bool(false), "allow direct system catalog modifications";
    ApplicationName => application_name: SessionDefault, Text(Cow::Borrowed("")), "application name", report = true;
    Autocommit => autocommit: SessionDefault, Bool(true), "commit each statement automatically";
    BlockSize => block_size: ReadOnly, Integer(8192) { min: 8192, max: 8192, bytes: false }, "size of a PostgreSQL heap block";
    ByteaOutput => bytea_output: SessionDefault, Text(Cow::Borrowed("hex")), "format for bytea output";
    CharacterSetClient => character_set_client: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set client";
    CharacterSetConnection => character_set_connection: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set connection";
    CharacterSetDatabase => character_set_database: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set database";
    CharacterSetFilesystem => character_set_filesystem: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set filesystem";
    CharacterSetResults => character_set_results: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set results";
    CharacterSetServer => character_set_server: SessionDefault, Charset(Some(CharacterSet::Utf8mb4)), "character set server";
    CharacterSetSystem => character_set_system: ReadOnly, Charset(Some(CharacterSet::Utf8mb4)), "character set system";
    CheckFunctionBodies => check_function_bodies: SessionDefault, Bool(true), "validate function definitions at creation";
    ClientEncoding => client_encoding: SessionDefault, Text(Cow::Borrowed("UTF8")), "client character encoding", report = true;
    ClientMinMessages => client_min_messages: SessionDefault, Text(Cow::Borrowed("notice")), "minimum severity sent to the client";
    CollationConnection => collation_connection: SessionDefault, Collation(TextCollation::DEFAULT), "collation connection";
    CollationDatabase => collation_database: SessionDefault, Collation(TextCollation::DEFAULT), "collation database";
    CollationServer => collation_server: SessionDefault, Collation(TextCollation::DEFAULT), "collation server";
    ComputeQueryId => compute_query_id: SessionDefault, Text(Cow::Borrowed("auto")), "compute identifiers for statements";
    ConstraintExclusion => constraint_exclusion: SessionDefault, Text(Cow::Borrowed("partition")), "exclude scans contradicted by validated constraints";
    DataDirectory => data_directory: Bootstrap, Text(Cow::Borrowed("store")), "data directory for the instance";
    DateStyle => datestyle: SessionDefault, Text(Cow::Borrowed("ISO, MDY")), "date format and field order", report = true;
    DebugParallelQuery => debug_parallel_query: SessionDefault, Text(Cow::Borrowed("off")), "parallel query testing mode";
    DefaultCollationForUtf8mb4 => default_collation_for_utf8mb4: SessionDefault, Collation(TextCollation::DEFAULT), "default collation for utf8mb4";
    DefaultStatisticsTarget => default_statistics_target: SessionDefault, Integer(100) { min: 1, max: 10000, bytes: false }, "default number of statistics entries per column";
    DefaultTextSearchConfig => default_text_search_config: SessionDefault, Text(Cow::Borrowed("pg_catalog.english")), "default text search configuration";
    DefaultToastCompression => default_toast_compression: SessionDefault, Text(Cow::Borrowed("pglz")), "compression method for new values";
    DefaultDeferrable => default_transaction_deferrable: SessionDefault, Bool(false), "defer snapshot acquisition in new serializable read-only transactions";
    DefaultIsolation => default_transaction_isolation: SessionDefault, Isolation(Isolation::ReadCommitted), "isolation level for new transactions";
    DefaultReadOnly => default_transaction_read_only: SessionDefault, Bool(false), "read-only default for new transactions", report = true;
    DefaultWithOids => default_with_oids: SessionDefault, Bool(false), "legacy default for table OIDs";
    EnableBitmapscan => enable_bitmapscan: SessionDefault, Bool(true), "enable bitmap scan plans";
    EnableEagerAggregate => enable_eager_aggregate: SessionDefault, Bool(true), "enable aggregation before joins";
    EnableHashagg => enable_hashagg: SessionDefault, Bool(true), "enable hashed aggregation plans";
    EnableHashjoin => enable_hashjoin: SessionDefault, Bool(true), "enable hash join plans";
    EnableIncrementalSort => enable_incremental_sort: SessionDefault, Bool(true), "enable incremental sort plans";
    EnableIndexonlyscan => enable_indexonlyscan: SessionDefault, Bool(true), "enable index-only scan plans";
    EnableIndexscan => enable_indexscan: SessionDefault, Bool(true), "enable index scan plans";
    EnableMemoize => enable_memoize: SessionDefault, Bool(true), "enable memoization of parameterized scans";
    EnableMergejoin => enable_mergejoin: SessionDefault, Bool(true), "enable merge join plans";
    EnableNestloop => enable_nestloop: SessionDefault, Bool(true), "enable nested-loop join plans";
    EnablePartitionwiseAggregate => enable_partitionwise_aggregate: SessionDefault, Bool(false), "enable partitionwise aggregation and grouping";
    EnablePartitionwiseJoin => enable_partitionwise_join: SessionDefault, Bool(false), "enable partitionwise join";
    EnablePresortedAggregate => enable_presorted_aggregate: SessionDefault, Bool(true), "enable plans providing presorted aggregate input";
    EnableSeqscan => enable_seqscan: SessionDefault, Bool(true), "enable sequential scan plans";
    EnableSort => enable_sort: SessionDefault, Bool(true), "enable explicit sort steps";
    ExtraFloatDigits => extra_float_digits: SessionDefault, Signed(1), "adjust the number of digits displayed for floating-point values";
    FromCollapseLimit => from_collapse_limit: SessionDefault, Integer(8) { min: 1, max: i32::MAX as u64, bytes: false }, "Sets the FROM-list size beyond which subqueries are not collapsed.";
    Geqo => geqo: SessionDefault, Bool(true), "Enables genetic query optimization.";
    GeqoThreshold => geqo_threshold: SessionDefault, Integer(12) { min: 2, max: i32::MAX as u64, bytes: false }, "Sets the threshold of FROM items beyond which GEQO is used.";
    IntegerDatetimes => integer_datetimes: ReadOnly, Bool(true), "integer date and time storage", report = true;
    IntervalStyle => intervalstyle: SessionDefault, Text(Cow::Borrowed("postgres")), "interval display format", report = true;
    Ipv6 => ipv6: Restart, Bool(false), "listen on IPv6 only";
    IsSuperuser => is_superuser: ReadOnly, Bool(true), "session superuser status", report = true;
    Jit => jit: SessionDefault, Bool(false), "allow JIT compilation when a provider is available";
    JitAboveCost => jit_above_cost: SessionDefault, Text(Cow::Borrowed("100000")), "minimum plan cost for JIT compilation";
    JoinCollapseLimit => join_collapse_limit: SessionDefault, Integer(8) { min: 1, max: i32::MAX as u64, bytes: false }, "Sets the FROM-list size beyond which JOIN constructs are not flattened.";
    LcNumeric => lc_numeric: SessionDefault, Text(Cow::Borrowed("C")), "locale for numeric formatting";
    LoCompatPrivileges => lo_compat_privileges: SessionDefault, Bool(false), "legacy large object access checks";
    LockTimeout => lock_timeout: SessionDefault, Integer(0) { min: 0, max: i32::MAX as u64, bytes: false }, "maximum time for an individual lock wait", unit = "ms";
    LogMinMessages => log_min_messages: SessionDefault, Text(Cow::Borrowed("warning")), "minimum server log severity by process type";
    MaintenanceIntervalMs => maintenance_interval_ms: Dynamic, Integer(10_000) { min: 1, max: 86_400_000, bytes: false }, "storage maintenance interval in milliseconds";
    MaintenanceWorkers => maintenance_workers: Dynamic, Integer(4) { min: 1, max: 64, bytes: false }, "number of storage maintenance workers";
    MaxParallelWorkersPerGather => max_parallel_workers_per_gather: SessionDefault, Integer(2) { min: 0, max: 1024, bytes: false }, "maximum parallel workers per gather";
    MaxPreparedTransactions => max_prepared_transactions: ReadOnly, Integer(0) { min: 0, max: 0, bytes: false }, "maximum number of transactions that can be prepared simultaneously";
    MaxStackDepth => max_stack_depth: SessionDefault, Integer(2048) { min: 100, max: i32::MAX as u64, bytes: false }, "maximum stack depth for nested operations", unit = "kB";
    MaxSyslogFileCount => max_syslog_file_count: Restart, Integer(2) { min: 0, max: u64::MAX, bytes: false }, "maximum number of server log files";
    MaxSyslogFileSize => max_syslog_file_size: Restart, Integer(256 << 20) { min: 1, max: u64::MAX, bytes: true }, "maximum server log file size in bytes";
    MinParallelIndexScanSize => min_parallel_index_scan_size: SessionDefault, Integer(64) { min: 0, max: i32::MAX as u64, bytes: false }, "minimum index size for a parallel scan", unit = "8kB";
    MinParallelTableScanSize => min_parallel_table_scan_size: SessionDefault, Integer(1024) { min: 0, max: i32::MAX as u64, bytes: false }, "minimum table size for a parallel scan", unit = "8kB";
    NcharacterSetConnection => ncharacter_set_connection: SessionDefault, Charset(None), "ncharacter set connection";
    QueryTimeout => ob_query_timeout: SessionDefault, Integer(10_000_000) { min: 1, max: i64::MAX as u64, bytes: false }, "query timeout in microseconds";
    TransactionLockTimeout => ob_trx_lock_timeout: SessionDefault, Signed(-1), "transaction lock timeout in microseconds";
    TransactionTimeout => ob_trx_timeout: SessionDefault, Signed(86_400_000_000), "transaction timeout in microseconds";
    ParallelLeaderParticipation => parallel_leader_participation: SessionDefault, Bool(true), "allow the gather leader to participate in parallel scans";
    ParallelSetupCost => parallel_setup_cost: SessionDefault, Text(Cow::Borrowed("1000")), "cost of starting a parallel query";
    ParallelTupleCost => parallel_tuple_cost: SessionDefault, Text(Cow::Borrowed("0.1")), "cost of transferring a tuple from a worker";
    PlanCacheMode => plan_cache_mode: SessionDefault, Text(Cow::Borrowed("auto")), "select generic or custom plans for prepared statements";
    PlpgsqlCheckAsserts => plpgsql.check_asserts: SessionDefault, Bool(true), "check PL/pgSQL assertions";
    PlpgsqlExtraErrors => plpgsql.extra_errors: SessionDefault, Text(Cow::Borrowed("none")), "PL/pgSQL extra error checks";
    PlpgsqlExtraWarnings => plpgsql.extra_warnings: SessionDefault, Text(Cow::Borrowed("none")), "PL/pgSQL extra warning checks";
    PlpgsqlPrintStrictParams => plpgsql.print_strict_params: SessionDefault, Bool(false), "show PL/pgSQL parameters on STRICT violations";
    PlpgsqlVariableConflict => plpgsql.variable_conflict: SessionDefault, Text(Cow::Borrowed("error")), "resolve conflicting PL/pgSQL and SQL names";
    Port => port: Restart, Integer(5432) { min: 1, max: 65535, bytes: false }, "PostgreSQL port";
    RestrictNonsystemRelationKind => restrict_nonsystem_relation_kind: SessionDefault, Text(Cow::Borrowed("")), "restrict access to non-system views and foreign tables";
    Role => role: ReadOnly, Text(Cow::Borrowed("none")), "active role";
    SearchPath => search_path: SessionDefault, Text(Cow::Borrowed(r#""$user", public"#)), "schema search order";
    ServerEncoding => server_encoding: ReadOnly, Text(Cow::Borrowed("UTF8")), "database encoding", report = true;
    ServerVersion => server_version: ReadOnly, Text(Cow::Borrowed("19.0 (seekdb)")), "PostgreSQL compatibility version", report = true;
    ServerVersionNum => server_version_num: ReadOnly, Integer(190000) { min: 190000, max: 190000, bytes: false }, "numeric PostgreSQL compatibility version";
    SessionAuthorization => session_authorization: ReadOnly, Text(Cow::Borrowed("root")), "login role", report = true;
    SessionReplicationRole => session_replication_role: SessionDefault, Text(Cow::Borrowed("origin")), "control firing of replication-related triggers and rules";
    StandardStrings => standard_conforming_strings: SessionDefault, Bool(true), "treat backslashes literally in ordinary SQL strings", report = true;
    StatementTimeout => statement_timeout: SessionDefault, Integer(0) { min: 0, max: i32::MAX as u64, bytes: false }, "statement execution deadline", unit = "ms";
    SynchronousCommit => synchronous_commit: SessionDefault, Text(Cow::Borrowed("on")), "allow deferred group submission when off";
    SyslogLevel => syslog_level: Dynamic, Text(Cow::Borrowed("INFO")), "server log level";
    TempBuffers => temp_buffers: SessionDefault, Integer(1024) { min: 100, max: i32::MAX as u64, bytes: false }, "maximum number of local buffers for temporary tables", unit = "8kB";
    TimeZone => timezone: SessionDefault, TimeZone(TimeZone::DEFAULT), "session time zone (name, hours east or POSIX offset)", report = true;
    TrackActivities => track_activities: SessionDefault, Bool(true), "report backend query activity";
    TransactionDeferrable => transaction_deferrable: SessionDefault, Bool(false), "whether the current transaction is deferrable";
    TransactionIsolation => transaction_isolation: SessionDefault, Isolation(Isolation::ReadCommitted), "transaction isolation level";
    TransactionReadOnly => transaction_read_only: SessionDefault, Bool(false), "start transactions in read-only mode";
    VacuumCostDelay => vacuum_cost_delay: SessionDefault, Text(Cow::Borrowed("0")), "maintenance cost delay in milliseconds", unit = "ms";
    VacuumCostLimit => vacuum_cost_limit: SessionDefault, Integer(200) { min: 1, max: 10000, bytes: false }, "maintenance cost before sleeping";
    Version => version: ReadOnly, Text(Cow::Borrowed("8.0.0-seekdb")), "server version";
    VersionComment => version_comment: ReadOnly, Text(Cow::Borrowed("SeekDB")), "server version description";
    WorkMem => work_mem: SessionDefault, Integer(4096) { min: 64, max: i32::MAX as u64, bytes: false }, "memory target per sort before spilling row data", unit = "kB";
}

impl Key {
    pub fn all() -> impl Iterator<Item = Self> {
        CATALOG.iter().map(|definition| definition.key)
    }

    /// Obsolete parameters accepted by name are omitted from SHOW ALL and pg_settings.
    pub fn listed() -> impl Iterator<Item = Self> {
        Self::all().filter(|key| *key != Self::DefaultWithOids)
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        CATALOG
            .binary_search_by(|entry| {
                entry
                    .name
                    .bytes()
                    .cmp(name.iter().map(u8::to_ascii_lowercase))
            })
            .ok()
            .map(|index| CATALOG[index].key)
    }

    fn definition(self) -> &'static Definition {
        &CATALOG[self as usize]
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::TimeZone => "TimeZone",
            Self::DateStyle => "DateStyle",
            Self::IntervalStyle => "IntervalStyle",
            _ => self.definition().name,
        }
    }

    pub fn category(self) -> &'static str {
        use Key::*;
        match self {
            AllowInPlaceTablespaces | AllowSystemTableMods | DebugParallelQuery => "Developer Options",
            ApplicationName => "Reporting and Logging / What to Log",
            BlockSize | IntegerDatetimes | ServerEncoding | ServerVersion | ServerVersionNum => "Preset Options",
            ByteaOutput | CheckFunctionBodies | ClientMinMessages | DefaultToastCompression |
                DefaultDeferrable | DefaultIsolation | DefaultReadOnly | LockTimeout |
                RestrictNonsystemRelationKind | SearchPath | SessionReplicationRole |
                StatementTimeout | TransactionDeferrable | TransactionIsolation |
                TransactionReadOnly => "Client Connection Defaults / Statement Behavior",
            ClientEncoding | DateStyle | DefaultTextSearchConfig | ExtraFloatDigits |
                IntervalStyle | LcNumeric | TimeZone => "Client Connection Defaults / Locale and Formatting",
            ComputeQueryId => "Statistics / Monitoring",
            ConstraintExclusion | DefaultStatisticsTarget | FromCollapseLimit | Jit |
                JoinCollapseLimit | PlanCacheMode => "Query Tuning / Other Planner Options",
            DataDirectory => "File Locations",
            EnableBitmapscan | EnableEagerAggregate | EnableHashagg | EnableHashjoin |
                EnableIncrementalSort | EnableIndexonlyscan | EnableIndexscan | EnableMemoize |
                EnableMergejoin | EnableNestloop | EnablePartitionwiseAggregate |
                EnablePartitionwiseJoin | EnablePresortedAggregate | EnableSeqscan | EnableSort => "Query Tuning / Planner Method Configuration",
            Geqo | GeqoThreshold => "Query Tuning / Genetic Query Optimizer",
            JitAboveCost | MinParallelIndexScanSize | MinParallelTableScanSize |
                ParallelSetupCost | ParallelTupleCost => "Query Tuning / Planner Cost Constants",
            LoCompatPrivileges | StandardStrings => "Version and Platform Compatibility / Previous PostgreSQL Versions",
            LogMinMessages => "Reporting and Logging / When to Log",
            MaxParallelWorkersPerGather | ParallelLeaderParticipation => "Resource Usage / Worker Processes",
            MaxPreparedTransactions | MaxStackDepth | TempBuffers | WorkMem => "Resource Usage / Memory",
            Port => "Connections and Authentication / Connection Settings",
            SynchronousCommit => "Write-Ahead Log / Settings",
            TrackActivities => "Statistics / Cumulative Query and Index Statistics",
            VacuumCostDelay | VacuumCostLimit => "Vacuuming / Cost-Based Vacuum Delay",
            _ => "Other",
        }
    }

    pub fn flags(self) -> &'static [&'static str] {
        use Key::*;
        match self {
            AllowInPlaceTablespaces | AllowSystemTableMods | ApplicationName | BlockSize |
                IntegerDatetimes | RestrictNonsystemRelationKind | ServerEncoding |
                ServerVersion | ServerVersionNum | StandardStrings => &["NOT_IN_SAMPLE"],
            ConstraintExclusion | EnableBitmapscan | EnableEagerAggregate | EnableHashagg |
                EnableHashjoin | EnableIncrementalSort | EnableIndexonlyscan | EnableIndexscan |
                EnableMemoize | EnableMergejoin | EnableNestloop | EnablePartitionwiseAggregate
                | EnablePartitionwiseJoin | EnablePresortedAggregate | EnableSeqscan |
                EnableSort | FromCollapseLimit | Geqo | GeqoThreshold | Jit | JitAboveCost |
                JoinCollapseLimit | MaxParallelWorkersPerGather | MinParallelIndexScanSize |
                MinParallelTableScanSize | ParallelLeaderParticipation | ParallelSetupCost |
                ParallelTupleCost | PlanCacheMode | SearchPath | TempBuffers | WorkMem => &["EXPLAIN"],
            DebugParallelQuery => &["EXPLAIN", "NOT_IN_SAMPLE"],
            TransactionDeferrable | TransactionIsolation | TransactionReadOnly => &["NO_RESET", "NO_RESET_ALL", "NOT_IN_SAMPLE"],
            _ => &[],
        }
    }

    pub fn report(self) -> bool {
        self.definition().report
    }

    pub fn unit(self) -> Option<&'static str> {
        self.definition().unit
    }

    pub fn raw(self, value: &Value) -> String {
        match value {
            Value::Text(ms) if self == Self::VacuumCostDelay => ms.to_string(),
            Value::Integer(_) => value.to_string(),
            _ => self.show(value),
        }
    }

    pub fn description(self) -> &'static str {
        self.definition().description
    }

    pub fn session(self) -> bool {
        self.definition().mode == Mode::SessionDefault
    }

    pub fn is_collation(self) -> bool {
        matches!(self.definition().kind, Kind::Collation)
    }

    pub fn superuser_only(self) -> bool {
        matches!(self, Self::LoCompatPrivileges | Self::SessionReplicationRole | Self::AllowInPlaceTablespaces
            | Self::ComputeQueryId | Self::TrackActivities | Self::LogMinMessages)
    }

    pub fn context(self) -> &'static str {
        if self.superuser_only() { return "superuser"; }
        match self.definition().mode {
            Mode::ReadOnly => "internal",
            Mode::Bootstrap | Mode::Restart => "postmaster",
            Mode::Dynamic => "sighup",
            Mode::SessionDefault => "user",
        }
    }

    pub fn vartype(self) -> &'static str {
        match self.definition().kind {
            Kind::Bool => "bool",
            Kind::Signed | Kind::Integer { .. } => "integer",
            Kind::Isolation | Kind::Charset | Kind::Collation => "enum",
            Kind::Text if matches!(self, Self::JitAboveCost | Self::ParallelSetupCost | Self::ParallelTupleCost | Self::VacuumCostDelay) => "real",
            Kind::Text if self.choices().is_some() => "enum",
            Kind::Text | Kind::TimeZone => "string",
        }
    }

    pub fn bounds(self) -> Option<(i128, i128)> {
        match self.definition().kind {
            Kind::Text if self == Self::VacuumCostDelay => Some((0, 100)),
            Kind::Integer { min, max, .. } => Some((min.into(), max.into())),
            Kind::Signed if self == Self::ExtraFloatDigits => Some((-15, 3)),
            Kind::Signed => Some((i64::MIN.into(), i64::MAX.into())),
            _ => None,
        }
    }

    pub fn choices(self) -> Option<&'static [&'static str]> {
        match self {
            Self::DefaultIsolation | Self::TransactionIsolation => Some(&["read committed", "repeatable read", "serializable"]),
            Self::PlpgsqlVariableConflict => Some(&["error", "use_variable", "use_column"]),
            Self::ClientMinMessages => Some(&["debug5","debug4","debug3","debug2","debug1","log","notice","warning","error"]),
            Self::ComputeQueryId => Some(&["auto", "regress", "on", "off"]),
            Self::ConstraintExclusion => Some(&["on", "off", "partition"]),
            Self::DebugParallelQuery => Some(&["off", "on", "regress"]),
            Self::PlanCacheMode => Some(&["auto", "force_generic_plan", "force_custom_plan"]),
            Self::SessionReplicationRole => Some(&["origin", "replica", "local"]),
            Self::SynchronousCommit => Some(&["local", "remote_write", "remote_apply", "on", "off"]),
            Self::DefaultToastCompression => Some(&["pglz"]),
            Self::ByteaOutput => Some(&["escape", "hex"]),
            Self::IntervalStyle => Some(&["postgres", "postgres_verbose", "sql_standard", "iso_8601"]),
            _ => None,
        }
    }

    pub fn restart(self) -> bool {
        matches!(self.definition().mode, Mode::Restart | Mode::Bootstrap)
    }

    pub fn require_writable(self, startup: bool) -> io::Result<()> {
        if self.definition().mode == Mode::ReadOnly
            || (!startup && self.definition().mode == Mode::Bootstrap)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is read-only in this scope", self.name()),
            ));
        }
        Ok(())
    }

    pub fn default_value(self) -> &'static Value {
        &self.definition().default
    }

    pub fn show(self, value: &Value) -> String {
        match value {
            Value::Text(value) if self == Self::VacuumCostDelay => {
                let ms = value.parse::<f64>().expect("validated vacuum cost delay");
                if ms == 0.0 { return "0".into(); }
                if ms.fract() == 0.0 { return format!("{ms}ms"); }
                format!("{}us", ms * 1000.0)
            }
            Value::Integer(n) if self.unit() == Some("8kB") && *n != 0 => {
                Self::WorkMem.show(&Value::Integer(n * 8))
            }
            Value::Integer(n) if matches!(self, Self::WorkMem | Self::MaxStackDepth) => {
                for (scale, suffix) in [(1 << 30, "TB"), (1 << 20, "GB"), (1 << 10, "MB")] {
                    if n % scale == 0 {
                        return format!("{}{suffix}", n / scale);
                    }
                }
                format!("{n}kB")
            }
            Value::Integer(n) if self.unit() == Some("ms") && *n != 0 => {
                for (scale, suffix) in
                    [(86400000, "d"), (3600000, "h"), (60000, "min"), (1000, "s")]
                {
                    if n % scale == 0 {
                        return format!("{}{suffix}", n / scale);
                    }
                }
                format!("{n}ms")
            }
            Value::Bool(true) => "on".into(),
            Value::Bool(false) => "off".into(),
            Value::Isolation(i) => i.name().replace('-', " ").to_ascii_lowercase(),
            _ => value.to_string(),
        }
    }

    pub fn parse(self, text: &str) -> io::Result<Value> {
        self.parse_with(text, self.default_value())
    }

    pub(crate) fn parse_with(self, text: &str, current: &Value) -> io::Result<Value> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid value for {}", self.name()),
            )
        };
        if matches!(self, Self::JitAboveCost | Self::ParallelSetupCost | Self::ParallelTupleCost) {
            let min = if self == Self::JitAboveCost { -1.0 } else { 0.0 };
            let cost = text.parse::<f64>().map_err(|_| invalid())?;
            if !cost.is_finite() || cost < min { return Err(invalid()); }
            return Ok(Value::Text(Cow::Owned(cost.to_string())));
        }
        if matches!(self, Self::SynchronousCommit | Self::DebugParallelQuery) {
            let value = match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some("on"),
                "false" | "no" | "0" => Some("off"),
                _ => None,
            };
            if let Some(value) = value { return Ok(Value::Text(Cow::Borrowed(value))); }
        }
        if self == Self::LcNumeric {
            return match text {
                "C" | "POSIX" | "C.UTF-8" | "C.utf8" => Ok(Value::Text(Cow::Owned(text.into()))),
                _ => Err(invalid()),
            };
        }
        if self == Self::ExtraFloatDigits {
            let value = text.parse::<i64>().map_err(|_| invalid())?;
            if !(-15..=3).contains(&value) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    format!(r#"{value} is outside the valid range for parameter "extra_float_digits" (-15 .. 3)"#)));
            }
            return Ok(Value::Signed(value));
        }
        if matches!(self, Self::WorkMem | Self::MaxStackDepth) {
            let min = if self == Self::WorkMem { 64. } else { 100. };
            return parse_size(text, 1., min).map(Value::Integer).ok_or_else(invalid);
        }
        if self.unit() == Some("8kB") {
            return parse_size(text, 8., 0.).map(Value::Integer).ok_or_else(invalid);
        }
        if self == Self::LogMinMessages {
            return crate::log_level::parse(text).map(|s| Value::Text(Cow::Owned(s)))
                .map_err(|detail| io::Error::new(io::ErrorKind::InvalidInput, detail));
        }
        if self == Self::VacuumCostDelay {
            let ms = duration_millis(text, true).filter(|n| n.is_finite()).ok_or_else(|| io::Error::new(
                io::ErrorKind::InvalidInput, format!(r#"invalid value for parameter "{}": "{text}""#, self.name())))?;
            if !(0.0..=100.0).contains(&ms) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    format!(r#"{ms} ms is outside the valid range for parameter "{}" (0 ms .. 100 ms)"#, self.name())));
            }
            return Ok(Value::Text(Cow::Owned(ms.to_string())));
        }
        if self.unit() == Some("ms") {
            return parse_millis(text).map(Value::Integer).ok_or_else(invalid);
        }
        if matches!(self, Self::PlpgsqlExtraErrors | Self::PlpgsqlExtraWarnings) {
            let valid = |entry: &str| {
                let entry = entry.trim();
                let name = entry.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(entry);
                ["shadowed_variables", "too_many_rows", "strict_multi_assignment"]
                    .iter().any(|check| name.eq_ignore_ascii_case(check))
            };
            if !text.trim().is_empty() && !text.eq_ignore_ascii_case("all")
                && !text.eq_ignore_ascii_case("none") && !text.split(',').all(valid)
            {
                return Err(invalid());
            }
        }
        if self == Self::DefaultWithOids && Kind::Bool.parse(text) == Some(Value::Bool(true)) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "tables declared WITH OIDS are not supported"));
        }
        if self == Self::StandardStrings && self.definition().kind.parse(text) == Some(Value::Bool(false)) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "non-standard string literals are not supported"));
        }

        if self == Self::ComputeQueryId {
            if let Some(Value::Bool(enabled)) = Kind::Bool.parse(text) {
                return Ok(Value::Text(Cow::Borrowed(if enabled { "on" } else { "off" })));
            }
        }
        if let (Kind::Text, Some(choices)) = (&self.definition().kind, self.choices()) {
            return choices
                .iter()
                .copied()
                .find(|value| value.eq_ignore_ascii_case(text))
                .map(|value| Value::Text(Cow::Borrowed(value)))
                .ok_or_else(invalid);
        }
        if self == Self::DefaultTextSearchConfig {
            let lower = text.trim().to_ascii_lowercase();
            let name = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
            return match name {
                "english" => Ok(Value::Text(Cow::Borrowed("pg_catalog.english"))),
                "simple" => Ok(Value::Text(Cow::Borrowed("pg_catalog.simple"))),
                _ => Err(io::Error::new(io::ErrorKind::InvalidInput,
                    format!(r#"invalid value for parameter "{}": "{text}""#, self.name()))),
            };
        }
        if self == Self::ClientEncoding {
            return match text.to_ascii_uppercase().replace('-', "").as_str() {
                "UTF8" | "UNICODE" => Ok(Value::Text(Cow::Borrowed("UTF8"))),
                "LATIN1" | "ISO88591" => Ok(Value::Text(Cow::Borrowed("LATIN1"))),
                "EUCJP" | "EUC_JP" => Ok(Value::Text(Cow::Borrowed("EUC_JP"))),
                "EUCKR" | "EUC_KR" => Ok(Value::Text(Cow::Borrowed("EUC_KR"))),
                "GB18030" => Ok(Value::Text(Cow::Borrowed("GB18030"))),
                _ => Err(invalid()),
            };
        }
        if self == Self::DateStyle {
            let mut format = None;
            let mut order = None;
            for part in text.split(',').map(|s| s.trim().to_ascii_uppercase()) {
                match part.as_str() {
                    "ISO" | "SQL" | "GERMAN" | "POSTGRES" if format.is_none() => {
                        format = Some(part)
                    }
                    "MDY" | "DMY" | "YMD" if order.is_none() => order = Some(part),
                    label if order.is_none() && label.starts_with("EURO") => order = Some("DMY".into()),
                    label if order.is_none() && (label == "US" || label.starts_with("NONEURO")) => {
                        order = Some("MDY".into())
                    }
                    _ => return Err(invalid()),
                }
            }
            let Value::Text(current) = current else {
                return Err(invalid());
            };
            let (old_style, old_order) = current.split_once(", ").ok_or_else(invalid)?;
            let style = match format.as_deref() {
                Some("ISO") => "ISO",
                Some("GERMAN") => "German",
                Some("POSTGRES") => "Postgres",
                Some("SQL") => "SQL",
                _ => old_style,
            };
            let order = order
                .as_deref()
                .unwrap_or(if format.as_deref() == Some("GERMAN") {
                    "DMY"
                } else {
                    old_order
                });
            return Ok(Value::Text(Cow::Owned(format!("{style}, {order}"))));
        }
        if self == Self::RestrictNonsystemRelationKind && !text.trim().is_empty() {
            let names = crate::session::parse_path(text).ok_or_else(invalid)?;
            if !names.iter().all(|name| name.eq_ignore_ascii_case("view") || name.eq_ignore_ascii_case("foreign-table")) {
                return Err(invalid());
            }
        }
        if self == Self::SearchPath {
            crate::session::parse_path(text).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid search_path")
            })?;
        }
        if self == Self::ApplicationName {
            let name = text
                .bytes()
                .take(63)
                .map(|byte| {
                    if (32..127).contains(&byte) {
                        byte as char
                    } else {
                        '?'
                    }
                })
                .collect();
            return Ok(Value::Text(Cow::Owned(name)));
        }
        if self == Self::DataDirectory && text.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty data_directory",
            ));
        }
        if self == Self::SyslogLevel {
            text.parse::<logger::Filter>()?;
        }
        self.definition().kind.parse(text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid value for {}", self.name()),
            )
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Isolation {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadCommitted => "READ-COMMITTED",
            Self::RepeatableRead => "REPEATABLE-READ",
            Self::Serializable => "SERIALIZABLE",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Bool(bool),
    Signed(i64),
    Integer(u64),
    Charset(Option<CharacterSet>),
    Collation(TextCollation),
    Isolation(Isolation),
    TimeZone(TimeZone),
    Text(Cow<'static, str>),
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signed(value) => value.fmt(formatter),
            Self::Bool(value) => value.fmt(formatter),
            Self::Integer(value) => value.fmt(formatter),
            Self::Charset(None) => formatter.write_str("NULL"),
            Self::Charset(Some(charset)) => formatter.write_str(charset.sql_name()),
            Self::Collation(rule) => formatter.write_str(rule.sql_name()),
            Self::Isolation(value) => formatter.write_str(value.name()),
            Self::TimeZone(zone) => zone.fmt(formatter),
            Self::Text(value) => formatter.write_str(value),
        }
    }
}

fn parse_size(text: &str, unit_kb: f64, min: f64) -> Option<u64> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let amount = text[..end].parse::<f64>().ok()?;
    let scale = match text[end..].trim() {
        "B" => 1. / 1024.,
        "" => unit_kb,
        "kB" => 1.,
        "MB" => 1024.,
        "GB" => 1024. * 1024.,
        "TB" => 1024. * 1024. * 1024.,
        _ => return None,
    };
    let units = (amount * scale / unit_kb).round_ties_even();
    (min..=i32::MAX as f64).contains(&units).then_some(units as u64)
}

fn parse_millis(text: &str) -> Option<u64> {
    let millis = duration_millis(text, false)?.round_ties_even();
    (millis <= i32::MAX as f64).then_some(millis as u64)
}

fn duration_millis(text: &str, real: bool) -> Option<f64> {
    let text = text.trim();
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.' ||
        (real && matches!(c, '+' | '-' | 'e' | 'E')))).unwrap_or(text.len());
    let amount = text[..end].parse::<f64>().ok()?;
    let scale = match text[end..].trim() {
        "us" => 0.001,
        "" | "ms" => 1.,
        "s" => 1000.,
        "min" => 60000.,
        "h" => 3600000.,
        "d" => 86400000.,
        _ => return None,
    };
    Some(amount * scale)
}

const CAPACITY_UNITS: &[(&str, u64)] = &[
    ("", 1),
    ("b", 1),
    ("byte", 1),
    ("k", 1 << 10),
    ("kb", 1 << 10),
    ("m", 1 << 20),
    ("mb", 1 << 20),
    ("g", 1 << 30),
    ("gb", 1 << 30),
    ("t", 1 << 40),
    ("tb", 1 << 40),
    ("p", 1 << 50),
    ("pb", 1 << 50),
];

fn parse_capacity(text: &str) -> Option<u64> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(end);
    let amount = digits.parse::<u64>().ok()?;
    let (_, multiplier) = CAPACITY_UNITS
        .iter()
        .find(|(unit, _)| unit.eq_ignore_ascii_case(suffix))?;
    amount.checked_mul(*multiplier)
}

enum Kind {
    Bool,
    Signed,
    Integer { min: u64, max: u64, bytes: bool },
    Charset,
    Collation,
    Isolation,
    TimeZone,
    Text,
}

impl Kind {
    fn parse(&self, text: &str) -> Option<Value> {
        Some(match *self {
            Self::Bool => Value::Bool(match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => true,
                "false" | "no" | "off" | "0" => false,
                _ => return None,
            }),
            Self::Signed => Value::Signed(text.parse().ok()?),
            Self::Integer { min, max, bytes } => {
                let value = if bytes {
                    parse_capacity(text)?
                } else {
                    text.parse().ok()?
                };
                Value::Integer((min..=max).contains(&value).then_some(value)?)
            }
            Self::Charset => Value::Charset(Some(CharacterSet::from_sql_name(text.as_bytes())?)),
            Self::Collation => Value::Collation(TextCollation::from_sql_name(text.as_bytes())?),
            Self::Isolation => {
                Value::Isolation(match text.to_ascii_uppercase().replace(' ', "-").as_str() {
                    "READ-COMMITTED" => Isolation::ReadCommitted,
                    "REPEATABLE-READ" => Isolation::RepeatableRead,
                    "SERIALIZABLE" => Isolation::Serializable,
                    _ => return None,
                })
            }
            Self::TimeZone => Value::TimeZone(TimeZone::parse(text)?),
            Self::Text => {
                if text.len() > 65535 || text.chars().any(char::is_control) {
                    return None;
                }
                Value::Text(Cow::Owned(text.to_owned()))
            }
        })
    }
}

#[derive(Clone, Default)]
pub struct Settings(BTreeMap<Key, Value>);

impl Settings {
    pub(crate) fn from_values(values: BTreeMap<Key, Value>) -> Self {
        Self(values)
    }

    pub fn get(&self, key: Key) -> &Value {
        self.find(key).unwrap_or_else(|| key.default_value())
    }

    pub(crate) fn find(&self, key: Key) -> Option<&Value> {
        self.0.get(&key)
    }

    pub fn boolean(&self, key: Key) -> bool {
        let Value::Bool(value) = self.get(key) else {
            panic!("{} is not boolean", key.name())
        };
        *value
    }

    pub fn integer(&self, key: Key) -> u64 {
        let Value::Integer(value) = self.get(key) else {
            panic!("{} is not an integer", key.name())
        };
        *value
    }

    pub fn text(&self, key: Key) -> &str {
        let Value::Text(value) = self.get(key) else {
            panic!("{} is not text", key.name());
        };
        value
    }

    pub fn isolation(&self) -> Isolation {
        let Value::Isolation(value) = self.get(Key::TransactionIsolation) else {
            unreachable!()
        };
        *value
    }

    pub fn port(&self) -> u16 {
        self.integer(Key::Port).try_into().expect("validated port")
    }

    pub fn socket_address(&self) -> SocketAddr {
        if self.boolean(Key::Ipv6) {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, self.port()))
        } else {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.port()))
        }
    }

    pub(crate) fn set(&mut self, key: Key, value: Value) {
        self.0.insert(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_debug_settings_have_canonical_enum_values_and_worker_limits() {
        let debug = Key::named(b"debug_parallel_query").unwrap();
        assert_eq!(debug.default_value().to_string(), "off");
        assert_eq!(debug.choices().unwrap(), &["off", "on", "regress"]);
        for (input, value) in [
            ("ON", "on"), ("true", "on"), ("yes", "on"), ("1", "on"),
            ("off", "off"), ("FALSE", "off"), ("no", "off"), ("0", "off"),
            ("ReGrEsS", "regress"),
        ] {
            assert_eq!(debug.parse(input).unwrap().to_string(), value);
        }
        assert!(debug.parse("reg").is_err());
        let workers = Key::named(b"max_parallel_workers_per_gather").unwrap();
        assert_eq!(workers.default_value(), &Value::Integer(2));
        assert_eq!(workers.parse("0").unwrap(), Value::Integer(0));
        assert_eq!(workers.parse("1024").unwrap(), Value::Integer(1024));
        assert!(workers.parse("1025").is_err());
        assert!(workers.parse("-1").is_err());
    }

    #[test]
    fn charset_settings_accept_names_and_reject_numeric_collations() {
        for key in Key::all() {
            if !matches!(key.definition().kind, Kind::Charset | Kind::Collation) {
                continue;
            }
            let default = key.default_value();
            if *default == Value::Charset(None) {
                assert_eq!(crate::Input::Null.parse(key).unwrap(), Value::Charset(None));
            } else {
                assert_eq!(key.parse(&default.to_string()).unwrap(), *default);
            }
            for input in [
                "binary",
                "63",
                "latin1",
                "8",
                "45",
                "46",
                "224",
                "utf8mb4_general_ci",
                "utf8mb4_unicode_ci",
                "utf8mb4_bin",
                "utf8mb4_name_case",
                "utf8_unicode_ci",
            ] {
                assert!(key.parse(input).is_err(), "{} accepted {input}", key.name());
            }
        }
        for name in ["utf8", "utf8mb3", "UTF8MB4"] {
            assert_eq!(
                Key::CharacterSetClient.parse(name).unwrap(),
                Value::Charset(Some(CharacterSet::Utf8mb4))
            );
        }
        for name in ["c", "C"] {
            assert_eq!(
                Key::CollationConnection.parse(name).unwrap(),
                Value::Collation(TextCollation::C)
            );
        }
        assert_eq!(crate::Input::Null.parse(Key::CharacterSetResults).unwrap(), Value::Charset(None));
    }
}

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

#[path = "lib.rs"]
mod components;
pub use components::*;
mod startup_telemetry;

use std::ffi::c_int;
use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use config::role_state::{Role, RoleState, StartupRecovery};
use config::startup::{self, Action, Options, ServerRole};
use sql_binding::native_client::{ConnectionId, SessionOverrides};
use sql_nio::platform_process::{
    configure_standalone_signals, local_utc_offset_seconds, open_embedded_client_lease,
    prepare_process_directory, publish_server_ready, system_identity, try_lock_embedded_client_lease,
    wait_for_shutdown_signal, InstanceLease,
};
use sql_nio::{
    native_socket_path, reload_native_listener, start_native_listener, stop_native_listener,
    CHARSET_UTF8MB4_GENERAL_CI,
};
use storage_io::ffi::{
    deadlock_history_schema, new_engine_runtime, run_persisted_ddl_recovery, CatalogJournalVersions,
    CatalogPublication, CatalogServices, EngineOptions, EngineRuntime, EngineSetting,
    LockedPrimaryCatalog, PrimaryCatalogBootstrap, ReplayRole, RuntimeConfiguration,
    StandbyBootstrapSource, StandbyReplayProgress, StartupCatalog, StartupVariable,
    StartupVariables, StorageReplayProfile, StorageRole, StorageStartupFacts,
};
use storage_io::{
    inspect_startup_layout, SchemaMaintenanceWorker, SchemaRefreshRequests, StandbyLogPoll,
    StartupMode,
};

const VERSION: &str = match option_env!("PRODUCT_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
const PID_PATH: &str = "run/seekdb.pid";
const DEADLOCK_HISTORY_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEADLOCK_HISTORY_CLEANUP_INTERVAL: Duration = Duration::from_secs(2 * 60 * 60);
const DEADLOCK_HISTORY_BATCH_SIZE: usize = 1024;
const DDL_RECOVERY_INTERVAL: Duration = Duration::from_secs(60);
const INVALID_CONFIGURATION: i32 = -4147;

#[derive(Clone, Copy)]
enum StandbyStartup {
    CatchUp { bootstrap_target: Option<u64> },
    ResumePromotion,
}

// Linux CRT calls this symbol from the same archive as the Rust service, so
// physical C++ code and the standalone process share one Rust runtime.
#[no_mangle]
pub extern "C" fn main() -> c_int {
    match run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("seekdb: {error}");
            1
        }
    }
}

fn run() -> Result<(), String> {
    let action = startup::parse(std::env::args_os().skip(1))
        .map_err(|error| format!("Failed to parse command line arguments: {error}"))?;
    let mut identity = build_identity().lines();
    let revision = identity.next().unwrap_or("unknown");
    let mut options = match action {
        Action::Version => {
            println!("seekdb (OceanBase seekdb {VERSION})\n");
            println!("REVISION: {revision}");
            println!("BUILD_BRANCH: {}", identity.next().unwrap_or("unknown"));
            println!("BUILD_TIME: redacted redacted");
            println!("BUILD_FLAGS: {}", identity.next().unwrap_or("unknown"));
            println!("BUILD_INFO: {}\n", identity.next().unwrap_or(""));
            println!("Copyright (c) 2011-present OceanBase Inc.\n");
            return Ok(());
        }
        Action::Help => {
            println!(
                "Usage: seekdb [--nodaemon] [--base-dir DIR] [--data-dir DIR] [--redo-dir DIR]\n\
                 Options: --port PORT, --use-ipv6, --embedded, --initialize, --log-level LEVEL,\n\
                 --parameter KEY=VALUE, --variable KEY=VALUE, --role PRIMARY|STANDBY, --version"
            );
            return Ok(());
        }
        Action::Start(options) => options,
    };
    let mut session_overrides = SessionOverrides::default();
    for (name, value) in std::mem::take(&mut options.variables) {
        if !session_overrides.set(&name, &value)? {
            options.variables.push((name, value));
        }
    }
    eprintln!("Starting seekdb (OceanBase seekdb {VERSION}) source revision {revision}.");
    configure_standalone_signals().map_err(|error| format!("configure signals: {error}"))?;
    prepare_process_directory(&options.base_dir).map_err(|error| {
        format!(
            "cannot prepare instance directory {}: {error}",
            options.base_dir.display()
        )
    })?;
    eprintln!(
        "Change working directory to base dir. path='{}'",
        options.base_dir.display()
    );
    eprintln!(
        "The log file is in the directory: '{}/'",
        options.base_dir.join("log").display()
    );

    let pid_path = Path::new(PID_PATH);
    let _instance = if options.foreground || options.initialize {
        InstanceLease::acquire(pid_path)
    } else {
        eprintln!("Starting as a daemon. Use --nodaemon to stay in the foreground.");
        // SAFETY: the process has not started any worker or opened the engine.
        unsafe { InstanceLease::acquire_detached(pid_path) }
    }
    .map_err(|error| format!("Failed to acquire the instance lock: {error}"))?;

    let embedded_client_lease = if options.embedded {
        Some(
            open_embedded_client_lease()
                .map_err(|error| format!("open embedded client lease: {error}"))?,
        )
    } else {
        None
    };
    let served = serve(
        options,
        revision,
        session_overrides,
        embedded_client_lease.as_ref(),
    );
    let log_status = logger::shutdown();
    if log_status != 0 {
        eprintln!("seekdb: logger shutdown failed: {log_status}");
    }
    served
}

fn serve(
    options: Options,
    revision: &str,
    session_overrides: SessionOverrides,
    embedded_client_lease: Option<&File>,
) -> Result<(), String> {
    table_access::lock_catalog::install_session_owner_liveness(ConnectionId::owns_lock)
        .map_err(|error| format!("install lock owner lookup: storage error {}", error.code()))?;
    let catalog_role = table_access::catalog::begin_catalog_role();
    let mut storage = new_engine_runtime();
    if storage.is_null() {
        return Err("allocate physical runtime".into());
    }
    let served = serve_with_storage(
        storage.pin_mut(),
        options,
        revision,
        session_overrides,
        embedded_client_lease,
    );
    drop(catalog_role);
    logger::set_option(logger::ASYNC, 0);
    logger::set_option(logger::STOPPED, 1);
    let closed = engine_status("close storage", storage.pin_mut().close());
    served.and(closed)
}

fn serve_with_storage(
    mut storage: Pin<&mut EngineRuntime>,
    mut options: Options,
    revision: &str,
    session_overrides: SessionOverrides,
    embedded_client_lease: Option<&File>,
) -> Result<(), String> {
    let initialize = options.initialize;
    let role = match options.role {
        Some(ServerRole::Primary) | None => StorageRole::Primary,
        Some(ServerRole::Standby) => StorageRole::Standby,
    };
    let overrides = std::mem::take(&mut options.variables);
    let base_dir = std::mem::take(&mut options.base_dir);
    configure_startup_log(&mut options, revision)?;
    let engine_options = engine_options(options);
    engine_status(
        "configure storage",
        storage.as_mut().configure(&engine_options, logger::start, configure_instance),
    )?;
    let facts = storage.startup_facts();
    let initialize_storage = needs_storage_initialization(&base_dir, &facts)?;
    let recovery = startup_recovery(role);
    if initialize_storage && !facts.standby_supported && recovery != StartupRecovery::Stable(Role::Primary) {
        return Err("binary without standby support cannot restore this server role (-4007)".into());
    }
    let bootstrap_source = if initialize_storage && matches!(
        recovery,
        StartupRecovery::Stable(Role::Standby) | StartupRecovery::CommitDemotion | StartupRecovery::ResumePromotion,
    ) {
        configured_standby_source()
            .map_err(|code| format!("validate standby bootstrap source: storage error {code}"))?
    } else {
        StandbyBootstrapSource::default()
    };
    let variables = startup_variables(revision, overrides)?;
    let schema_requests = SchemaRefreshRequests::default();
    let standby_log_poll = StandbyLogPoll::default();
    engine_status(
        "open storage",
        storage.as_mut().open(role, initialize_storage, &variables, prepare_log_output, &schema_requests, &standby_log_poll),
    )?;
    // SAFETY: The worker drops before the engine on early return and is joined
    // explicitly before normal shutdown.
    let schema_maintenance = unsafe {
        SchemaMaintenanceWorker::start(
            storage.as_ref().get_ref(),
            &schema_requests,
            schema_release_interval,
        )
    }
    .map_err(|error| format!("start schema maintenance: {error}"))?;
    let mut replay_profile = StorageReplayProfile {
        role: ReplayRole::Primary,
        resume_promotion: false,
    };
    engine_status(
        "recover storage",
        storage
            .as_mut()
            .recover(role, select_storage_replay_profile, &mut replay_profile),
    )?;
    let mut publication = CatalogPublication {
        has_standby_target: false,
        standby_target: 0,
        initialized_during_bootstrap: false,
    };
    engine_status(
        "publish system catalog",
        storage
            .as_mut()
            .publish_catalog(
                &variables,
                role,
                publish_startup_catalog,
                &bootstrap_source,
                &mut publication,
            ),
    )?;

    let standby = (replay_profile.role == ReplayRole::Standby && embedded_client_lease.is_none())
        .then_some(if replay_profile.resume_promotion {
            StandbyStartup::ResumePromotion
        } else {
            StandbyStartup::CatchUp {
                bootstrap_target: publication.has_standby_target.then_some(publication.standby_target),
            }
        });
    let served = (|| {
        if let Some(startup) = standby {
            if !schema_requests.start_standby_refresh() {
                return Err("start standby catalog refresh: worker unavailable".into());
            }
            if matches!(startup, StandbyStartup::CatchUp { .. }) {
                engine_status(
                    "attach standby WAL poll",
                    storage.as_mut().attach_standby_log_poll(),
                )?;
            }
        }
        start_service(
            storage.as_mut(),
            initialize,
            session_overrides,
            embedded_client_lease,
            standby,
            publication.initialized_during_bootstrap,
            (&schema_requests, &standby_log_poll),
        )
    })();
    let replication_stopped = standby_log_poll
        .stop()
        .then_some(())
        .ok_or_else(|| "standby log worker did not stop cleanly".to_owned());
    drop(schema_maintenance);
    stop_native_listener();
    served.and(replication_stopped)
}

fn select_storage_replay_profile(
    store: &local::Store,
    boot_role: StorageRole,
    standby_supported: bool,
    profile: &mut StorageReplayProfile,
) -> i32 {
    let recovery = startup_recovery(boot_role);
    if !standby_supported && recovery != StartupRecovery::Stable(Role::Primary) {
        eprintln!("seekdb: binary without standby support cannot restore this server role");
        return -4007; // OB_NOT_SUPPORTED
    }
    let (active, resume_promotion) = match recovery {
        StartupRecovery::Stable(active) => (active, false),
        StartupRecovery::CommitDemotion => {
            let store = match store.kv() {
                Ok(store) => store,
                Err(error) => return invalid_configuration(error),
            };
            if let Err(error) =
                config::config::update_server_role_state(store, RoleState::stable(Role::Standby))
            {
                return configuration_error(error);
            }
            (Role::Standby, false)
        }
        StartupRecovery::ResumePromotion => (Role::Standby, true),
    };
    *profile = StorageReplayProfile {
        role: match active {
            Role::Primary => ReplayRole::Primary,
            Role::Standby => ReplayRole::Standby,
            Role::Restore => ReplayRole::Restore,
        },
        resume_promotion,
    };
    0
}

fn startup_recovery(boot_role: StorageRole) -> StartupRecovery {
    config::config::server_role_state()
        .unwrap_or_else(|| RoleState::stable(boot_role_from_options(boot_role)))
        .startup_recovery()
}

fn boot_role_from_options(boot_role: StorageRole) -> Role {
    if boot_role == StorageRole::Standby {
        Role::Standby
    } else {
        Role::Primary
    }
}

fn publish_startup_catalog(
    boot_role: StorageRole,
    mut catalog: Pin<&mut StartupCatalog>,
    bootstrap_source: &StandbyBootstrapSource,
    publication: &mut CatalogPublication,
) -> i32 {
    let facts = catalog.facts();
    if !facts.standby_supported && boot_role != StorageRole::Primary {
        eprintln!("seekdb: standby role requires a standby-enabled binary");
        return -4007; // OB_NOT_SUPPORTED
    }
    if facts.needs_bootstrap {
        let store = match catalog.store().kv() {
            Ok(store) => store,
            Err(error) => return invalid_configuration(error),
        };
        let initial_role = RoleState::stable(boot_role_from_options(boot_role));
        if let Err(error) = config::config::update_server_role_state(store, initial_role) {
            return configuration_error(error);
        }
        let status = if facts.standby {
            copy_standby_catalog(catalog.as_mut(), bootstrap_source, publication)
        } else {
            let status = catalog.as_mut().activate_storage_role();
            if status != 0 {
                return status;
            }
            let status = initialize_primary_catalog(facts.empty_redo, catalog.as_mut().primary());
            publication.initialized_during_bootstrap = status == 0;
            status
        };
        if status != 0 {
            return status;
        }
    }

    let telemetry = startup_telemetry::report(catalog.store(), facts.embedded);
    if telemetry != 0 {
        eprintln!("seekdb: startup telemetry failed with storage error {telemetry}");
    }
    if !facts.needs_bootstrap || facts.standby {
        let status = catalog.as_mut().activate_storage_role();
        if status != 0 {
            return status;
        }
    }
    if facts.needs_bootstrap {
        return catalog.commit_bootstrap_metadata();
    }
    0
}

fn configured_standby_source() -> Result<StandbyBootstrapSource, i32> {
    let source = config::config::log_restore_source();
    let endpoint = match standby_rpc::parse_restore_source(source.as_bytes()) {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            eprintln!("seekdb: standby log source is not configured for bootstrap");
            return Err(-4002); // OB_INVALID_ARGUMENT
        }
        Err(code) => {
            eprintln!("seekdb: invalid standby log source for bootstrap ({code})");
            return Err(code);
        }
    };
    let mut source = StandbyBootstrapSource { port: endpoint.port(), ..Default::default() };
    match endpoint.ip() {
        std::net::IpAddr::V4(ip) => source.ip[..4].copy_from_slice(&ip.octets()),
        std::net::IpAddr::V6(ip) => {
            source.ip = ip.octets();
            source.ipv6 = true;
        }
    }
    Ok(source)
}

fn copy_standby_catalog(
    mut catalog: Pin<&mut StartupCatalog>,
    bootstrap_source: &StandbyBootstrapSource,
    publication: &mut CatalogPublication,
) -> i32 {
    let source = if bootstrap_source.port != 0 {
        *bootstrap_source
    } else {
        // The storage metadata can request bootstrap on a layout that opened for recovery.
        match configured_standby_source() {
            Ok(source) => source,
            Err(code) => return code,
        }
    };
    let address = if source.ipv6 { &source.ip[..] } else { &source.ip[..4] };
    let mut source_end = 0;
    let status = catalog.as_mut().copy_standby_catalog(address, source.port, &mut source_end);
    if status == 0 {
        publication.has_standby_target = true;
        publication.standby_target = source_end;
    }
    status
}

fn schema_release_interval() -> Duration {
    let micros = config::config::_schema_memory_recycle_interval();
    if micros > 0 {
        Duration::from_micros(micros as u64)
    } else {
        Duration::from_secs(15 * 60)
    }
}

fn configure_instance(
    options: &EngineOptions,
    configuration: Pin<&mut RuntimeConfiguration>,
) -> i32 {
    configure_instance_inner(options, configuration).err().unwrap_or(0)
}

fn configure_instance_inner(
    options: &EngineOptions,
    mut configuration: Pin<&mut RuntimeConfiguration>,
) -> Result<(), i32> {
    use config::config::{
        bootstrap_set, load_active, save_bootstrap, server_create_time, update_internal_state,
    };
    use std::path::Path;

    let configuration_ref = configuration.as_ref().get_ref();
    let store = configuration_ref.store().kv().map_err(invalid_configuration)?;
    load_active(store, true).map_err(configuration_error)?;
    if server_create_time() == 0 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(invalid_configuration)?;
        let micros = i64::try_from(now.as_micros()).map_err(invalid_configuration)?;
        update_internal_state(store, "server_create_time", &micros.to_string())
            .map_err(configuration_error)?;
    }

    let set = |name: &str, value: &str| {
        if !configuration_ref.check_engine_parameter(name, value) {
            return Err(invalid_configuration(format_args!("{name}: engine rejected value")));
        }
        bootstrap_set(name, value).map_err(configuration_error)
    };
    if options.port != 0 {
        set("mysql_port", &options.port.to_string())?;
    }
    if !options.log_level.is_empty() {
        set("syslog_level", &options.log_level)?;
    }
    for setting in &options.parameters {
        set(&setting.name, &setting.value)?;
    }
    let data = std::str::from_utf8(&options.data_dir).map_err(invalid_configuration)?;
    let redo = std::str::from_utf8(&options.redo_dir).map_err(invalid_configuration)?;
    startup::configure_storage_paths(Path::new(data), Path::new(redo))
        .map_err(configuration_error)?;
    if options.ipv6 {
        set("use_ipv6", "True")?;
    }

    let port = u16::try_from(config::config::rpc_port()).map_err(invalid_configuration)?;
    let ip: &[u8] = if config::config::use_ipv6() {
        &Ipv6Addr::LOCALHOST.octets()
    } else {
        &Ipv4Addr::LOCALHOST.octets()
    };
    let status = configuration.as_mut().prepare_engine(ip, port);
    if status != 0 {
        return Err(status);
    }
    let store = configuration.as_ref().get_ref().store().kv().map_err(invalid_configuration)?;
    save_bootstrap(store).map_err(configuration_error)?;
    load_active(store, true).map_err(configuration_error)
}

fn configure_startup_log(options: &mut Options, revision: &str) -> Result<(), String> {
    let default_level = config::config::syslog_level();
    let explicit = options.log_level.as_deref().filter(|level| !level.is_empty());
    let level = match explicit.map(logger::set_startup_log_level) {
        Some(Ok(level)) => Ok(level),
        Some(Err(_)) => {
            eprintln!("Invalid log level. Back to default log level.");
            logger::set_startup_log_level(&default_level)
        }
        None => logger::set_startup_log_level(&default_level),
    }
    .map_err(|code| format!("initialize log level: logger error {code}"))?;
    options.log_level = explicit.map(|_| level.to_owned());

    let info = log_file_info(revision)
        .inspect_err(|error| eprintln!("seekdb: read log file identity: {error}"))
        .ok();
    let max_size = env!("STARTUP_LOG_FILE_SIZE_MB")
        .parse::<u64>()
        .map_err(|error| format!("invalid build-time log size: {error}"))? << 20;
    if logger::configure_startup_output(PathBuf::from("log/seekdb.log"), max_size, info) != 0 {
        eprintln!("seekdb: could not configure instance log file");
    }
    Ok(())
}

fn log_file_info(revision: &str) -> io::Result<String> {
    let identity = system_identity()?;
    let offset = local_utc_offset_seconds()?;
    let hours = offset / 3600;
    let minutes = offset.unsigned_abs() % 3600 / 60;
    Ok(format!(
        "observer version: OceanBase {VERSION}, revision: {revision}, sysname: {}, os release: {}, machine: {}, tz GMT offset: {hours:02}:{minutes:02}",
        identity.name, identity.release, identity.machine,
    ))
}

fn prepare_log_output() {
    use config::config as values;

    logger::prepare_instance_output(values::max_syslog_file_count(), values::enable_async_syslog());
}

fn reload_configuration_snapshot(store: &local::Store) -> i32 {
    store.kv()
        .map_err(invalid_configuration)
        .and_then(|store| config::config::load_active(store, false).map_err(configuration_error))
        .err()
        .unwrap_or(0)
}

fn invalid_configuration(error: impl std::fmt::Display) -> i32 {
    eprintln!("seekdb: instance configuration: {error}");
    INVALID_CONFIGURATION
}

fn configuration_error(error: config::Error) -> i32 {
    if error.commit_uncertain {
        eprintln!("seekdb: configuration commit outcome is uncertain; restart to recover storage");
    }
    invalid_configuration(error)
}

fn initialize_primary_catalog(
    empty_redo: bool,
    mut bootstrap: Pin<&mut PrimaryCatalogBootstrap>,
) -> i32 {
    const BOOTSTRAP_ON_INITIALIZED_STORAGE: i32 = -4015; // OB_ERR_SYS
    if !empty_redo {
        return BOOTSTRAP_ON_INITIALIZED_STORAGE;
    }
    let status = bootstrap.as_mut().create_log_stream();
    if status != 0 {
        return status;
    }
    bootstrap.with_catalog_lock(complete_primary_bootstrap)
}

fn complete_primary_bootstrap(mut catalog: Pin<&mut LockedPrimaryCatalog>) -> i32 {
    logger::log::info!(target: "SHARE", "cluster bootstrap begin");
    let result = if catalog.as_mut().services().writable() {
        table_access::catalog::set_catalog_role_active(true);
        publish_primary_catalog(catalog.as_mut())
    } else {
        Err(table_access::Error::Engine(-4109)) // OB_STATE_NOT_MATCH
    };
    if result.is_ok() {
        let format = storage_io::ffi::storage_format_version();
        let revision = build_identity().lines().next().unwrap_or("unknown");
        logger::log::info!(target: "SHARE",
            "structured diagnostic event(ret=0, scope=\"management\", module=\"BOOTSTRAP\", event=\"BOOTSTRAP_SUCCESS\", payload=\"data_format_version={}.{}.{}.{}, build_version={VERSION}_{revision}(redacted redacted)\")",
            format.major, format.minor, format.major_patch, format.minor_patch,
        );
    }
    let cleanup = catalog.clear_bootstrap_mode();
    let status = result.map_or_else(table_access::Error::code, |()| cleanup);
    if status == 0 {
        logger::log::info!(target: "SHARE", "cluster bootstrap success");
    } else {
        logger::log::error!(target: "SHARE", "cluster bootstrap failed with storage error {status}");
    }
    status
}

fn publish_primary_catalog(mut catalog: Pin<&mut LockedPrimaryCatalog>) -> table_access::Result<()> {
    use table_access::catalog::{
        advance_bootstrap_baseline, read_baseline_schema_version, record_bootstrap_completion,
    };
    use table_access::Error;

    let check = |code| {
        if code == 0 {
            Ok(())
        } else {
            Err(Error::Engine(code))
        }
    };
    let mut journal = CatalogJournalVersions {
        data_version: 0,
        index_version: 0,
    };
    check(catalog.as_mut().seed_catalog(&mut journal))?;
    check(initialize_catalog_services(catalog.as_mut().services()))?;
    let mut revision = 0;
    check(catalog.as_mut().allocate_revision(&mut revision))?;
    if revision <= 0 {
        return Err(Error::Unexpected);
    }
    record_bootstrap_completion(revision, journal.data_version, journal.index_version)?;
    let refreshed = refresh_bootstrap_catalog(catalog.as_mut())?;
    advance_bootstrap_baseline(refreshed)?;
    read_baseline_schema_version()?;
    apply_bootstrap_configuration(catalog.configuration()).map_err(Error::Engine)
}

fn refresh_bootstrap_catalog(mut catalog: Pin<&mut LockedPrimaryCatalog>) -> table_access::Result<i64> {
    use table_access::Error;

    const CANCELED: i32 = -4072; // OB_CANCELED
    table_access::catalog::retry_bootstrap_refresh(
        &mut catalog,
        |_| table_access::catalog::catalog_role_active(),
        |catalog| catalog.as_mut().refresh_catalog_once(),
        |interval| match wait_for_shutdown_signal(interval) {
            Ok(false) => Ok(()),
            Ok(true) => Err(Error::Engine(CANCELED)),
            Err(error) => {
                eprintln!("seekdb: bootstrap catalog shutdown wait failed: {error}");
                Err(Error::Unexpected)
            }
        },
    )?;
    let mut refreshed = 0;
    let status = catalog.confirmed_catalog_version(&mut refreshed);
    if status == 0 { Ok(refreshed) } else { Err(Error::Engine(status)) }
}

fn initialize_catalog_services(mut services: Pin<&mut CatalogServices>) -> i32 {
    if let Err(error) = table_access::catalog::reload_schema_status() {
        return error.code();
    }

    let fast = services.as_mut().refresh_startup_schema(config::config::rpc_timeout());
    if fast != 0 {
        eprintln!("seekdb: fast catalog refresh failed with storage error {fast}");
    }
    let status = services.as_mut().refresh_startup_schema(0);
    if status != 0 {
        return status;
    }

    if let Err(error) = table_access::catalog::read_baseline_schema_version() {
        return error.code();
    }
    if !table_access::catalog::catalog_role_active() {
        table_access::catalog::set_catalog_role_active(true);
    }
    services.mark_ready();
    0
}

fn apply_bootstrap_configuration(mut configuration: Pin<&mut RuntimeConfiguration>) -> Result<(), i32> {
    use config::config::{load_active, update_parameter};
    for (name, value) in [
        ("enable_record_trace_log", "false"),
        ("_bloom_filter_ratio", "3"),
        ("_enable_mysql_compatible_dates", "true"),
    ] {
        let store = configuration.as_ref().get_ref().store().kv().map_err(invalid_configuration)?;
        update_parameter(store, name, Some(value)).map_err(configuration_error)?;
        load_active(store, false).map_err(configuration_error)?;
        let status = reload_engine_configuration(configuration.as_mut());
        if status != 0 {
            return Err(invalid_configuration(format_args!(
                "{name} was saved but could not be applied (storage error {status})"
            )));
        }
    }
    Ok(())
}

fn reload_engine_configuration(mut configuration: Pin<&mut RuntimeConfiguration>) -> i32 {
    use config::config as values;

    let reload_logger = || {
        logger::reload_instance_output(
            &values::syslog_level(),
            values::max_syslog_file_count(),
            values::enable_async_syslog(),
        );
    };
    let initialized = configuration.as_ref().get_ref().engine_initialized();
    if initialized {
        reload_logger();
        let _ = configuration
            .as_mut()
            .reload_bloom_filter_threshold(values::bf_cache_miss_count_threshold());
        if !reload_native_listener() {
            eprintln!("seekdb: invalid TCP keepalive parameters");
        }
    }

    configuration.as_mut().reload_memory_and_temporary_storage();
    logger::set_option(logger::INFO_AS_WDIAG, 0);
    reload_logger();
    let io_status = configuration.as_ref().get_ref().validate_io_threads();
    if io_status != 0 {
        eprintln!("seekdb: changing I/O worker counts requires a restart (storage error {io_status})");
    }
    configuration.as_mut().set_engine_diagnostics(
        values::enable_perf_event(),
        values::enable_record_trace_log(),
    );
    configuration.as_mut().reload_storage_maintenance();
    configuration.as_mut().reload_storage_cache(values::_cache_wash_interval());
    let _ = configuration.as_mut().resize_data_file();
    configuration.as_mut().set_backtrace_enabled(values::_enable_backtrace_function());

    // The physical resource refresh remains the readiness gate. Earlier
    // reload stages preserve their best-effort behavior.
    if initialized {
        configuration.refresh_runtime_resources()
    } else {
        -4014 // OB_INNER_STAT_ERROR
    }
}

fn start_service(
    mut storage: Pin<&mut EngineRuntime>,
    initialize: bool,
    session_overrides: SessionOverrides,
    embedded_client_lease: Option<&File>,
    standby: Option<StandbyStartup>,
    initialized_during_bootstrap: bool,
    recovery_workers: (&SchemaRefreshRequests, &StandbyLogPoll),
) -> Result<(), String> {
    engine_status(
        "start storage replay wait",
        storage.as_mut().start_replay_wait(
            reload_engine_configuration,
            reload_configuration_snapshot,
        ),
    )?;
    if !wait_until_ready(|| storage.runtime_synced())
        .map_err(|error| format!("wait for storage runtime: {error}"))?
    {
        return Ok(());
    }
    if !wait_for_storage_replay(storage.as_mut(), standby, recovery_workers)? {
        return Ok(());
    }
    if storage.in_recovery() {
        loop {
            let mut readable = false;
            engine_status("check storage read clock", storage.check_read_clock(&mut readable))?;
            if readable {
                break;
            }
            if wait_for_shutdown_signal(Duration::from_millis(10))
                .map_err(|error| format!("wait for storage read clock: {error}"))?
            {
                return Ok(());
            }
        }
    }
    let initialize_catalog: fn(Pin<&mut CatalogServices>) -> i32 = if initialized_during_bootstrap {
        |_| 0
    } else {
        initialize_catalog_services
    };
    engine_status(
        "start catalog services",
        storage.as_mut().start_catalog_services(initialize_catalog),
    )?;
    cleanup_deadlock_history(storage.as_ref().get_ref());
    let next_history_cleanup = Instant::now() + DEADLOCK_HISTORY_CLEANUP_INTERVAL;

    if !storage.in_recovery() {
        let catalog_ready = wait_until_ready(|| catalog_reached_baseline(storage.as_mut()))
            .map_err(|error| format!("wait for schema catalog: {error}"))?;
        if !catalog_ready {
            return Ok(());
        }
    }

    engine_status("finish storage startup", storage.as_mut().finish_startup())?;
    if initialize {
        Ok(())
    } else {
        serve_clients(storage, session_overrides, embedded_client_lease, next_history_cleanup)
    }
}

fn catalog_reached_baseline(storage: Pin<&mut EngineRuntime>) -> bool {
    use table_access::catalog::{resolve_cached_baseline, UNSET_BASELINE_SCHEMA_VERSION};

    let mut baseline = UNSET_BASELINE_SCHEMA_VERSION;
    let mut refreshed = UNSET_BASELINE_SCHEMA_VERSION;
    if storage.read_catalog_progress(&mut baseline, &mut refreshed) != 0 {
        return false;
    }
    let Ok(resolved) = resolve_cached_baseline(baseline) else {
        return false;
    };
    if resolved > baseline && storage.publish_catalog_baseline(resolved, &mut baseline) != 0 {
        return false;
    }
    baseline >= 0 && refreshed >= baseline
}

fn wait_for_storage_replay(
    mut storage: Pin<&mut EngineRuntime>,
    standby: Option<StandbyStartup>,
    recovery_workers: (&SchemaRefreshRequests, &StandbyLogPoll),
) -> Result<bool, String> {
    let target = match standby {
        Some(StandbyStartup::ResumePromotion) => {
            resume_standby_promotion(storage.as_mut(), recovery_workers)?;
            None
        }
        Some(StandbyStartup::CatchUp { bootstrap_target: Some(target) }) => Some(target),
        Some(StandbyStartup::CatchUp { bootstrap_target: None }) => {
            let progress = read_standby_replay(&storage)?;
            progress.has_end.then_some(progress.end_scn)
        }
        None => None,
    };
    if let Some(target) = target {
        loop {
            let progress = read_standby_replay(&storage)?;
            if progress.has_replayed && progress.replayed_scn >= target {
                break;
            }
            if wait_for_shutdown_signal(Duration::from_millis(100))
                .map_err(|error| format!("wait for storage replay: {error}"))?
            {
                return Ok(false);
            }
        }
    }
    if wait_for_shutdown_signal(Duration::ZERO)
        .map_err(|error| format!("wait for storage replay: {error}"))?
    {
        return Ok(false);
    }
    engine_status("finish storage replay", storage.finish_startup_replay())?;
    Ok(true)
}

fn read_standby_replay(storage: &EngineRuntime) -> Result<StandbyReplayProgress, String> {
    let mut progress = StandbyReplayProgress::default();
    engine_status("read storage replay progress", storage.read_startup_replay(&mut progress))?;
    Ok(progress)
}

// Only the startup thread can operate on this engine before replay completes.
// No SQL or replication listener can concurrently change the durable role.
fn resume_standby_promotion(
    mut storage: Pin<&mut EngineRuntime>,
    (schema_refresh, log_poll): (&SchemaRefreshRequests, &StandbyLogPoll),
) -> Result<(), String> {
    use config::config::{internal_sql_execute_timeout, server_role_state, update_server_role_state};

    let role = server_role_state().ok_or("standby promotion intent is missing")?;
    if role == RoleState::stable(Role::Primary) {
        return engine_status("publish committed primary storage", storage.publish_primary_storage());
    }
    let Some((Role::Primary, cutover)) = role.transition() else {
        return Err("standby promotion intent is invalid".into());
    };

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|error| error.to_string())?;
    let deadline_us = i64::try_from(now.as_micros())
        .map_err(|error| error.to_string())?
        .saturating_add(internal_sql_execute_timeout());
    engine_status(
        "prepare standby promotion replay",
        storage.as_mut().prepare_promotion_replay(cutover.get(), deadline_us),
    )?;

    let log_stopped = log_poll.stop();
    schema_refresh.stop_standby_refresh();
    schema_refresh.wait_standby_refresh();
    if !log_stopped {
        return Err("standby log worker did not stop cleanly".to_owned());
    }

    engine_status("prepare primary storage", storage.as_mut().prepare_primary_storage(deadline_us))?;
    let store = storage.role_store().kv().map_err(|error| format!("open role store: {error}"))?;
    update_server_role_state(store, RoleState::stable(Role::Primary))
        .map_err(|error| format!("commit primary role: {error}"))?;
    engine_status("after primary role commit", storage.as_mut().after_promotion_commit())?;
    engine_status("publish primary storage", storage.publish_primary_storage())
}

fn wait_until_ready(mut ready: impl FnMut() -> bool) -> io::Result<bool> {
    while !ready() {
        if wait_for_shutdown_signal(Duration::from_millis(10))? {
            return Ok(false);
        }
    }
    Ok(!wait_for_shutdown_signal(Duration::ZERO)?)
}

fn serve_clients(
    mut storage: Pin<&mut EngineRuntime>,
    session_overrides: SessionOverrides,
    embedded_client_lease: Option<&File>,
    next_history_cleanup: Instant,
) -> Result<(), String> {
    let cpus = std::thread::available_parallelism().map_or(1, |count| count.get() as i64);
    let session_defaults = session_overrides
        .load()
        .map_err(|error| format!("read session defaults: storage error {}", error.code()))?;
    let error = start_native_listener(config::config::use_ipv6(), cpus, session_defaults);
    if !error.is_empty() {
        return Err(format!("start SQL listener: {error}"));
    }
    let replication_enabled = embedded_client_lease.is_none() && config::config::enable_rpc_service();
    engine_status(
        "start log replication listener",
        storage.as_mut().configure_replication_listener(replication_enabled),
    )?;
    // The scoped worker finishes any in-flight catalog transaction before
    // serve_clients returns and the startup thread can close the engine.
    thread::scope(|scope| {
        let (stop, stopping) = mpsc::sync_channel::<()>(0);
        let worker = thread::Builder::new()
            .name("ddl-recovery".into())
            .spawn_scoped(scope, move || {
                while stopping.recv_timeout(DDL_RECOVERY_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    let status = run_persisted_ddl_recovery();
                    if status != 0 {
                        eprintln!("seekdb: recover persisted DDL tasks: storage error {status}");
                    }
                }
            })
            .map_err(|error| format!("start DDL recovery worker: {error}"))?;
        publish_server_ready();
        let served = wait_for_server_shutdown(&storage, embedded_client_lease, next_history_cleanup)
            .map_err(|error| format!("wait for shutdown: {error}"));
        drop(stop);
        let joined = worker.join().map_err(|_| "DDL recovery worker panicked".to_owned());
        served.and(joined)
    })
}

fn wait_for_server_shutdown(
    storage: &EngineRuntime,
    embedded_client_lease: Option<&File>,
    mut next_history_cleanup: Instant,
) -> io::Result<()> {
    loop {
        if let Some(lease) = embedded_client_lease {
            if try_lock_embedded_client_lease(lease)? {
                return Ok(());
            }
        }
        let delay = next_history_cleanup
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(1));
        if wait_for_shutdown_signal(delay)? {
            return Ok(());
        }
        if Instant::now() >= next_history_cleanup {
            cleanup_deadlock_history(storage);
            next_history_cleanup = Instant::now() + DEADLOCK_HISTORY_CLEANUP_INTERVAL;
        }
    }
}

fn cleanup_deadlock_history(storage: &EngineRuntime) {
    let Ok(age) = SystemTime::now().duration_since(UNIX_EPOCH + DEADLOCK_HISTORY_RETENTION) else {
        return;
    };
    let Ok(cutoff) = i64::try_from(age.as_micros()) else {
        return;
    };
    let mut report_time = 0;
    let schema = deadlock_history_schema(&mut report_time);
    if let Err(error) = local::retention::prune_deadlock_history(
        storage.role_store(),
        schema,
        report_time as usize,
        cutoff,
        DEADLOCK_HISTORY_BATCH_SIZE,
    ) {
        eprintln!("seekdb: expire deadlock history: {error:?}");
    }
}

fn engine_status(operation: &'static str, code: i32) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{operation} failed with storage error {code}"))
    }
}

fn needs_storage_initialization(base_dir: &Path, facts: &StorageStartupFacts) -> Result<bool, String> {
    let data_dir = config::config::data_dir();
    let redo_dir = config::config::redo_dir();
    let data_file = Path::new(&data_dir)
        .join(&facts.block_directory)
        .join(&facts.block_file);
    let layout = inspect_startup_layout(&data_file, Path::new(&redo_dir)).map_err(|error| {
        format!(
            "Failed to inspect startup storage layout; ret=-4009: data file {}, redo directory {}: {error}",
            data_file.display(),
            redo_dir
        )
    })?;
    match layout.mode {
        StartupMode::Initialize => Ok(true),
        StartupMode::Recover => Ok(false),
        StartupMode::Inconsistent => Err(format!(
            "The data file and redo directory are inconsistent; startup stopped. ret=-4016
    data-file-exists: {}
    redo-directory-empty: {}
    base-dir: {}
    data-dir: {data_dir}
    redo-dir: {redo_dir}
    WAL-dir: {redo_dir}",
            u8::from(layout.data_file_exists),
            u8::from(layout.redo_empty),
            base_dir.display(),
        )),
    }
}

fn engine_options(options: Options) -> EngineOptions {
    let settings = |values: Vec<(String, String)>| {
        values
            .into_iter()
            .map(|(name, value)| EngineSetting { name, value })
            .collect()
    };
    EngineOptions {
        data_dir: options.data_dir.into_os_string().into_encoded_bytes(),
        redo_dir: options.redo_dir.into_os_string().into_encoded_bytes(),
        log_level: options.log_level.unwrap_or_default(),
        port: options.port.map_or(0, std::num::NonZeroU16::get),
        ipv6: options.ipv6,
        embedded: options.embedded,
        parameters: settings(options.parameters),
    }
}

fn startup_variables(
    revision: &str,
    overrides: Vec<(String, String)>,
) -> Result<StartupVariables, String> {
    let cwd =
        std::env::current_dir().map_err(|error| format!("read instance directory: {error}"))?;
    let offset =
        local_utc_offset_seconds().map_err(|error| format!("read system time zone: {error}"))?;
    let minutes = offset.unsigned_abs() / 60;
    let sign = if offset < 0 { '-' } else { '+' };
    let timezone = format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60);
    let uuid =
        uuid_generator::generate().map_err(|error| format!("generate server UUID: {error:?}"))?;
    let collation = CHARSET_UTF8MB4_GENERAL_CI.to_string();
    let mut defaults = vec![
        (
            "version_comment",
            format!("OceanBase 4.3.5.3 seekdb (r{VERSION}) (Built {revision} redacted)")
                .into_bytes(),
        ),
        ("system_time_zone", timezone.into_bytes()),
        ("server_uuid", uuid.to_string().into_bytes()),
        ("datadir", config::config::data_dir().into_bytes()),
        (
            "port",
            config::config::mysql_port().to_string().into_bytes(),
        ),
        (
            "pid_file",
            cwd.join(PID_PATH).into_os_string().into_encoded_bytes(),
        ),
        (
            "socket",
            cwd.join(native_socket_path())
                .into_os_string()
                .into_encoded_bytes(),
        ),
    ];
    defaults.extend(
        [
            "character_set_server",
            "character_set_connection",
            "character_set_client",
            "character_set_results",
            "character_set_system",
            "collation_server",
            "collation_database",
            "collation_connection",
        ]
        .into_iter()
        .map(|name| (name, collation.as_bytes().to_vec())),
    );
    Ok(StartupVariables {
        collation: i64::from(CHARSET_UTF8MB4_GENERAL_CI),
        defaults: defaults
            .into_iter()
            .map(|(name, value)| StartupVariable {
                name: name.into(),
                value,
            })
            .collect(),
        overrides: overrides
            .into_iter()
            .map(|(name, value)| StartupVariable {
                name,
                value: value.into_bytes(),
            })
            .collect(),
    })
}

fn build_identity() -> &'static str {
    include_str!(env!("SERVER_BUILD_IDENTITY"))
}

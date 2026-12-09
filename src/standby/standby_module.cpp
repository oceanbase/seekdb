/*
 * Copyright (c) 2025 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#define USING_LOG_PREFIX SERVER
#include "standby/standby_module.h"
#include "standby/rpc_transport.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/lock/ob_mutex.h"
#include "lib/oblog/ob_log.h"
#include "standby/ob_standby_bootstrap_service.h"
#include "standby/control/ob_standby_timestamp_provider.h"
#include "standby/control/ob_standby_role_transition_service.h"
#include "standby/control/standby_state_store.h"
#include "standby/standby_rpc_service.h"
#include "standby/ob_standby_log_sync_service.h"
#include "standby/standby_host.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
namespace standby
{

using rpc::RpcServer;

class StandbyModule::Impl final
{
public:
  Impl();
  ~Impl();
  int init(const StandbyConfig &config, IStandbyHost &host);
  int stop();
  int wait();
  void destroy();
  int prepare_storage_replay();
  static constexpr bool supports_standby() { return true; }
  int apply_storage_replay(share::ObServerRole::Role role, bool resume_promotion);
  int activate_storage_role() { return is_inited_ ? activate_current_role_() : OB_NOT_INIT; }
  int restore_standby_catalog() { return is_inited_ ? bootstrap_standby_() : OB_NOT_INIT; }
  int copy_standby_catalog(const uint8_t *ip, size_t ip_size, uint16_t port, uint64_t &source_end);
  int prepare_service_start(bool need_bootstrap, const std::function<int()> &bootstrap_primary,
      const std::function<int()> &report_bootstrap);
  int start();
  int attach_log_poll();
  int wait_replay_ready(const std::function<bool()> &is_stopping);
  int prepare_startup_replay(bool &required, uint64_t &target);
  int read_startup_replay_target(bool &required, uint64_t &target);
  int resume_startup_promotion();
  int prepare_promotion_replay(uint64_t cutover_scn, int64_t deadline_us);
  int prepare_primary_storage(int64_t deadline_us);
  int publish_primary_storage();
  int read_startup_replay(bool &available, uint64_t &replayed);
  int read_startup_replay(share::SCN &end, share::SCN &replayed) {
    return is_inited_ ? log_sync_service_.read_startup_progress(end, replayed) : OB_NOT_INIT;
  }
  int reload_config(const bool rpc_service_enabled);
  int start_listener();
  int start_listener(bool enabled);

private:
  int bootstrap_standby_();
  int activate_current_role_();
  int resume_startup_promotion_();
  int start_listener_locked_(bool enabled);
  int start_listener_if_enabled_();
  int configure_transport_locked_(bool enabled);

  bool is_inited_;
  bool standby_profile_;
  bool resume_pending_promotion_;
  bool listener_ready_;
  lib::ObMutex listener_lock_;
  StandbyConfig config_;
  IStandbyHost *host_;
  StandbyStateStore state_store_;
  RpcServer *rpc_server_;
  ObStandbyLogSyncService log_sync_service_;
  std::unique_ptr<rpc::Reader> bootstrap_wal_lease_;
  ObStandbyRoleTransitionService role_transition_service_;
};

StandbyModule::Impl::Impl()
  : is_inited_(false),
    standby_profile_(false),
    resume_pending_promotion_(false),
    listener_ready_(false),
    listener_lock_(),
    config_(),
    host_(nullptr),
    state_store_(),
    rpc_server_(nullptr),
    log_sync_service_(),
    role_transition_service_()
{
}

StandbyModule::Impl::~Impl()
{
  destroy();
}

int StandbyModule::stop()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->stop();
}

int StandbyModule::wait()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->wait();
}

int StandbyModule::start()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->start();
}

int StandbyModule::attach_log_poll()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->attach_log_poll();
}

int StandbyModule::copy_standby_catalog(
    const uint8_t *ip, size_t ip_size, uint16_t port, uint64_t &source_end)
{
  return impl_ == nullptr ? OB_NOT_INIT : impl_->copy_standby_catalog(ip, ip_size, port, source_end);
}

int StandbyModule::wait_replay_ready(const std::function<bool()> &is_stopping)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->wait_replay_ready(is_stopping);
}

int StandbyModule::prepare_startup_replay(bool &required, uint64_t &target)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->prepare_startup_replay(required, target);
}

int StandbyModule::read_startup_replay_target(bool &required, uint64_t &target)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->read_startup_replay_target(required, target);
}

int StandbyModule::resume_startup_promotion()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->resume_startup_promotion();
}

int StandbyModule::prepare_promotion_replay(uint64_t cutover_scn, int64_t deadline_us)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->prepare_promotion_replay(cutover_scn, deadline_us);
}

int StandbyModule::prepare_primary_storage(int64_t deadline_us)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->prepare_primary_storage(deadline_us);
}

int StandbyModule::publish_primary_storage()
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->publish_primary_storage();
}

int StandbyModule::read_startup_replay(bool &available, uint64_t &replayed)
{
  return nullptr == impl_ ? OB_NOT_INIT : impl_->read_startup_replay(available, replayed);
}

int StandbyModule::read_startup_replay(share::SCN &end, share::SCN &replayed)
{
  return impl_ == nullptr ? OB_NOT_INIT : impl_->read_startup_replay(end, replayed);
}

int StandbyModule::Impl::init(const StandbyConfig &config, IStandbyHost &host)
{
  int ret = OB_SUCCESS;
  if (is_inited_) {
    ret = OB_INIT_TWICE;
  } else if (!config.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid standby module configuration", KR(ret), K(config.self_addr_),
        K(config.rpc_port_), K(config.embedded_mode_), K(config.io_timeout_ms_),
        K(config.operation_timeout_us_), K(config.boot_role_));
  } else if (FALSE_IT(config_ = config)) {
  } else if (FALSE_IT(host_ = &host)) {
  } else if (OB_FAIL(state_store_.init(*config_.config_manager_, config_.boot_role_))) {
    LOG_WARN("failed to initialize standby state store", KR(ret));
  } else if (OB_ISNULL(rpc_server_ = OB_NEW(RpcServer, ObModIds::OB_COMMON_NETWORK))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_WARN("failed to allocate standby RPC server", KR(ret));
  } else if (OB_FAIL(create_and_register_standby_rpc_service(
      *rpc_server_, config_, state_store_, *host_))) {
    LOG_WARN("failed to register standby RPC service", KR(ret));
  } else if (OB_FAIL(log_sync_service_.init_external(config_, *host_))) {
    LOG_WARN("failed to init standby log sync service", KR(ret));
  } else if (OB_FAIL(role_transition_service_.init(
      log_sync_service_, state_store_, config_, *host_))) {
    LOG_WARN("failed to init standby role transition service", KR(ret));
    log_sync_service_.destroy();
  } else {
    share::bind_server_service<share::IServerRoleStateProvider>(&state_store_);
    share::bind_server_service<share::ObITenantRoleTransitionService>(&role_transition_service_);
    is_inited_ = true;
  }
  if (OB_FAIL(ret) && nullptr != rpc_server_) {
    OB_DELETE(RpcServer, ObModIds::OB_COMMON_NETWORK, rpc_server_);
    rpc_server_ = nullptr;
  }
  if (OB_FAIL(ret)) {
    config_ = StandbyConfig();
    state_store_.reset();
    host_ = nullptr;
  }
  return ret;
}

int StandbyModule::Impl::stop()
{
  int ret = OB_SUCCESS;
  {
    lib::ObMutexGuard guard(listener_lock_);
    listener_ready_ = false;
    if (nullptr != rpc_server_) {
      rpc_server_->stop();
      host_->publish_rpc_cert_expire_time(0);
    }
  }
  if (nullptr != host_) {
    if (OB_FAIL(host_->stop_standby_log_poll())) {
      LOG_WARN("failed to stop standby log poll", KR(ret));
    }
    host_->stop_standby_schema_refresh();
  }
  return ret;
}

int StandbyModule::Impl::wait()
{
  if (nullptr != host_) {
    host_->wait_standby_schema_refresh();
  }
  return OB_SUCCESS;
}

void StandbyModule::Impl::destroy()
{
  if (!is_inited_) {
    return;
  }
  (void)stop();
  (void)wait();
  bootstrap_wal_lease_.reset();
  log_sync_service_.destroy();
  if (share::server_service<share::ObITenantRoleTransitionService>() == &role_transition_service_) {
    share::unbind_server_service<share::ObITenantRoleTransitionService>();
  }
  role_transition_service_.destroy();
  if (share::server_service<share::IServerRoleStateProvider>() == &state_store_) {
    share::unbind_server_service<share::IServerRoleStateProvider>();
  }
  if (nullptr != rpc_server_) {
    OB_DELETE(RpcServer, ObModIds::OB_COMMON_NETWORK, rpc_server_);
    rpc_server_ = nullptr;
  }
  state_store_.reset();
  config_ = StandbyConfig();
  host_ = nullptr;
  is_inited_ = false;
  standby_profile_ = false;
  resume_pending_promotion_ = false;
  listener_ready_ = false;
}

int StandbyModule::Impl::prepare_storage_replay()
{
  int ret = OB_SUCCESS;
  share::ObServerInfo server_info;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(state_store_.load(server_info))) {
    LOG_WARN("failed to load persisted server profile", KR(ret));
  } else if (!server_info.is_valid()) {
    ret = OB_INVALID_DATA;
    LOG_WARN("persisted server profile is invalid", KR(ret), K(server_info));
  } else {
    resume_pending_promotion_ = false;
    if (server_info.has_pending_role()
        && server_info.get_pending_role().is_standby()) {
      if (OB_FAIL(server_info.activate_pending_role())) {
        LOG_WARN("failed to activate persisted pending role", KR(ret), K(server_info));
      } else if (OB_FAIL(state_store_.update(server_info))) {
        LOG_WARN("failed to commit activated server profile", KR(ret), K(server_info));
      }
    } else if (server_info.has_pending_role()
               && server_info.is_standby()
               && server_info.get_pending_role().is_primary()) {
      // A pending promotion is resumed only after storage replay and runtime
      // startup. Until then this process deliberately keeps the recovery
      // profile and the write gate closed.
      resume_pending_promotion_ = true;
    } else if (server_info.has_pending_role()) {
      ret = OB_INVALID_DATA;
      LOG_WARN("persisted role transition cannot be recovered", KR(ret), K(server_info));
    }
    if (OB_SUCC(ret)) {
      ret = apply_storage_replay(server_info.server_role_.value(), resume_pending_promotion_);
    }
  }
  return ret;
}

int StandbyModule::Impl::apply_storage_replay(
    share::ObServerRole::Role role, bool resume_promotion)
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  standby_profile_ = role == share::ObServerRole::STANDBY_ROLE;
  resume_pending_promotion_ = resume_promotion;
  share::set_server_role(role);
  share::set_server_recovery_mode(standby_profile_);
  // Startup publishes write capability only after the selected profile is
  // fully activated. This also covers a crash after durable role commit.
  share::set_server_write_enabled(false);
  LOG_INFO("selected server boot profile", K(role), K_(standby_profile), K_(resume_pending_promotion));
  return OB_SUCCESS;
}

int StandbyModule::Impl::prepare_service_start(bool need_bootstrap,
    const std::function<int()> &bootstrap_primary, const std::function<int()> &report_bootstrap)
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (need_bootstrap && OB_FAIL(state_store_.initialize())) {
  } else if (need_bootstrap
             && !standby_profile_
             && OB_FAIL(activate_current_role_())) {
    LOG_WARN("failed to activate primary capabilities before bootstrap", KR(ret));
  } else if (need_bootstrap
             && standby_profile_
             && OB_FAIL(bootstrap_standby_())) {
    LOG_WARN("failed to bootstrap standby server", KR(ret));
  } else if (need_bootstrap
             && !standby_profile_
             && OB_FAIL(bootstrap_primary())) {
    LOG_WARN("failed to bootstrap primary server", KR(ret));
  } else {
    const int tmp_ret = report_bootstrap ? report_bootstrap() : host_->report_bootstrap_telemetry();
    if (OB_SUCCESS != tmp_ret) {
      FLOG_WARN("failed to report bootstrap telemetry synchronously", KR(tmp_ret));
    }
  }
  if (OB_SUCC(ret)
      && (!need_bootstrap || standby_profile_)
      && OB_FAIL(activate_current_role_())) {
    LOG_WARN("failed to activate current server role", KR(ret), K(config_.boot_role_));
  }
  return ret;
}

int StandbyModule::Impl::bootstrap_standby_()
{
  int ret = OB_SUCCESS;
  ObStandbyBootstrapParam param;
  share::SCN source_end_scn;
  FLOG_INFO("[OBSERVICE_NOTICE] bootstrap standby begin");

  param.is_standby_cluster_ = true;
  common::ObArenaAllocator source_allocator("StandbySource");
  if (OB_FAIL(host_->load_log_restore_source(
      source_allocator, param.source_))) {
    LOG_WARN("failed to load standby bootstrap source", KR(ret));
  }
  param.bandwidth_throttle_ = config_.bandwidth_throttle_;
  param.restore_config_ = &config_;

  // The restored LS must never allocate a local timestamp before source-log
  // replay starts, otherwise its local end SCN can skip source history.
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(ObStandbyTimestampProvider::enable())) {
    LOG_WARN("failed to prepare standby timestamp provider for bootstrap", KR(ret));
  } else if (OB_FAIL(ObStandbyBootstrapService::bootstrap(
                     param, *host_, source_end_scn, bootstrap_wal_lease_))) {
    LOG_WARN("failed to bootstrap standby", KR(ret));
  } else if (OB_FAIL(log_sync_service_.set_startup_target_scn(source_end_scn))) {
    LOG_WARN("failed to record standby startup replay target", KR(ret), K(source_end_scn));
  }

  FLOG_INFO("[OBSERVICE_NOTICE] bootstrap standby end", KR(ret));
  return ret;
}

int StandbyModule::Impl::copy_standby_catalog(
    const uint8_t *ip, size_t ip_size, uint16_t port, uint64_t &source_end)
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  if (ip == nullptr || port == 0) {
    return OB_INVALID_ARGUMENT;
  }
  common::ObAddr source;
  if (ip_size == 4) {
    const uint32_t address = (uint32_t{ip[0]} << 24) | (uint32_t{ip[1]} << 16)
        | (uint32_t{ip[2]} << 8) | uint32_t{ip[3]};
    source.set_ipv4_addr(static_cast<int32_t>(address), port);
  } else if (ip_size == 16) {
    source.set_ipv6_addr(ip, port);
  } else {
    return OB_INVALID_ARGUMENT;
  }

  int ret = OB_SUCCESS;
  share::SCN source_end_scn;
  // A local timestamp ahead of the source WAL would make the restored LS skip history.
  if (OB_FAIL(ObStandbyTimestampProvider::enable())) {
  } else if (OB_FAIL(ObStandbyBootstrapService::copy_baseline(
      source, config_.bandwidth_throttle_, config_, *host_, source_end_scn, bootstrap_wal_lease_))) {
  } else if (!source_end_scn.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    source_end = source_end_scn.get_val_for_logservice();
  }
  return ret;
}

int StandbyModule::Impl::activate_current_role_()
{
  int ret = OB_SUCCESS;
  if (standby_profile_
      && OB_FAIL(ObStandbyTimestampProvider::enable())) {
    LOG_WARN("failed to activate standby timestamp provider", KR(ret));
  } else if (!standby_profile_
             && OB_FAIL(ObStandbyTimestampProvider::disable())) {
    LOG_WARN("failed to activate primary timestamp provider", KR(ret));
  } else {
    share::set_server_write_enabled(!standby_profile_);
  }
  return ret;
}

int StandbyModule::Impl::start()
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (standby_profile_ && !config_.embedded_mode_
             && OB_FAIL(host_->start_standby_schema_refresh())) {
    LOG_WARN("failed to start standby schema refresh", KR(ret));
  } else if (standby_profile_ && !resume_pending_promotion_ && !config_.embedded_mode_
             && OB_FAIL(host_->start_standby_log_poll(log_sync_service_))) {
    LOG_WARN("failed to start standby log poll", KR(ret), K(config_.boot_role_));
  }
  return ret;
}

int StandbyModule::Impl::attach_log_poll()
{
  return is_inited_ ? host_->start_standby_log_poll(log_sync_service_) : OB_NOT_INIT;
}

int StandbyModule::Impl::wait_replay_ready(const std::function<bool()> &is_stopping)
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (!config_.embedded_mode_ && standby_profile_) {
    auto lease = std::move(bootstrap_wal_lease_);
    const auto lease_lost = [&lease]() { return lease != nullptr && !lease->is_open(); };
    if (resume_pending_promotion_) {
      ret = resume_startup_promotion_();
    } else if (!is_stopping) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      ret = log_sync_service_.wait_external_startup_replay(
          [&]() { return is_stopping() || lease_lost(); });
      if (lease_lost()) {
        const int status = lease->closed_status();
        ret = status == OB_SUCCESS ? OB_CANCELED : status;
        LOG_WARN("source WAL lease closed before startup replay completed", KR(ret));
      } else if (OB_FAIL(ret)) {
        LOG_WARN("failed to wait standby startup replay", KR(ret));
      }
    }
  }
  return ret;
}

int StandbyModule::Impl::resume_startup_promotion_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(role_transition_service_.resume_pending_promotion())) {
    LOG_WARN("failed to resume persisted standby promotion", KR(ret));
  } else {
    standby_profile_ = false;
    resume_pending_promotion_ = false;
  }
  return ret;
}

int StandbyModule::Impl::resume_startup_promotion()
{
  return is_inited_ ? resume_startup_promotion_() : OB_NOT_INIT;
}

int StandbyModule::Impl::prepare_promotion_replay(uint64_t cutover_scn, int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  share::SCN target;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(target.convert_for_logservice(cutover_scn))) {
  } else {
    ret = log_sync_service_.prepare_persisted_promotion(target, deadline_us);
  }
  return ret;
}

int StandbyModule::Impl::prepare_primary_storage(int64_t deadline_us)
{
  return is_inited_ ? ObStandbyRoleTransitionService::prepare_primary_storage(deadline_us) : OB_NOT_INIT;
}

int StandbyModule::Impl::publish_primary_storage()
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (!share::server_is_write_enabled()
             && OB_FAIL(ObStandbyRoleTransitionService::publish_primary_storage())) {
  } else {
    standby_profile_ = false;
    resume_pending_promotion_ = false;
  }
  return ret;
}

int StandbyModule::Impl::prepare_startup_replay(bool &required, uint64_t &target)
{
  int ret = OB_SUCCESS;
  required = false;
  target = 0;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (!config_.embedded_mode_ && standby_profile_) {
    if (resume_pending_promotion_) {
      ret = resume_startup_promotion_();
    } else {
      ret = read_startup_replay_target(required, target);
    }
  }
  return ret;
}

int StandbyModule::Impl::read_startup_replay_target(bool &required, uint64_t &target)
{
  int ret = OB_SUCCESS;
  required = false;
  target = 0;
  share::SCN target_scn;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(log_sync_service_.read_startup_target(target_scn))) {
    LOG_WARN("failed to read standby startup replay target", KR(ret));
  } else if (target_scn.is_valid()) {
    required = true;
    target = target_scn.get_val_for_logservice();
  }
  return ret;
}

int StandbyModule::Impl::read_startup_replay(bool &available, uint64_t &replayed)
{
  share::SCN replayed_scn;
  const int ret = log_sync_service_.read_startup_progress(replayed_scn);
  available = ret == OB_SUCCESS && replayed_scn.is_valid();
  replayed = available ? replayed_scn.get_val_for_logservice() : 0;
  return ret;
}

int StandbyModule::Impl::reload_config(const bool rpc_service_enabled)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(listener_lock_);
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (!listener_ready_) {
    config_.rpc_service_enabled_ = rpc_service_enabled;
  } else if (rpc_service_enabled) {
    config_.rpc_service_enabled_ = true;
    if (OB_FAIL(start_listener_if_enabled_())) {
      LOG_WARN("failed to enable standby RPC service", KR(ret));
    }
  }
  return ret;
}

int StandbyModule::Impl::start_listener()
{
  lib::ObMutexGuard guard(listener_lock_);
  return start_listener_locked_(!config_.embedded_mode_ && config_.rpc_service_enabled_);
}

int StandbyModule::Impl::start_listener(bool enabled)
{
  lib::ObMutexGuard guard(listener_lock_);
  return start_listener_locked_(enabled);
}

int StandbyModule::Impl::start_listener_locked_(bool enabled)
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else {
    listener_ready_ = true;
    if (OB_FAIL(configure_transport_locked_(enabled))) {
      LOG_WARN("failed to start configured standby RPC service", KR(ret),
          K(enabled));
    }
  }
  return ret;
}

int StandbyModule::Impl::start_listener_if_enabled_()
{
  return configure_transport_locked_(!config_.embedded_mode_ && config_.rpc_service_enabled_);
}

int StandbyModule::Impl::configure_transport_locked_(bool enabled)
{
  int ret = OB_SUCCESS;
  if (!enabled) {
    host_->publish_rpc_cert_expire_time(0);
  } else if (nullptr == rpc_server_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(rpc_server_->start(config_.rpc_port_, config_.rpc_tls_enabled_))) {
    LOG_WARN("failed to start standby RPC service", KR(ret), K(config_.rpc_port_));
  } else {
    host_->publish_rpc_cert_expire_time(rpc_server_->cert_expire_time());
  }
  return ret;
}

} // namespace standby
} // namespace oceanbase

#include "standby_module_common.ipp"

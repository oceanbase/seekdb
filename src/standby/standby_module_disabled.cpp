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
#include "standby/control/standby_state_store.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/oblog/ob_log.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
namespace standby
{

class StandbyModule::Impl final
{
public:
  Impl()
    : is_inited_(false),
      boot_role_(share::ObServerRole::INVALID_ROLE),
      state_store_(),
      host_(nullptr)
  {}

  int init(const StandbyConfig &config, IStandbyHost &host)
  {
    int ret = OB_SUCCESS;
    if (is_inited_) {
      ret = OB_INIT_TWICE;
    } else if (!config.is_valid()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(state_store_.init(*config.config_manager_, config.boot_role_))) {
      LOG_WARN("failed to initialize server role state store", KR(ret));
    } else {
      boot_role_ = config.boot_role_;
      host_ = &host;
      share::bind_server_service<share::IServerRoleStateProvider>(&state_store_);
      is_inited_ = true;
    }
    return ret;
  }

  int prepare_storage_replay()
  {
    int ret = OB_SUCCESS;
    share::ObServerInfo server_info;
    if (!is_inited_) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(state_store_.load(server_info))) {
      LOG_WARN("failed to load server role without standby support", KR(ret));
    } else if (!server_info.is_primary() || !server_info.is_normal_status()) {
      ret = OB_NOT_SUPPORTED;
      LOG_ERROR("binary without standby support cannot restore this server role",
          KR(ret), K(server_info));
    } else {
      ret = apply_storage_replay(share::ObServerRole::PRIMARY_ROLE, false);
    }
    return ret;
  }

  static constexpr bool supports_standby() { return false; }

  int apply_storage_replay(share::ObServerRole::Role role, bool resume_promotion)
  {
    if (!is_inited_) {
      return OB_NOT_INIT;
    } else if (role != share::ObServerRole::PRIMARY_ROLE || resume_promotion) {
      return OB_NOT_SUPPORTED;
    }
    share::set_server_role(role);
    share::set_server_recovery_mode(false);
    return OB_SUCCESS;
  }

  int activate_storage_role() { return is_inited_ ? OB_SUCCESS : OB_NOT_INIT; }
  int restore_standby_catalog() { return OB_NOT_SUPPORTED; }

  int prepare_service_start(bool need_bootstrap, const std::function<int()> &bootstrap_primary,
      const std::function<int()> &report_bootstrap)
  {
    int ret = OB_SUCCESS;
    if (!is_inited_) {
      ret = OB_NOT_INIT;
    } else if (share::ObServerRole::PRIMARY_ROLE != boot_role_) {
      ret = OB_NOT_SUPPORTED;
      LOG_ERROR("standby role requires a standby-enabled binary", KR(ret), K_(boot_role));
    } else if (need_bootstrap && OB_FAIL(state_store_.initialize())) {
      LOG_WARN("failed to initialize primary server role", KR(ret));
    } else if (need_bootstrap && OB_FAIL(bootstrap_primary())) {
      LOG_WARN("failed to bootstrap primary server", KR(ret));
    } else {
      const int tmp_ret = report_bootstrap ? report_bootstrap() : host_->report_bootstrap_telemetry();
      if (OB_SUCCESS != tmp_ret) {
        LOG_WARN("failed to report bootstrap telemetry synchronously", KR(tmp_ret));
      }
    }
    return ret;
  }

  int start_listener()
  {
    int ret = OB_SUCCESS;
    if (!is_inited_) {
      ret = OB_NOT_INIT;
    } else {
      host_->publish_rpc_cert_expire_time(0);
    }
    return ret;
  }

  int start_listener(bool)
  {
    return start_listener();
  }

  int reload_config(const bool)
  {
    return is_inited_ ? OB_SUCCESS : OB_NOT_INIT;
  }

  void destroy()
  {
    if (share::server_service<share::IServerRoleStateProvider>() == &state_store_) {
      share::unbind_server_service<share::IServerRoleStateProvider>();
    }
    state_store_.reset();
    boot_role_ = share::ObServerRole::INVALID_ROLE;
    host_ = nullptr;
    is_inited_ = false;
  }

  bool is_inited_;
  share::ObServerRole::Role boot_role_;
  StandbyStateStore state_store_;
  IStandbyHost *host_;
};

int StandbyModule::stop() { return nullptr == impl_ ? OB_NOT_INIT : OB_SUCCESS; }
int StandbyModule::wait() { return nullptr == impl_ ? OB_NOT_INIT : OB_SUCCESS; }

int StandbyModule::start() { return nullptr == impl_ ? OB_NOT_INIT : OB_SUCCESS; }

int StandbyModule::attach_log_poll() { return OB_NOT_SUPPORTED; }

int StandbyModule::copy_standby_catalog(const uint8_t *, size_t, uint16_t, uint64_t &)
{
  return OB_NOT_SUPPORTED;
}

int StandbyModule::wait_replay_ready(const std::function<bool()> &)
{
  return nullptr == impl_ ? OB_NOT_INIT : OB_SUCCESS;
}

int StandbyModule::prepare_startup_replay(bool &required, uint64_t &target)
{
  required = false;
  target = 0;
  return nullptr == impl_ ? OB_NOT_INIT : OB_SUCCESS;
}

int StandbyModule::read_startup_replay_target(bool &required, uint64_t &target)
{
  return prepare_startup_replay(required, target);
}

int StandbyModule::resume_startup_promotion() { return OB_NOT_SUPPORTED; }
int StandbyModule::prepare_promotion_replay(uint64_t, int64_t) { return OB_NOT_SUPPORTED; }
int StandbyModule::prepare_primary_storage(int64_t) { return OB_NOT_SUPPORTED; }
int StandbyModule::publish_primary_storage() { return OB_NOT_SUPPORTED; }

int StandbyModule::read_startup_replay(bool &available, uint64_t &replayed)
{
  available = false;
  replayed = 0;
  return OB_NOT_SUPPORTED;
}

int StandbyModule::read_startup_replay(share::SCN &, share::SCN &)
{
  return OB_NOT_SUPPORTED;
}

} // namespace standby
} // namespace oceanbase

#include "standby_module_common.ipp"

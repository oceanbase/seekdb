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

#ifndef OCEANBASE_STANDBY_STANDBY_MODULE_H_
#define OCEANBASE_STANDBY_STANDBY_MODULE_H_

#include <stdint.h>
#include <stddef.h>
#include <functional>
#include "standby/standby_host.h"

namespace oceanbase::share { class SCN; }

namespace oceanbase
{
namespace standby
{

class StandbyModule final
{
public:
  StandbyModule();
  ~StandbyModule();
  int init(const StandbyConfig &config, IStandbyHost &host);
  int stop();
  int wait();
  void destroy();
  int prepare_storage_replay();
  bool supports_standby() const noexcept;
  static bool available_in_build() noexcept;
  int apply_storage_replay(share::ObServerRole::Role role, bool resume_promotion);
  int activate_storage_role();
  int restore_standby_catalog();
  int copy_standby_catalog(const uint8_t *ip, size_t ip_size, uint16_t port, uint64_t &source_end);
  int prepare_service_start(bool need_bootstrap, const std::function<int()> &bootstrap_primary);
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
  int read_startup_replay(share::SCN &end, share::SCN &replayed);
  int reload_config(const bool rpc_service_enabled);
  int start_listener();
  int start_listener(bool enabled);

private:
  class Impl;
  Impl *impl_;
};

} // namespace standby
} // namespace oceanbase

#endif /* OCEANBASE_STANDBY_STANDBY_MODULE_H_ */

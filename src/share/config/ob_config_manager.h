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

#ifndef OCEANBASE_SHARE_CONFIG_OB_CONFIG_MANAGER_H_
#define OCEANBASE_SHARE_CONFIG_OB_CONFIG_MANAGER_H_

#include "share/config/ob_server_config.h"
#include "share/config/ob_reload_config.h"
#include "rust/runtime/config/include/check_callback.h"

namespace oceanbase
{

namespace share { class LocalStore; }
namespace config { struct RoleStateRecord; }

namespace common
{
class ObConfigManager
{
public:
  explicit ObConfigManager(ObReloadConfig &reload_config);
  virtual ~ObConfigManager();

  int init(share::LocalStore &store);

  // Reload config really
  int reload_config();

  int update_local();
  virtual int got_version();
  int save_configs();
  int save_internal_state(const char *name, const char *value);
  int save_server_role_state(const config::RoleStateRecord &state);
  int update_checked(const char *name, const char *value, bool reset,
                     const config::CheckCallback &callback);
  void enable_static_effect() { enable_static_effect_ = true; }
private:
  share::LocalStore *store_;
  ObReloadConfig &reload_config_func_;
  bool enable_static_effect_;
  DISALLOW_COPY_AND_ASSIGN(ObConfigManager);
};

inline ObConfigManager::ObConfigManager(ObReloadConfig &reload_config)
    : store_(nullptr),
      reload_config_func_(reload_config),
      enable_static_effect_(false)
{
}

} // namespace common
} // namespace oceanbase

#endif // OCEANBASE_SHARE_CONFIG_OB_CONFIG_MANAGER_H_

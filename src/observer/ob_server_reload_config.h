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

#ifndef OCEANBASE_OBSERVER_OB_SERVER_RELOAD_CONFIG_H_
#define OCEANBASE_OBSERVER_OB_SERVER_RELOAD_CONFIG_H_

#include "share/config/ob_reload_config.h"
#include "share/config/ob_server_config.h"
#include "share/ob_server_struct.h"

namespace oceanbase::storage_io {
struct BlockOwner;
class RuntimeConfiguration;
}

namespace oceanbase
{
namespace observer
{

class ObServerReloadConfig
  : public common::ObReloadConfig
{
public:
  ObServerReloadConfig(share::ObGlobalContext &gctx, const storage_io::BlockOwner &block_file);
  virtual ~ObServerReloadConfig();

  int operator()();
private:
  friend class storage_io::RuntimeConfiguration;
  void reload_scheduler_config_();
  void reload_memstore_freezer_config_();
private:
  share::ObGlobalContext &gctx_;
  const storage_io::BlockOwner &block_file_;
};

} // end of namespace observer
} // end of namespace oceanbase

#endif /* OB_SERVER_RELOAD_CONFIG_H */

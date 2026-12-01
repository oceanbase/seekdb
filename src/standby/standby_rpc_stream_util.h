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

#pragma once

#include "standby/rpc_transport.h"
#include "standby/restore/ob_standby_restore_rpc.h"

namespace oceanbase
{
namespace storage
{
class ObTabletHandle;
}
namespace standby
{

class StandbyRpcStreamUtil final
{
public:
  static int build_tablet_sstable_info(
      const obcall::ObCopyTabletSSTableInfoArg &tablet_arg,
      const storage::ObTabletHandle &tablet,
      const rpc::Writer *writer);
  static int build_sstable_macro_info(
      const obcall::ObCopySSTableMacroRangeInfoHeader &header,
      const obcall::ObCopySSTableMacroRangeInfoArg &arg,
      const storage::ObTabletHandle &tablet,
      const rpc::Writer *writer);
};

} // namespace standby
} // namespace oceanbase

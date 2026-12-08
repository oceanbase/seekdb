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

#include "share/ob_server_struct.h"
#include "share/rc/ob_server_runtime.h"
#include "ob_all_virtual_dump_info.h"
#include "observer/omt/ob_server_runtime.h"
#include "observer/omt/ob_server_runtime_controller.h"

namespace oceanbase
{
using namespace lib;
namespace observer
{
ObAllVirtualDumpInfo::ObAllVirtualDumpInfo()
  : is_inited_(false)
{
}

ObAllVirtualDumpInfo::~ObAllVirtualDumpInfo()
{
}

int ObAllVirtualDumpInfo::inner_get_next_row(common::ObNewRow *&row)
{
  UNUSED(row);
  return OB_NOT_SUPPORTED;
}

} /* namespace observer */
} /* namespace oceanbase */

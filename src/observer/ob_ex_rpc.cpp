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
#include "share/ob_ex_rpc.h"

namespace oceanbase {
namespace ex_rpc {
using namespace oceanbase::common;

int sync_call_internal(int64_t, std::function<int()>)
{
  return OB_NOT_SUPPORTED;
}

int async_call_internal(std::function<void()>)
{
  return OB_NOT_SUPPORTED;
}

} // namespace ex_rpc
} // namespace oceanbase

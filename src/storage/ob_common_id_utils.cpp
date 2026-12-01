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

#define USING_LOG_PREFIX STORAGE

#include "rust/config.h"
#include "ob_common_id_utils.h"
#include "common/ob_timeout_ctx.h"
#include "share/ob_share_util.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/ls/ob_trans_id_service.h"

namespace oceanbase
{
using namespace common;
using namespace share;
namespace storage
{
int ObCommonIDUtils::gen_unique_id(ObCommonID &id)
{
  int ret = OB_SUCCESS;
  ObTimeoutCtx ctx;
  const int64_t DEFAULT_TIMEOUT = config::rpc_timeout();
  id.reset();

  auto *allocator = share::server_service<transaction::ObTransIDService>();
  if (OB_ISNULL(allocator)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(share::ObShareUtil::set_default_timeout_ctx(ctx, DEFAULT_TIMEOUT))) {
  } else {
    int64_t start_id = 0;
    int64_t end_id = 0;
    do {
      if (OB_SUCC(allocator->alloc_trans_id_range(1, start_id, end_id))) {
        if (end_id != start_id + 1) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          id = ObCommonID(start_id);
        }
      } else if (OB_EAGAIN == ret) {
        if (ctx.is_timeouted()) {
          ret = OB_NEED_RETRY;
        } else {
          ob_usleep(1000);
        }
      }
    } while (OB_EAGAIN == ret);
  }

  return ret;
}

} // end namespace storage
} // end namespace oceanbase

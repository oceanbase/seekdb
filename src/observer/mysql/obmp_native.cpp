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

#include "observer/mysql/obmp_native.h"

#include "lib/utility/ob_smart_call.h"
#include "rpc/obmysql/obsm_struct.h"
#include "rpc/ob_sql_request_operator.h"
#include "rust/sql_nio.h"

namespace oceanbase::observer
{
using namespace common;
using namespace obmysql;
using sql::binding::NativeConnection;
using sql::binding::NativeConnectionResult;
namespace
{
int native_stack_bounds(size_t &low, size_t &high)
{
  void *address = nullptr;
  size_t size = 0;
  int ret = get_stackattr(address, size);
  if (OB_SUCC(ret)) {
    low = reinterpret_cast<uintptr_t>(address);
    if (size == 0 || low > UINTPTR_MAX - size) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      high = low + size;
    }
  }
  return ret;
}
} // namespace

int native_connection_error(const NativeConnectionResult &result)
{
  return nio::native_result_code(result);
}

ObServerStatusFlags native_connection_status(const NativeConnection &connection)
{
  ObServerStatusFlags status;
  status.status_flags_.OB_SERVER_STATUS_AUTOCOMMIT = connection.native_autocommit();
  status.status_flags_.OB_SERVER_STATUS_IN_TRANS = connection.native_in_transaction();
  return status;
}

int MPNative::process()
{
  int ret = OB_SUCCESS;
  auto &connection = *get_conn()->native_connection_;
  const auto &packet = static_cast<const ObMySQLRawPacket &>(req_->get_packet());
  nio::NativeStackBounds stack{};
  if ((packet.get_cmd() == COM_QUERY || packet.get_cmd() == COM_STMT_PREPARE)
      && OB_FAIL(native_stack_bounds(stack.low, stack.high))) {
    return send_error_packet(ret, nullptr);
  }
  if (OB_ISNULL(packet.get_cdata()) || 0 == packet.get_clen()) {
    return send_error_packet(OB_ERR_UNEXPECTED, nullptr);
  }
  // The command packet view skips the command byte but keeps its length.
  const rust::Slice<const uint8_t> body(
      reinterpret_cast<const uint8_t *>(packet.get_cdata() - 1), packet.get_clen());
  const auto action = nio::dispatch_native_command(
      connection, SQL_REQ_OP.get_nio_connection_handle(req_),
      req_->get_nio_request_generation(), body, stack);
  switch (action) {
    case nio::NativeCommandAction::Sent:
    case nio::NativeCommandAction::NoResponse:
      return OB_SUCCESS;
    case nio::NativeCommandAction::Close:
      disconnect();
      return OB_SUCCESS;
    default:
      force_disconnect();
      return OB_CONNECT_ERROR;
  }
}

} // namespace oceanbase::observer

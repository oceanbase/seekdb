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
using sql::binding::NativeConnectionCode;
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
  switch (result.code) {
    case NativeConnectionCode::Ok: return OB_SUCCESS;
    case NativeConnectionCode::AccessDenied: return OB_ERR_NO_DB_PRIVILEGE;
    case NativeConnectionCode::UnknownDatabase: return OB_ERR_BAD_DATABASE;
    case NativeConnectionCode::CatalogChanged: return OB_SCHEMA_EAGAIN;
    case NativeConnectionCode::Syntax: return OB_ERR_PARSE_SQL;
    case NativeConnectionCode::Unsupported: return OB_NOT_SUPPORTED;
    case NativeConnectionCode::NoDatabase: return OB_ERR_NO_DB_SELECTED;
    case NativeConnectionCode::UnknownTable: return OB_TABLE_NOT_EXIST;
    case NativeConnectionCode::UnknownColumn: return OB_ERR_BAD_FIELD_ERROR;
    case NativeConnectionCode::LoginDenied: return OB_PASSWORD_WRONG;
    case NativeConnectionCode::AccountLocked: return OB_ERR_USER_IS_LOCKED;
    case NativeConnectionCode::PeerDenied: return OB_ERR_NO_PRIVILEGE;
    case NativeConnectionCode::PasswordExpired: return OB_ERR_MUST_CHANGE_PASSWORD;
    case NativeConnectionCode::TableAccessDenied: return OB_ERR_NO_TABLE_PRIVILEGE;
    case NativeConnectionCode::OutOfRange: return OB_DATA_OUT_OF_RANGE;
    case NativeConnectionCode::NullKey: return OB_BAD_NULL_ERROR;
    case NativeConnectionCode::TooManyStatements: return OB_ERR_TOO_MANY_PS;
    case NativeConnectionCode::UnknownStatement: return OB_EER_UNKNOWN_STMT_HANDLER;
    case NativeConnectionCode::MalformedExecute: return OB_ERR_MALFORMED_PS_PACKET;
    case NativeConnectionCode::ResultTooLarge: return OB_ERR_NET_PACKET_TOO_LARGE;
    case NativeConnectionCode::Engine: return result.engine_error;
    default: return OB_ERR_UNEXPECTED;
  }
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
  NativeConnectionResult error{};
  const auto action = nio::dispatch_native_command(
      connection, SQL_REQ_OP.get_nio_connection_handle(req_),
      req_->get_nio_request_generation(), body, stack, error);
  switch (action) {
    case nio::NativeCommandAction::Sent:
    case nio::NativeCommandAction::NoResponse:
      return OB_SUCCESS;
    case nio::NativeCommandAction::Close:
      disconnect();
      return OB_SUCCESS;
    case nio::NativeCommandAction::SqlError:
      return send_error_packet(native_connection_error(error), nullptr);
    default:
      force_disconnect();
      return OB_CONNECT_ERROR;
  }
}

} // namespace oceanbase::observer

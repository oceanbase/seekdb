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
#include "rpc/obmysql/packet/ompk_eof.h"
#include "rpc/obmysql/packet/ompk_field.h"
#include "rpc/obmysql/packet/ompk_ok.h"
#include "rpc/obmysql/packet/ompk_prepare.h"

namespace oceanbase::observer
{
using namespace common;
using namespace obmysql;
using sql::binding::NativeConnection;
using sql::binding::NativeConnectionCode;
using sql::binding::NativeConnectionResult;

int native_connection_error(const NativeConnectionResult &result)
{
  switch (result.code) {
    case NativeConnectionCode::Ok: return OB_SUCCESS;
    case NativeConnectionCode::AccessDenied: return OB_ERR_NO_DB_PRIVILEGE;
    case NativeConnectionCode::UnknownDatabase: return OB_ERR_BAD_DATABASE;
    case NativeConnectionCode::CatalogChanged: return OB_SCHEMA_EAGAIN;
    case NativeConnectionCode::Syntax: return OB_ERR_PARSE_SQL;
    case NativeConnectionCode::Unsupported: return OB_NOT_SUPPORTED;
    case NativeConnectionCode::TooManyStatements: return OB_ERR_TOO_MANY_PS;
    case NativeConnectionCode::UnknownStatement: return OB_EER_UNKNOWN_STMT_HANDLER;
    case NativeConnectionCode::Engine: return result.engine_error;
    default: return OB_ERR_UNEXPECTED;
  }
}

ObServerStatusFlags native_connection_status(const NativeConnection &connection)
{
  ObServerStatusFlags status;
  status.status_flags_.OB_SERVER_STATUS_AUTOCOMMIT = true;
  status.status_flags_.OB_SERVER_STATUS_IN_TRANS = connection.native_in_transaction();
  return status;
}

int MPNative::process()
{
  int ret = OB_SUCCESS;
  auto &connection = *get_conn()->native_connection_;
  const auto &packet = static_cast<const ObMySQLRawPacket &>(req_->get_packet());
  ObString text;
  if (packet.get_cmd() == COM_INIT_DB || packet.get_cmd() == COM_QUERY
      || packet.get_cmd() == COM_STMT_PREPARE) {
    if (OB_FAIL(packet.get_command_field(0, text))) {
      return send_error_packet(ret, nullptr);
    }
  }
  const auto data = rust::Slice<const uint8_t>(
      reinterpret_cast<const uint8_t *>(text.ptr()), text.length());
  NativeConnectionResult result{};
  switch (packet.get_cmd()) {
    case COM_INIT_DB:
      result = connection.native_use_database(data);
      break;
    case COM_QUERY:
      result = connection.native_transaction_command(data, 60UL * 1000 * 1000);
      break;
    case COM_STMT_PREPARE: {
      void *address = nullptr;
      size_t size = 0;
      if (OB_FAIL(get_stackattr(address, size))) {
        break;
      }
      const uintptr_t low = reinterpret_cast<uintptr_t>(address);
      if (size == 0 || low > UINTPTR_MAX - size) {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
      result = connection.native_prepare(data, low, low + size);
      if (NativeConnectionCode::Ok == result.code) {
        return reply_to_prepare(result.statement_id, result.count,
                                native_connection_status(connection));
      }
      break;
    }
    case COM_STMT_CLOSE:
      connection.native_close_statement(static_cast<uint32_t>(packet.get_command_scalar0()));
      return OB_SUCCESS;
    case COM_STMT_EXECUTE:
      result = connection.native_execute_status(static_cast<uint32_t>(packet.get_command_scalar0()));
      break;
    case COM_PING:
      break;
    case COM_QUIT:
      disconnect();
      return OB_SUCCESS;
    default:
      result.code = NativeConnectionCode::Unsupported;
      break;
  }
  if (OB_SUCC(ret)) {
    ret = native_connection_error(result);
  }
  if (OB_SUCC(ret)) {
    OMPKOK ok;
    ok.set_capability(get_conn()->cap_flags_);
    ok.set_server_status(native_connection_status(connection));
    ret = response_packet(ok);
  } else {
    ret = send_error_packet(ret, nullptr);
  }
  return ret;
}

int MPNative::reply_to_prepare(uint32_t statement_id, uint16_t count,
                               const ObServerStatusFlags &status)
{
  int ret = OB_SUCCESS;
  OMPKPrepare prepare;
  prepare.set_statement_id(statement_id);
  prepare.set_column_num(count);
  prepare.set_param_num(count);
  if (OB_FAIL(response_packet(prepare))) {
  } else {
    ObMySQLField field;
    field.cname_ = ObString("?");
    field.type_ = MYSQL_TYPE_VAR_STRING;
    field.charsetnr_ = CS_TYPE_UTF8MB4_GENERAL_CI;
    field.length_ = UINT16_MAX;
    OMPKEOF eof;
    eof.set_server_status(status);
    for (int group = 0; OB_SUCC(ret) && group < 2; ++group) {
      for (uint16_t i = 0; OB_SUCC(ret) && i < count; ++i) {
        OMPKField packet(field);
        ret = response_packet(packet);
      }
      if (OB_SUCC(ret) && !get_conn()->cap_flags_.cap_flags_.OB_CLIENT_DEPRECATE_EOF) {
        ret = response_packet(eof);
      }
    }
  }
  return ret;
}

} // namespace oceanbase::observer

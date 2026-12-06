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

#include "lib/container/ob_se_array.h"
#include "lib/utility/ob_smart_call.h"
#include "rpc/obmysql/obsm_struct.h"
#include "rpc/obmysql/packet/ompk_eof.h"
#include "rpc/obmysql/packet/ompk_field.h"
#include "rpc/obmysql/packet/ompk_ok.h"
#include "rpc/obmysql/packet/ompk_prepare.h"
#include "rpc/obmysql/packet/ompk_resheader.h"
#include "rust/sql_nio.h"

namespace oceanbase::observer
{
using namespace common;
using namespace obmysql;
using sql::binding::NativeConnection;
using sql::binding::NativeConnectionCode;
using sql::binding::NativeConnectionResult;
using sql::binding::NativeColumnType;
using sql::binding::NativeKeyKind;
using sql::binding::NativeKeyValue;
using sql::binding::NativePointColumn;
using sql::binding::NativePointParameter;
using sql::binding::NativePointRow;
using sql::binding::NativeTextColumn;
using sql::binding::NativeTextResult;

namespace
{
ObString point_bytes(const rust::Vec<uint8_t> &bytes)
{
  return ObString(bytes.size(), reinterpret_cast<const char *>(bytes.data()));
}

ObMySQLField point_field(const NativePointColumn &column)
{
  ObMySQLField field;
  field.dname_ = point_bytes(column.database);
  field.tname_ = point_bytes(column.table);
  field.org_tname_ = point_bytes(column.original_table);
  field.cname_ = point_bytes(column.name);
  field.org_cname_ = point_bytes(column.original_name);
  field.charsetnr_ = CS_TYPE_BINARY;
  field.length_ = column.size;
  field.type_ = MYSQL_TYPE_VAR_STRING;
  field.flags_ = BINARY_FLAG | (column.nullable ? 0 : NOT_NULL_FLAG);
  return field;
}

ObMySQLField text_field(const NativeTextColumn &column)
{
  ObMySQLField field = point_field(column.field);
  switch (column.kind) {
    case NativeColumnType::Signed8: field.type_ = MYSQL_TYPE_TINY; break;
    case NativeColumnType::Signed16: field.type_ = MYSQL_TYPE_SHORT; break;
    case NativeColumnType::Signed24: field.type_ = MYSQL_TYPE_INT24; break;
    case NativeColumnType::Signed32: field.type_ = MYSQL_TYPE_LONG; break;
    case NativeColumnType::Signed64: field.type_ = MYSQL_TYPE_LONGLONG; break;
    case NativeColumnType::Utf8mb4GeneralCi:
      field.charsetnr_ = CS_TYPE_UTF8MB4_GENERAL_CI;
      break;
    case NativeColumnType::Other: field.type_ = MYSQL_TYPE_NULL; break;
    default: break;
  }
  if (column.kind != NativeColumnType::Varbinary) {
    field.flags_ &= ~BINARY_FLAG;
  }
  if (column.is_unsigned) {
    field.flags_ |= UNSIGNED_FLAG;
  }
  return field;
}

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
  ObString text;
  if (packet.get_cmd() == COM_INIT_DB || packet.get_cmd() == COM_QUERY
      || packet.get_cmd() == COM_STMT_PREPARE) {
    if (OB_FAIL(packet.get_command_field(0, text))) {
      return send_error_packet(ret, nullptr);
    }
  }
  const auto data = rust::Slice<const uint8_t>(
      reinterpret_cast<const uint8_t *>(text.ptr()), text.length());
  size_t low = 0;
  size_t high = 0;
  if ((packet.get_cmd() == COM_QUERY || packet.get_cmd() == COM_STMT_PREPARE)
      && OB_FAIL(native_stack_bounds(low, high))) {
    return send_error_packet(ret, nullptr);
  }
  NativeConnectionResult result{};
  NativeTextResult query{};
  switch (packet.get_cmd()) {
    case COM_INIT_DB:
      result = connection.native_use_database(data);
      break;
    case COM_QUERY:
      result = connection.native_query(data, 60UL * 1000 * 1000, low, high, query);
      break;
    case COM_STMT_PREPARE: {
      rust::Vec<NativePointColumn> columns;
      result = connection.native_prepare(data, low, high, columns);
      if (NativeConnectionCode::Ok == result.code) {
        return reply_to_prepare(result.statement_id, result.count, columns,
                                native_connection_status(connection));
      }
      break;
    }
    case COM_STMT_CLOSE:
      connection.native_close_statement(static_cast<uint32_t>(packet.get_command_scalar0()));
      return OB_SUCCESS;
    case COM_STMT_EXECUTE:
      return execute_point(connection, packet);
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
  if (OB_SUCC(ret) && !query.columns.empty()) {
    return reply_to_query(query, native_connection_status(connection));
  }
  if (OB_SUCC(ret)) {
    OMPKOK ok;
    ok.set_capability(get_conn()->cap_flags_);
    ok.set_server_status(native_connection_status(connection));
    ok.set_affected_rows(get_conn()->cap_flags_.cap_flags_.OB_CLIENT_FOUND_ROWS
        ? result.matched_rows : result.affected_rows);
    ret = response_packet(ok);
  } else {
    ret = send_error_packet(ret, nullptr);
  }
  return ret;
}

int MPNative::reply_to_query(const NativeTextResult &result, const ObServerStatusFlags &status)
{
  int ret = OB_SUCCESS;
  ObSEArray<nio::NioMysqlCellView, 16> cells;
  OMPKResheader header;
  header.set_field_count(result.columns.size());
  OMPKEOF eof;
  eof.set_server_status(status);
  if (OB_FAIL(cells.prepare_allocate(result.columns.size())) || OB_FAIL(response_packet(header))) {
  }
  for (size_t i = 0; OB_SUCC(ret) && i < result.columns.size(); ++i) {
    const ObMySQLField metadata = text_field(result.columns[i]);
    OMPKField field(metadata);
    ret = response_packet(field);
  }
  if (OB_SUCC(ret)) {
    ret = response_packet(eof);
  }
  for (size_t i = 0; OB_SUCC(ret) && i < result.rows.size(); ++i) {
    const auto &row = result.rows[i];
    if (row.cells.size() != result.columns.size()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (size_t j = 0; j < row.cells.size(); ++j) {
        const auto &value = row.cells[j];
        auto &cell = cells.at(j);
        cell = {};
        cell.kind = static_cast<uint8_t>(value.is_null ? nio::CellKind::Null : nio::CellKind::LenencBytes);
        if (!value.is_null) {
          cell.bytes = {reinterpret_cast<const char *>(value.bytes.data()), static_cast<int64_t>(value.bytes.size())};
        }
      }
      const nio::NioMysqlRowView view{cells.get_data(), cells.count(), static_cast<uint32_t>(nio::RowProtocol::Text), 0};
      ret = packet_sender_.response_row_view(view);
    }
  }
  if (OB_SUCC(ret)) {
    ret = response_packet(eof);
  }
  if (OB_FAIL(ret)) {
    force_disconnect();
  }
  return ret;
}

int MPNative::reply_to_prepare(uint32_t statement_id, uint16_t count,
                               const rust::Vec<NativePointColumn> &columns,
                               const ObServerStatusFlags &status)
{
  int ret = OB_SUCCESS;
  OMPKPrepare prepare;
  prepare.set_statement_id(statement_id);
  prepare.set_column_num(columns.empty() ? count : columns.size());
  prepare.set_param_num(count);
  if (OB_FAIL(response_packet(prepare))) {
  } else {
    ObMySQLField field;
    field.cname_ = ObString("?");
    field.type_ = columns.empty() ? MYSQL_TYPE_VAR_STRING : MYSQL_TYPE_LONGLONG;
    field.charsetnr_ = CS_TYPE_UTF8MB4_GENERAL_CI;
    field.length_ = UINT16_MAX;
    OMPKEOF eof;
    eof.set_server_status(status);
    for (int group = 0; OB_SUCC(ret) && group < 2; ++group) {
      const bool result_fields = group == 1 && !columns.empty();
      const size_t group_size = result_fields ? columns.size() : count;
      for (size_t i = 0; OB_SUCC(ret) && i < group_size; ++i) {
        const ObMySQLField metadata = result_fields ? point_field(columns[i]) : field;
        OMPKField packet(metadata);
        ret = response_packet(packet);
      }
      if (OB_SUCC(ret) && !get_conn()->cap_flags_.cap_flags_.OB_CLIENT_DEPRECATE_EOF) {
        ret = response_packet(eof);
      }
    }
  }
  return ret;
}

int MPNative::execute_point(NativeConnection &connection, const ObMySQLRawPacket &packet)
{
  const auto id = static_cast<uint32_t>(packet.get_command_scalar0());
  NativePointParameter parameter{};
  int ret = native_connection_error(connection.native_point_parameter(id, parameter));
  if (OB_FAIL(ret)) {
    return send_error_packet(ret, nullptr);
  }
  ObString tail;
  if (packet.get_command_scalar2() != 0 || packet.get_command_scalar1() != 1) {
    return send_error_packet(OB_NOT_SUPPORTED, nullptr);
  }
  if (OB_FAIL(packet.get_command_field(0, tail))) {
    return send_error_packet(ret, nullptr);
  }

  const nio::NioMysqlExecuteParamMeta cached{parameter.mysql_type, parameter.type_flags, 0};
  nio::NioMysqlExecuteParam value{};
  nio::NioMysqlExecuteParseResult parsed{};
  const auto parse = static_cast<nio::ExecuteStatus>(nio::parse_mysql_execute_params(
      tail.ptr(), tail.length(), 1, &cached, parameter.present ? 1 : 0,
      nullptr, 0, &value, 1, &parsed));
  if (parse != nio::ExecuteStatus::Ok) {
    return send_error_packet(parse == nio::ExecuteStatus::Unsupported
        ? OB_NOT_SUPPORTED : OB_ERR_MALFORMED_PS_PACKET, nullptr);
  }

  NativeKeyValue key{NativeKeyKind::Null, value.value};
  switch (static_cast<nio::ExecuteKind>(value.kind)) {
    case nio::ExecuteKind::Null: break;
    case nio::ExecuteKind::I64: key.kind = NativeKeyKind::Signed; break;
    case nio::ExecuteKind::U64: key.kind = NativeKeyKind::Unsigned; break;
    default: return send_error_packet(OB_NOT_SUPPORTED, nullptr);
  }
  NativePointRow row{};
  rust::Vec<NativePointColumn> columns;
  const NativePointParameter new_parameter{value.mysql_type, value.type_flags, true};
  ret = native_connection_error(connection.native_point_select(id, key, new_parameter, columns, row));
  if (OB_FAIL(ret)) {
    return send_error_packet(ret, nullptr);
  }
  if (columns.size() != 1) {
    return send_error_packet(OB_ERR_UNEXPECTED, nullptr);
  }

  OMPKResheader header;
  header.set_field_count(1);
  const ObMySQLField metadata = point_field(columns[0]);
  OMPKField field(metadata);
  OMPKEOF eof;
  eof.set_server_status(native_connection_status(connection));
  if (OB_FAIL(response_packet(header)) || OB_FAIL(response_packet(field))
      || OB_FAIL(response_packet(eof))) {
  } else if (row.found && OB_FAIL(packet_sender_.response_binary_value(
      point_bytes(row.payload), row.is_null))) {
  } else if (OB_FAIL(response_packet(eof))) {
  }
  if (OB_FAIL(ret)) {
    force_disconnect();
  }
  return ret;
}

} // namespace oceanbase::observer

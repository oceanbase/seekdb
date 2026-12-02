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

#define USING_LOG_PREFIX PL
#include "ob_pl_exception_handling.h"
#include "pl_source_location.h"
#include "lib/oblog/ob_warning_buffer.h"
#include "sql/session/ob_sql_session_info.h"

namespace oceanbase
{
using namespace common;

namespace pl
{

PLSourceLocation pl_source_location(const ObString &source, size_t offset)
{
  PLSourceLocation location;
  for (size_t i = 0; i < offset && i < static_cast<size_t>(source.length()); ++i) {
    if (source.ptr()[i] == '\n') {
      ++location.first_line_;
      location.first_column_ = 0;
    } else {
      ++location.first_column_;
    }
  }
  return location;
}

int record_pl_error_location(sql::ObSQLSessionInfo &session_info, PLSourceLocation location,
                             const ObString &db_name, const ObString &package_name, const ObString &name)
{
  int ret = OB_SUCCESS;
  // PL error lines are 1-based while internal positions are 0-based.
  const int32_t line = location.first_line_ + 1;
  const int32_t col = location.first_column_ + 1;
  const ObWarningBuffer *buf = ob_get_tsi_warning_buffer();
  if (nullptr != buf && buf->get_error_line() == 0) {
    ObSqlString &err_msg = session_info.get_pl_exact_err_msg();
    err_msg.reset();
    OZ (err_msg.append_fmt("\nat "));
    if (OB_SUCC(ret) && name.case_compare("__anonymous_block__") != 0) {
      if (!db_name.empty()) {
        OZ (err_msg.append_fmt("%.*s.", db_name.length(), db_name.ptr()));
      }
      if (!package_name.empty()) {
        if (!session_info.is_for_trigger_package() && !name.empty()) {
          OZ (err_msg.append_fmt("%.*s.", package_name.length(), package_name.ptr()));
        } else {
          OZ (err_msg.append_fmt("%.*s", package_name.length(), package_name.ptr()));
        }
      }
      if (!name.empty() && !session_info.is_for_trigger_package()) {
        OZ (err_msg.append_fmt("%.*s", name.length(), name.ptr()));
      }
    }
    OZ (err_msg.append_fmt(" line : %d, col : %d", line, col));
    LOG_USER_ERROR_LINE_COLUMN(line, col);
  }
  return ret;
}

ObPLConditionType ObPLEH::eh_classify_exception(const char *sql_state)
{
  ObPLConditionType type = INVALID_TYPE;
  if (NULL != sql_state) {
    if ('0' == sql_state[0] && '0' == sql_state[1]) {
      type = INVALID_TYPE;
    } else if ('0' == sql_state[0] && '1' == sql_state[1]) {
      type = SQL_WARNING;
    } else if ('0' == sql_state[0] && '2' == sql_state[1]) {
      type = NOT_FOUND;
    } else {
      type = SQL_EXCEPTION;
    }
  }
  return type;
}

}  // namespace pl
}  // namespace oceanbase

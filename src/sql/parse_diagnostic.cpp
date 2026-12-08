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

#define USING_LOG_PREFIX SQL_PARSER
#include "sql/parse_diagnostic.h"
#include <algorithm>
#include <string>
#include "lib/oblog/ob_log.h"
#include "share/ob_errno.h"

namespace oceanbase::sql {
int report_parse_error(const common::ObString &sql, const size_t offset, const size_t end)
{
  int line = 1;
  int column = 1;
  for (size_t i = 0; i < offset; ++i) {
    if (sql.ptr()[i] == '\n') {
      ++line;
      column = 1;
    } else if ((static_cast<unsigned char>(sql.ptr()[i]) & 0xc0) != 0x80) {
      ++column;
    }
  }
  size_t length = std::min<size_t>(80, sql.length() - offset);
  while (length > 0 && offset + length < sql.length()
         && (static_cast<unsigned char>(sql.ptr()[offset + length]) & 0xc0) == 0x80) {
    --length;
  }
  std::string description = ob_errpkt_strerror(OB_ERR_PARSER_SYNTAX);
  if (offset == static_cast<size_t>(sql.length())) description += "; unexpected end of input";
  if (offset < static_cast<size_t>(sql.length())) {
    description += " near '";
    for (size_t i = 0; i < length; ++i) {
      if (sql.ptr()[offset + i] == '\0') description += "\\0";
      else description.push_back(sql.ptr()[offset + i]);
    }
    description += "'";
  }
  description += " at line " + std::to_string(line);
  common::log_user_message(common::USER_ERROR, OB_ERR_PARSE_SQL, "%s", description.c_str());
  LOG_WARN_RET(OB_ERR_PARSE_SQL, "SQL syntax error", "span_start", offset,
      "span_end", end, "line", line, "column", column);
  return common::OB_ERR_PARSE_SQL;
}

} // namespace oceanbase::sql

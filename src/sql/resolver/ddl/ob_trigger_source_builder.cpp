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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ddl/ob_trigger_source_builder.h"
#include "rust/pl_runtime.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_trigger_info.h"
#include "common/timezone/ob_time_convert.h"
#include "lib/charset/ob_charset.h"
#include "lib/string/ob_sql_string.h"
#include "share/schema/ob_table_schema.h"
#include "sql/parse_diagnostic.h"
#include "sql/parser_stack.h"

#define MODE_DELIMITER  ('`')

/************************* mysql mode package *************************/
#define SPEC_BEGIN_MYSQL \
  "PACKAGE %c%.*s%c \n"
#define SPEC_BEFORE_ROW_MYSQL \
  "PROCEDURE before_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, INOUT NEW %c%.*s%c.%c%.*s%c%%ROWTYPE);\n"
#define SPEC_AFTER_ROW_MYSQL \
  "PROCEDURE after_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, IN NEW %c%.*s%c.%c%.*s%c%%ROWTYPE);\n"
#define SPEC_END_MYSQL \
  "END;\n"

#define PACKAGE_SPEC_FMT_MYSQL \
  SPEC_BEGIN_MYSQL \
  SPEC_BEFORE_ROW_MYSQL \
  SPEC_AFTER_ROW_MYSQL \
  SPEC_END_MYSQL

#define BODY_BEGIN_MYSQL \
  "PACKAGE BODY %c%.*s%c \n"
#define BODY_BEFORE_ROW_MYSQL \
  "PROCEDURE before_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, INOUT NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "BEGIN\n" \
  "%.*s%s" \
  "END;\n"
#define BODY_AFTER_ROW_MYSQL \
  "PROCEDURE after_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, IN NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "BEGIN\n" \
  "%.*s%s" \
  "END;\n"
#define BODY_END_MYSQL \
  "END;\n"

#define PACKAGE_BODY_FMT_MYSQL \
  BODY_BEGIN_MYSQL \
  BODY_BEFORE_ROW_MYSQL \
  BODY_AFTER_ROW_MYSQL \
  BODY_END_MYSQL  \
/************************* mysql mode package *************************/

/************************* mysql mode procedure *************************/
#define TRIGGER_PROCEDURE_MYSQL \
  "CREATE PROCEDURE %c%.*s%c(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, %.*s NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "%.*s \n"
/************************* mysql mode procedure *************************/

namespace oceanbase
{
namespace sql
{
using namespace common;
using namespace share::schema;

void ObTriggerSourceBuilder::calculate_source_sizes(const ObTriggerInfo &trigger_info,
                                             const ObString &base_object_database,
                                             const ObString &base_object_name,
                                             int64_t &spec_size, int64_t &body_size)
{
  const int64_t spec_params_size = trigger_info.get_trigger_name().length() +
                                   base_object_database.length() * 4 +
                                   base_object_name.length() * 4;
  const int64_t body_params_size = spec_params_size + trigger_info.get_trigger_body().length();
  spec_size = STRLEN(PACKAGE_SPEC_FMT_MYSQL) + spec_params_size;
  body_size = STRLEN(PACKAGE_BODY_FMT_MYSQL) + body_params_size;
  return;
}

int ObTriggerSourceBuilder::fill_package_spec(const ObTriggerInfo &trigger_info,
                                            const ObString &base_object_database,
                                            const ObString &base_object_name,
                                            const int64_t spec_size,
                                            ObString &spec_source,
                                            ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  const ObString &trigger_name = trigger_info.get_trigger_name();
  char delimiter = MODE_DELIMITER;
  char *buf = static_cast<char *>(alloc.alloc(spec_size));
  int64_t buf_len = spec_size;
  int64_t pos = 0;
  OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
  OZ (BUF_PRINTF(SPEC_BEGIN_MYSQL,
                 delimiter, trigger_name.length(), trigger_name.ptr(), delimiter));
  if (OB_SUCC(ret)) {
    OZ (fill_row_routine_spec(SPEC_BEFORE_ROW_MYSQL,
                              trigger_info, base_object_database,
                              base_object_name, buf, buf_len, pos, true));
    OZ (fill_row_routine_spec(SPEC_AFTER_ROW_MYSQL,
                              trigger_info, base_object_database,
                              base_object_name, buf, buf_len, pos, false));
  }
  OZ (BUF_PRINTF(SPEC_END_MYSQL));
  OX (spec_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  OX (LOG_DEBUG("TRIGGER", K(spec_source)));
  return ret;
}

int ObTriggerSourceBuilder::fill_package_body(const ObTriggerInfo &trigger_info,
                                            const ObString &base_object_database,
                                            const ObString &base_object_name,
                                            const int64_t body_size,
                                            const TriggerContext &trigger_ctx,
                                            ObString &body_source,
                                            ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  const ObString &trigger_name = trigger_info.get_trigger_name();
  char delimiter = MODE_DELIMITER;
  char *buf = static_cast<char *>(alloc.alloc(body_size));
  int64_t buf_len = body_size;
  int64_t pos = 0;
  OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
  OZ (BUF_PRINTF(BODY_BEGIN_MYSQL,
                 delimiter, trigger_name.length(), trigger_name.ptr(), delimiter));
  if (OB_SUCC(ret)) {
    OZ (fill_row_routine_body(trigger_info, base_object_database, base_object_name,
                              trigger_ctx, buf, buf_len, pos, true));
    OZ (fill_row_routine_body(trigger_info, base_object_database, base_object_name,
                              trigger_ctx, buf, buf_len, pos, false));
  }
  OZ (BUF_PRINTF(BODY_END_MYSQL));
  OX (body_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  return ret;
}


int ObTriggerSourceBuilder::generate_simple(const ObTriggerInfo &trigger_info,
                                             const ObString &base_object_database,
                                             const ObString &base_object_name,
                                             const ObString &trigger_body,
                                             const ObDataTypeCastParams &dtc_params,
                                             ObString &spec_source,
                                             ObString &body_source,
                                             ObIAllocator &alloc,
                                             const PackageSourceType type)
{
  int ret = OB_SUCCESS;
  ObString *declare_str = NULL;
  ObString *execute_str = NULL;
  ObString *tg_body = NULL;
  TriggerContext trigger_ctx;
  int64_t spec_size = 0;
  int64_t body_size = 0;

  OX (trigger_ctx.select_simple_sections(trigger_info, declare_str, execute_str, tg_body));
  OX (LOG_DEBUG("TRIGGER", K(*declare_str), K(*execute_str)));
  OV (OB_NOT_NULL(declare_str) && OB_NOT_NULL(execute_str) && OB_NOT_NULL(tg_body));

  OX (*tg_body = trigger_body);
  OZ (ObCharset::charset_convert(alloc, *tg_body, dtc_params.connection_collation_, CS_TYPE_UTF8MB4_BIN, *tg_body));
  OX (calculate_source_sizes(trigger_info, base_object_database, base_object_name, spec_size, body_size));
  if (BODY_ONLY != type) {
    OZ (fill_package_spec(trigger_info, base_object_database, base_object_name,
                          spec_size, spec_source, alloc));
  }
  if (SPEC_ONLY != type) {
    OZ (fill_package_body(trigger_info, base_object_database, base_object_name,
                          body_size, trigger_ctx, body_source, alloc));
  }
  OX (LOG_INFO("TRIGGER", K(spec_source), K(body_source)));
  return ret;
}


static int read_stored_trigger(const ObTriggerInfo &trigger, pl::runtime::StoredTriggerText &result)
{
  using namespace pl::runtime;
  const ObString source = trigger.get_trigger_body();
  return run_parser<TriggerStackBounds>([&](TriggerStackBounds bounds, bool &stack_limit) -> int {
    result = pl::runtime::read_stored_trigger({reinterpret_cast<const uint8_t *>(source.ptr()), static_cast<size_t>(source.length())},
        read_parser_mode<TriggerTextMode>(trigger.get_sql_mode()), bounds);
    switch (result.status) {
      case TriggerTextStatus::Ok: return OB_SUCCESS;
      case TriggerTextStatus::Empty: return OB_ERR_EMPTY_QUERY;
      case TriggerTextStatus::StackLimit:
        stack_limit = true;
        return OB_SIZE_OVERFLOW;
      default: return report_parse_error(ObString(result.source.size(), reinterpret_cast<const char *>(result.source.data())), result.error_start, result.error_end);
    }
  });
}

int ObTriggerSourceBuilder::generate_package_source(const uint64_t tg_package_id,
                                      common::ObString &source,
                                      bool is_header,
                                      share::schema::ObSchemaGetterGuard &schema_guard,
                                      common::ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  pl::runtime::StoredTriggerText text;
  const ObTriggerInfo *trigger_info = nullptr;
  OZ (schema_guard.get_trigger_info(ObTriggerInfo::get_package_trigger_id(tg_package_id), trigger_info));
  CK (OB_NOT_NULL(trigger_info));
  if (OB_SUCC(ret)) {
    OZ (read_stored_trigger(*trigger_info, text));
    const ObSimpleTableSchemaV2 *table_schema = nullptr;
    const ObDatabaseSchema *base_db_schema = nullptr;
    ObString spec_source;
    ObString body_source;
    OZ (schema_guard.get_simple_table_schema(trigger_info->get_base_object_id(), table_schema));
    CK (OB_NOT_NULL(table_schema));
    OZ (schema_guard.get_database_schema(table_schema->get_database_id(), base_db_schema));
    CK (OB_NOT_NULL(base_db_schema));
    if (OB_SUCC(ret)) {
      const ObString body(text.body_end - text.body_start,
          reinterpret_cast<const char *>(text.source.data() + text.body_start));
      OZ (generate_simple(*trigger_info, base_db_schema->get_database_name_str(),
                           table_schema->get_table_name_str(), body,
                           ObDataTypeCastParams(), spec_source, body_source,
                           alloc, is_header ? SPEC_ONLY : BODY_ONLY));
    }
    OX (source = is_header ? spec_source : body_source);
  }
  return ret;
}

int ObTriggerSourceBuilder::replace_table_name_in_body(ObTriggerInfo &trigger_info,
                                              common::ObIAllocator &alloc,
                                              const common::ObString &base_object_database,
                                              const common::ObString &base_object_name)
{
  UNUSED(alloc);
  UNUSED(base_object_database);
  int ret = OB_SUCCESS;
  pl::runtime::StoredTriggerText text;
  OZ (read_stored_trigger(trigger_info, text));
  if (OB_SUCC(ret)) {
    const ObString source(text.source.size(), reinterpret_cast<const char *>(text.source.data()));
    ObSqlString rewritten;
    OZ (rewritten.append(source.ptr(), text.table_start));
    OZ (rewritten.append("`"));
    for (int64_t i = 0; OB_SUCC(ret) && i < base_object_name.length(); ++i) {
      if (base_object_name.ptr()[i] == '`') {
        OZ (rewritten.append("``"));
      } else {
        OZ (rewritten.append(base_object_name.ptr() + i, 1));
      }
    }
    OZ (rewritten.append("`"));
    OZ (rewritten.append(source.ptr() + text.table_end, source.length() - text.table_end));
    OZ (trigger_info.set_trigger_body(rewritten.string()));
  }
  return ret;
}


int ObTriggerSourceBuilder::build_package_source(
    ObTriggerInfo &trigger_info,
    const ObString &base_object_database,
    const ObString &base_object_name,
    const ObString &trigger_body,
    const ObDataTypeCastParams &dtc_params)
{

  int ret = OB_SUCCESS;
  ObString spec_source;
  ObString body_source;
  ObIAllocator *allocator = trigger_info.get_allocator();
  OV (OB_NOT_NULL(allocator));
  if (OB_SUCC(ret)) {
    OZ (generate_simple(trigger_info, base_object_database, base_object_name,
                        trigger_body, dtc_params,
                        spec_source, body_source, *allocator));
  }
  OZ (trigger_info.set_package_spec_source(spec_source));
  OZ (trigger_info.set_package_body_source(body_source));
  return ret;
}

int ObTriggerSourceBuilder::build_procedure_source(
    const ObTriggerInfo &trigger_info,
    ObIAllocator &allocator,
    const common::ObString &base_object_database,
    const common::ObString &base_object_name,
    const ObString &trigger_body,
    const ObDataTypeCastParams &dtc_params,
    ObString &procedure_source)
{
  int ret = OB_SUCCESS;
  ObString proc_source;
  int64_t proc_size = 0;
  int64_t proc_params_size;
  ObString tg_body;
  char *buf = NULL;
  int64_t buf_len = 0;
  int64_t pos = 0;
  char delimiter = MODE_DELIMITER;
  int32_t param_new_inout_len = trigger_info.has_after_row_point() ? 2 : 5; // IN or INOUT
  tg_body = trigger_body;
  if (OB_SUCC(ret)) {
    proc_params_size = trigger_info.get_trigger_name().length() +
                       base_object_database.length() * 2 +
                       base_object_name.length() * 2 +
                       param_new_inout_len;
    proc_size = proc_params_size + tg_body.length() + STRLEN(TRIGGER_PROCEDURE_MYSQL);
    buf = static_cast<char *>(allocator.alloc(proc_size));
    buf_len = proc_size;
    OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
    OZ (BUF_PRINTF(TRIGGER_PROCEDURE_MYSQL,
                   delimiter, trigger_info.get_trigger_name().length(),
                   trigger_info.get_trigger_name().ptr(), delimiter,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   param_new_inout_len, trigger_info.has_after_row_point() ? "IN" : "INOUT",
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   tg_body.length(), tg_body.ptr()));
    OX (procedure_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  }
  return ret;
}


void ObTriggerSourceBuilder::TriggerContext::select_simple_sections(
    const ObTriggerInfo &trigger_info,
    ObString *&declaration,
    ObString *&execution,
    ObString *&body)
{
  if (trigger_info.has_before_row_point()) {
    declaration = &before_row_declare_;
    execution = &before_row_execute_;
  } else if (trigger_info.has_after_row_point()) {
    declaration = &after_row_declare_;
    execution = &after_row_execute_;
  }
  body = &trigger_body_;
}

int ObTriggerSourceBuilder::fill_row_routine_body(const ObTriggerInfo &trigger_info,
                                         const ObString &base_object_database,
                                         const ObString &base_object_name,
                                         const TriggerContext &trigger_ctx,
                                         char *buf, int64_t buf_len, int64_t &pos,
                                         const bool is_before_row)
{
  int ret = OB_SUCCESS;
  char delimiter = MODE_DELIMITER;
  const char *body_fmt = is_before_row ? BODY_BEFORE_ROW_MYSQL : BODY_AFTER_ROW_MYSQL;
  OV (OB_NOT_NULL(body_fmt));
  OV (OB_NOT_NULL(buf));
  OV (!base_object_database.empty());
  OV (!base_object_name.empty());
  if (OB_FAIL(ret)) {

  } else {
    const ObString &tg_body = is_before_row ? (trigger_info.has_before_row_point() ? trigger_ctx.trigger_body_ : "")
                                            : (trigger_info.has_after_row_point() ? trigger_ctx.trigger_body_ : "");
    OZ (BUF_PRINTF(body_fmt,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   tg_body.length(), tg_body.ptr(), tg_body.empty() ? "" : ";\n"));
  }
  return ret;
}

int ObTriggerSourceBuilder::fill_row_routine_spec(const char *spec_fmt,
                                         const ObTriggerInfo &trigger_info,
                                         const ObString &base_object_database,
                                         const ObString &base_object_name,
                                         char *buf, int64_t buf_len, int64_t &pos,
                                         const bool is_before_row)
{
  int ret = OB_SUCCESS;
  char delimiter = MODE_DELIMITER;
  OV (OB_NOT_NULL(spec_fmt));
  OV (OB_NOT_NULL(buf));
  OV (!base_object_database.empty());
  OV (!base_object_name.empty());
  OZ (BUF_PRINTF(spec_fmt,
                 delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                 delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                 delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                 delimiter, base_object_name.length(), base_object_name.ptr(), delimiter));
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

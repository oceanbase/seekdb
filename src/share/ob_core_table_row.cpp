/*
 * Copyright (c) 2026 OceanBase.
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

#define USING_LOG_PREFIX SHARE

#include "share/ob_core_table_row.h"
#include "common/timezone/ob_time_convert.h"
#include "lib/utility/ob_sort.h"

namespace oceanbase::share
{
using namespace common;

static int copy_core_string(ObIAllocator &arena, const ObString &src, ObString &dest)
{
  if (src.empty()) {
    dest = src.ptr() == nullptr ? ObString() : ObString("");
    return OB_SUCCESS;
  }
  return ob_write_string(arena, src, dest, true);
}

int ObCoreTableCell::deep_copy(ObIAllocator &arena, const ObCoreTableCell &src)
{
  int ret = OB_SUCCESS;
  if (!src.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(copy_core_string(arena, src.name_, name_))) {
  } else if (OB_FAIL(copy_core_string(arena, src.value_, value_))) {
  } else {
    is_hex_value_ = src.is_hex_value_;
  }
  return ret;
}

CoreTableRow::CoreTableRow(int64_t id, ObArray<Cell> &cells)
    : inited_(true), row_id_(id), cells_(cells.count() ? &cells.at(0) : nullptr), cell_cnt_(cells.count())
{
  if (cell_cnt_ > 1) {
    lib::ob_sort(cells_, cells_ + cell_cnt_);
  }
}

int CoreTableRow::get_varchar(const char *name, ObString &value) const
{
  const int ret = find_varchar(name, value);
  return ret == OB_ENTRY_NOT_EXIST ? OB_ERR_NULL_VALUE : ret;
}

int CoreTableRow::find_varchar(const char *name, ObString &value) const
{
  if (!inited_) {
    return OB_NOT_INIT;
  } else if (name == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  Cell *cell = nullptr;
  int ret = get_cell(name, cell);
  if (OB_SUCC(ret)) {
    if (cell == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (cell->value_.ptr() == nullptr) {
      ret = OB_ERR_NULL_VALUE;
    } else {
      value = cell->value_;
    }
  }
  return ret;
}

int CoreTableRow::get_int(const char *name, int64_t &value) const
{
  ObString text;
  int ret = get_varchar(name, text);
  if (OB_SUCC(ret)) {
    char *end = nullptr;
    value = strtoll(text.ptr(), &end, 0);
    if (text.empty() || *end != '\0') {
      ret = OB_INVALID_DATA;
    }
  }
  return ret;
}

int CoreTableRow::get_uint(const char *name, uint64_t &value) const
{
  ObString text;
  int ret = get_varchar(name, text);
  if (OB_SUCC(ret)) {
    char *end = nullptr;
    value = strtoull(text.ptr(), &end, 0);
    if (text.empty() || *end != '\0') {
      ret = OB_INVALID_DATA;
    }
  }
  return ret;
}

int CoreTableRow::get_bool(const char *name, bool &value) const
{
  int64_t integer = 0;
  const int ret = get_int(name, integer);
  if (ret == OB_SUCCESS) {
    value = integer != 0;
  }
  return ret;
}

int CoreTableRow::get_timestamp(const char *name, const ObTimeZoneInfo *tz_info, int64_t &value) const
{
  if (!inited_) {
    return OB_NOT_INIT;
  } else if (name == nullptr) {
    return OB_INVALID_ARGUMENT;
  } else if (strncmp("gmt_modified", name, strlen(name)) != 0) {
    return get_int("modify_time_us", value);
  }
  ObString text;
  int ret = get_varchar(name, text);
  if (OB_SUCC(ret)) {
    ObTimeConvertCtx context(tz_info, true);
    if (OB_FAIL(ObTimeConverter::str_to_datetime(text, context, value, nullptr))) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int CoreTableRow::get_cell(const char *name, CoreTableRow::Cell *&cell) const
{
  cell = NULL;
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (NULL == name) {
  } else if (OB_FAIL(get_cell(ObString::make_string(name), cell))) {
    if (OB_ENTRY_NOT_EXIST != ret) {
    }
  }
  return ret;
}

int CoreTableRow::get_cell(const ObString &name, CoreTableRow::Cell *&cell) const
{
  cell = NULL;
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (NULL == name.ptr()) {
  } else if (cell_cnt_ <= 0 || NULL == cells_) {
    ret = OB_ENTRY_NOT_EXIST;
    // do nothing for empty row
  } else {
    Cell find_cell;
    find_cell.name_ = name;

    cell = std::lower_bound(cells_, cells_ + cell_cnt_, find_cell);
    if (cell == (cells_ + cell_cnt_) || cell->name_ != find_cell.name_) {
      ret = OB_ENTRY_NOT_EXIST;
      cell = NULL;
    }
  }

  return ret;
}

} // namespace oceanbase::share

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

#pragma once

#include "lib/container/ob_array.h"

namespace oceanbase::common
{
class ObTimeZoneInfo;
}

namespace oceanbase::share
{
struct ObCoreTableCell
{
  ObCoreTableCell() : is_hex_value_(false) {}
  // name_.ptr() and value_.ptr() is terminated with '\0'
  common::ObString name_;
  common::ObString value_;
  bool is_hex_value_;

  int deep_copy(common::ObIAllocator &arena, const ObCoreTableCell &src);

  bool operator <(const ObCoreTableCell o) const { return name_ < o.name_; }

  bool is_valid() const { return !name_.empty(); }
  TO_STRING_KV(K_(name), K_(value), K_(is_hex_value));
};

// Borrows one logical core row. Cell names and non-NULL values are NUL terminated.
class CoreTableRow
{
public:
  using Cell = ObCoreTableCell;
  CoreTableRow(int64_t id, common::ObArray<Cell> &cells);
  virtual ~CoreTableRow() = default;
  bool is_inited() const { return inited_; }
  // return OB_ERR_NULL_VALUE if got null
  virtual int get_int(const char *name, int64_t &value) const;
  virtual int get_uint(const char *name, uint64_t &value) const;
  // Distinguish an absent cell from a stored NULL. The value borrows this row.
  int find_varchar(const char *name, common::ObString &value) const;
  virtual int get_varchar(const char *name, common::ObString &value) const;
  virtual int get_bool(const char *name, bool &value) const;
  virtual int get_timestamp(const char *name, const common::ObTimeZoneInfo *tz_info, int64_t &value) const;

  int64_t get_row_id() const { return row_id_; }

  int64_t get_cell_cnt() const { return cell_cnt_; }

protected:
  CoreTableRow() = default;
  int get_cell(const char *name, Cell *&cell) const;
  int get_cell(const common::ObString &name, Cell *&cell) const;

  bool inited_ = false;
  int64_t row_id_ = common::OB_INVALID_INDEX;
  Cell *cells_ = nullptr;
  int64_t cell_cnt_ = 0;
};
} // namespace oceanbase::share

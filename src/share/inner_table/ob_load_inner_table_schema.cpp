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

#define USING_LOG_PREFIX SHARE_SCHEMA
#include "ob_load_inner_table_schema.h"
#include "share/ob_dml_sql_splicer.h"

namespace oceanbase
{
namespace share
{
int BootstrapCatalogFields::add_column(const char *name, const ObRealUInt64 &value)
{
  common::ObObj object;
  object.set_uint64(value.value());
  return fields_.push_back({name, object});
}

int BootstrapCatalogFields::add_column(const char *name, const common::ObHexEscapeSqlStr &value)
{
  int ret = common::OB_SUCCESS;
  common::ObObj object;
  common::ObString bytes = value.str();
  if (nullptr == bytes.ptr()) {
    object.set_null();
  } else if (bytes.empty()) {
    object.set_varbinary(common::ObString(""));
  } else if (OB_FAIL(common::ob_write_string(allocator_, value.str(), bytes))) {
  } else {
    object.set_varbinary(bytes);
  }
  if (FAILEDx(fields_.push_back({name, object}))) {
  }
  return ret;
}

int BootstrapCatalogFields::add_raw_time_column(const char *name, int64_t value)
{
  common::ObObj object;
  object.set_timestamp(value);
  return fields_.push_back({name, object});
}

int BootstrapCatalogFields::add_number_column(const char *name, int64_t value)
{
  int ret = common::OB_SUCCESS;
  common::number::ObNumber number;
  if (OB_FAIL(number.from(value, allocator_))) {
  } else {
    common::ObObj object;
    object.set_number(number);
    ret = fields_.push_back({name, object});
  }
  return ret;
}

int BootstrapCatalogFields::add_clock(const char *name)
{
  common::ObObj object;
  object.set_ext(common::ObActionFlag::OP_DEFAULT_NOW_FLAG);
  return fields_.push_back({name, object});
}

int BootstrapCatalogFields::copy_row(BootstrapCatalogRow &row)
{
  int ret = common::OB_SUCCESS;
  common::ObArrayWrap<BootstrapCatalogField> fields;
  if (OB_FAIL(fields.allocate_array(allocator_, fields_.count()))) {
  } else {
    for (int64_t i = 0; i < fields_.count(); ++i) {
      fields.at(i) = fields_.at(i);
    }
    row = {fields.get_data(), fields.count()};
  }
  return ret;
}

}
}

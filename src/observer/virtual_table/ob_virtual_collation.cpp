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

#define USING_LOG_PREFIX SERVER
#include "observer/virtual_table/ob_virtual_collation.h"
using namespace oceanbase::common;

namespace oceanbase
{
namespace observer
{

int ObVirtualCollation::fill_scanner()
{
  const ObCollationWrapper *collation_wrap_arr = nullptr;
  int64_t collation_wrap_arr_len = 0;
  ObCharset::get_collation_wrap_arr(collation_wrap_arr, collation_wrap_arr_len);
  return fill_metadata_scanner(collation_wrap_arr, collation_wrap_arr_len, ObCharset::VALID_COLLATION_TYPES,
      false, [](const ObCollationWrapper &record) { return CS_TYPE_INVALID != record.collation_; },
      [](const ObCollationWrapper &collation_wrap, int64_t col_id, ObObj &cell) {
        int ret = OB_SUCCESS;
        switch (col_id) {
          case COLLATION_TYPE: {
            cell.set_int(collation_wrap.collation_);
            break;
          }
          case COLLATION: {
            set_metadata_string(cell, ObCharset::collation_name(collation_wrap.collation_));
            break;
          }
          case CHARSET: {
            set_metadata_string(cell, ObCharset::charset_name(collation_wrap.charset_));
            break;
          }
          case ID: {
            cell.set_int(collation_wrap.id_);
            break;
          }
          case IS_DEFAULT: {
            const char* is_default = (true == collation_wrap.default_) ? "Yes" : "";
            set_metadata_string(cell, is_default);
            break;
          }
          case IS_COMPILED: {
            const char* is_compiled = (true == collation_wrap.compiled_) ? "Yes" : "";
            set_metadata_string(cell, is_compiled);
            break;
          }
          case SORTLEN: {
            cell.set_int(collation_wrap.sortlen_);
            break;
          }
          default:
            ret = OB_ERR_UNEXPECTED;
            break;
        }
        return ret;
      },
      [&](int ret) {
        LOG_ERROR("collation wrap array is NULL or collation_wrap_arr_len is not COLLATION_WRAPPER_COUNT",
                  K(ret), K(collation_wrap_arr), K(collation_wrap_arr_len));
      });
}

}
}

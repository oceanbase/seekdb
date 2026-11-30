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
#include "observer/virtual_table/ob_virtual_charset.h"
using namespace oceanbase::common;

namespace oceanbase
{
namespace observer
{

int ObVirtualCharset::fill_scanner()
{
  const ObCharsetWrapper *charset_wrap_arr = nullptr;
  int64_t charset_wrap_arr_len = 0;
  ObCharset::get_charset_wrap_arr(charset_wrap_arr, charset_wrap_arr_len);
  return fill_metadata_scanner(charset_wrap_arr, charset_wrap_arr_len, ObCharset::VALID_CHARSET_TYPES,
      true, [](const ObCharsetWrapper &) { return true; },
      [](const ObCharsetWrapper &charset_wrap, int64_t col_id, ObObj &cell) {
        int ret = OB_SUCCESS;
        switch (col_id) {
          case CHARSET: {
            set_metadata_string(cell, ObCharset::charset_name(charset_wrap.charset_));
            break;
          }
          case DESCRIPTION: {
            set_metadata_string(cell, charset_wrap.description_);
            break;
          }
          case DEFAULT_COLLATION: {
            set_metadata_string(cell, ObCharset::collation_name(ObCharset::get_default_collation(charset_wrap.charset_)));
            break;
          }
          case MAX_LENGTH: {
            cell.set_int(charset_wrap.maxlen_);
            break;
          }
          default:
            ret = OB_ERR_UNEXPECTED;
            break;
        }
        return ret;
      },
      [&](int ret) {
        LOG_ERROR("charset wrap array is NULL or charset_wrap_arr_len is not CHARSET_WRAPPER_COUNT",
                  K(ret), K(charset_wrap_arr), K(charset_wrap_arr_len));
      });
}

}
}

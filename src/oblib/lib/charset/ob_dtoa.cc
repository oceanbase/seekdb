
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

#include "lib/charset/ob_dtoa.h"
#include "lib/charset/ob_ctype.h"

#include "rust/number_parser.h"
#include <system_error>

static std::errc ob_fast_strtod(const char *str, char **end, double *result)
{
  std::errc ret = std::errc();
  if (!(NULL != result
        && end != NULL
        && ((str != NULL && *end != NULL) || (str == NULL && *end == NULL)))) {
    ret = std::errc::invalid_argument;
  } else {
    *result = 0.0;
    int len = *end - str;
    // skip leading and back spaces
    int i = 0;
    for (; i < len; ++i) {
      if (!ob_is_ascii_whitespace(str[i])) {
        break;
      }
    }
    if (i >= len || (i == len-1 && ('+' == str[i] || '-' == str[i]))) {
      *end = (char *)str;
    } else {
      int j = len - 1;
      for (; j >= i; j--) {
        if (!ob_is_ascii_whitespace(str[j])) {
          break;
        }
      }
      const char *input = str + i;
      const size_t input_len = j + 1 - i;
      size_t consumed = 0;
      oceanbase::number_parser::Status parse_status = oceanbase::number_parser::parse_f64(
          rust::Slice<const uint8_t>(reinterpret_cast<const uint8_t *>(input), input_len), *result, consumed);
      if (parse_status == oceanbase::number_parser::Status::Ok) {
        *end = const_cast<char *>(input + consumed);
        if (__builtin_isnan(*result) || __builtin_isinf(*result) || __builtin_isinf(-*result)) {
          *end = (char *)str;
          *result = 0.0;
        }
      } else {
        ret = parse_status == oceanbase::number_parser::Status::OutOfRange
            ? std::errc::result_out_of_range : std::errc::invalid_argument;
      }
    }
  }

  return ret;
}

#include "seekdb/geo/dtoa_impl.ipp"

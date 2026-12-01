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

#ifdef _WIN32
#define USING_LOG_PREFIX LIB
#endif
#include "common/wide_integer/ob_wide_integer.h"
#include "lib/allocator/ob_allocator.h"

namespace oceanbase
{
namespace common
{
namespace wide
{

const int512_t str_helper::DEC_INT32_MIN = -get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_32);
const int512_t str_helper::DEC_INT32_MAX = get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_32);
const int512_t str_helper::DEC_INT64_MIN = -get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_64);
const int512_t str_helper::DEC_INT64_MAX = get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_64);
const int512_t str_helper::DEC_INT128_MIN = -get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_128);
const int512_t str_helper::DEC_INT128_MAX = get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_128);
const int512_t str_helper::DEC_INT256_MIN = -get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_256);
const int512_t str_helper::DEC_INT256_MAX = get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_256);
const int512_t str_helper::DEC_INT512_MIN = -get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_512);
const int512_t str_helper::DEC_INT512_MAX = get_scale_factor<int512_t>(MAX_PRECISION_DECIMAL_INT_512);

static int to_string_(const ObDecimalInt *decint, const int32_t int_bytes, char *buf,
               const int64_t buf_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(decint)) {
    ret = OB_INVALID_ARGUMENT;
    return ret;
  }
  switch (int_bytes) {
  case sizeof(int32_t): {
    int32_t val = *(decint->int32_v_);
    ret = databuff_printf(buf, buf_len, pos, "%d", val);
    break;
  }
  case sizeof(int64_t): {
    int64_t val = *(decint->int64_v_);
    ret = databuff_printf(buf, buf_len, pos, "%" PRId64, val);
    break;
  }
  case sizeof(int128_t): {
    const int128_t *val = static_cast<const int128_t *>(decint->int128_v_);
    ret = to_string(*val, buf, buf_len, pos);
    break;
  }
  case sizeof(int256_t): {
    const int256_t *val = static_cast<const int256_t *>(decint->int256_v_);
    ret = to_string(*val, buf, buf_len, pos);
    break;
  }
  case sizeof(int512_t): {
    const int512_t *val = static_cast<const int512_t *>(decint->int512_v_);
    ret = to_string(*val, buf, buf_len, pos);
    break;
  }
  default: {
    ret = OB_ERR_UNEXPECTED;
    break;
  }
  }
  return ret;
}

int to_string(const ObDecimalInt *decint, const int32_t int_bytes, const int64_t scale, char *buf,
              const int64_t buf_len, int64_t &pos, const bool need_to_sci /* false */)
{
  int ret = OB_SUCCESS;
  int64_t length = 0, org_length = 0;
  bool zero_val = false;
  bool is_neg = false;
  int64_t orig_pos = pos;
  if (int_bytes == 0) { // zero value
    buf[pos++] = '0';
    length = 1;
    zero_val = true;
  } else if (OB_ISNULL(decint)) {
    ret = OB_INVALID_ARGUMENT;
    COMMON_LOG(WARN, "invalid null decimal int", K(ret), K(decint));
  } else if (OB_FAIL(to_string_(decint, int_bytes, buf + pos, buf_len - pos, org_length))) {
    // do nothing
  } else if (OB_FALSE_IT(length = org_length)) {
  } else if (str_helper::is_negative(decint, int_bytes)) {
    length--;
    pos++;
    is_neg = true;
  }
  if (OB_SUCC(ret) && !zero_val) {
    if (scale > 0) {
      if (OB_UNLIKELY(scale >= length && pos + scale + 2 > buf_len)
                 || OB_UNLIKELY(scale < length && pos + length + 1 > buf_len)) {
        ret = OB_SIZE_OVERFLOW;
      }
      if (OB_FAIL(ret)) {
      } else if (scale >= length) {
        str_helper::prepend_chars(buf + pos, length, scale - length + 2, '0');
        buf[pos + 1] = '.';
        pos += scale + 2;
      } else {
        str_helper::prepend_chars(buf + pos + length - scale, scale, 1, '.');
        pos += length + 1;
      }
    } else if (scale < 0) {
      if (OB_UNLIKELY(-scale + length + pos > buf_len)) {
        ret = OB_SIZE_OVERFLOW;
      } else {
        str_helper::append_chars(buf + pos, length, -scale, '0');
        pos += length + (-scale);
      }
    } else {
      pos += length;
    }
  }
  return ret;
}

static int parse_sci_exp(const char *buf, const int64_t buf_len, int64_t &pos, int64_t &sci_exp)
{
  int ret = OB_SUCCESS;
  sci_exp = 0;
  bool is_neg = false;
  if (buf[pos] == '+') {
    is_neg = false;
    pos++;
  } else if (buf[pos] == '-') {
    is_neg = true;
    pos++;
  }
  bool calculated = false;
  for (; OB_SUCC(ret) &&  pos < buf_len; pos++) {
    if (buf[pos] >= '0' && buf[pos] <= '9') {
      sci_exp = (sci_exp << 3) + (sci_exp << 1) + buf[pos] - '0';
      calculated = true;
    } else {
      ret = OB_INVALID_NUMERIC;
      COMMON_LOG(WARN, "invalid character for exponent", K(ret), K(buf[pos]));
    }
  }
  if (is_neg) {
    sci_exp = -sci_exp;
  }
  return ret;
}

int from_string(const char *buf, const int64_t length, ObIAllocator &allocator,
             int16_t &scale, int16_t &precision, int32_t &val_len, ObDecimalInt *&decint)
{
  static const uint64_t constexpr DIGITS10_CNT = 18;
  int ret = OB_SUCCESS;
  int512_t tmp_res;
  int64_t pos = 0;
  bool is_neg = false;
  scale = 0;
  precision = 0;
  int64_t sci_exp = 0;
  bool is_sci_parse = false;
  bool parse_end = false;
  bool visited_floating_point = false;
  uint64_t tmp_sum;
  int64_t buf_len = length;
  static const uint64_t pows[DIGITS10_CNT + 1] =
  { 1,
    10,
    100,
    1000,
    10000,
    100000,
    1000000,
    10000000,
    100000000,
    1000000000,
    10000000000,
    100000000000,
    1000000000000,
    10000000000000,
    100000000000000,
    1000000000000000,
    10000000000000000,
    100000000000000000,
    1000000000000000000 };

   if (OB_ISNULL(buf)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(length <= 0)) {
    ret = OB_INVALID_NUMERIC;
  } else {
    // trim spaces
    while (pos < buf_len && isspace(buf[pos])) pos++;
    while (pos < buf_len && isspace(buf[buf_len - 1])) buf_len--;
    if (pos >= buf_len) {
      ret = OB_INVALID_NUMERIC;
    }
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (buf[pos] == '-') {
    is_neg = true;
    pos++;
  } else if (buf[pos] == '+') {
    pos++;
  }

  while (OB_SUCC(ret) && pos < buf_len)
  {
    tmp_sum = 0;
    int i = 0;
    for(; OB_SUCC(ret) && pos < buf_len && i < DIGITS10_CNT; pos++) {
      if (parse_end) {
        ret = OB_INVALID_NUMERIC;
        COMMON_LOG(WARN, "parse already ended", K(ret));
      } else if (buf[pos] == 'e' || buf[pos] == 'E') {
        // parse sci exponent
        pos++;
        if (pos >= buf_len) {
          // for example: '1e' as decimal int
          // if arrived here, we have 'pos >= buf_len', no need to parse anymore.
          ret = OB_INVALID_NUMERIC;
        } else if (OB_FAIL(parse_sci_exp(buf, buf_len, pos, sci_exp))) {
        } else {
          parse_end = true;
        }
        is_sci_parse = true;
      } else if (buf[pos] == '.') {
        if (visited_floating_point) {
          ret = OB_INVALID_NUMERIC;
        } else {
          visited_floating_point = true;
        }
      } else if (buf[pos] >= '0' && buf[pos] <= '9') {
        precision++;
        tmp_sum = tmp_sum * 10 + buf[pos] - '0';
        i++;
        if (visited_floating_point) {
          scale++;
        }
      } else {
        ret = OB_INVALID_NUMERIC;
        COMMON_LOG(WARN, "unexpected char", K(buf[pos]));
      }
    } // for end
    tmp_res = tmp_res * pows[i] + tmp_sum;
  }
  if (precision <= 0) {
    // hasn't met digits yet, invalid number
    // e.g.
    // parse '+' as decimal_int
    // parse 'e' as decimal_int
    // parse '.e12' as decimal_int
    ret = OB_INVALID_NUMERIC;
  }
  int warning = ret;
  ret = OB_SUCCESS;
  bool as_zero = false;
  if (is_sci_parse) {
    // check if numeric over flow
    int int_part_len = (precision > scale ? (precision - scale) : 0);
    if ((int_part_len > 0 && sci_exp + int_part_len <= number::ObNumber::MIN_SCI_SIZE)
        || (int_part_len <= 0 && sci_exp - (scale - precision) <= number::ObNumber::MIN_SCI_SIZE)) {
      as_zero = true;
    } else if (int_part_len + sci_exp > number::ObNumber::MAX_SCI_SIZE && tmp_res != 0) {
      ret = OB_NUMERIC_OVERFLOW;
    }
  }
  if (as_zero) {
    tmp_res = 0;
    precision = 1;
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else {
    if (sci_exp != 0) { scale = scale - sci_exp; }
    void *data = NULL;
    if (is_neg) { tmp_res = -tmp_res; }
    unsigned cp_sz = ObDecimalIntConstValue::get_int_bytes_by_precision(precision);
    data = allocator.alloc(cp_sz);
    if (OB_ISNULL(data)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      COMMON_LOG(WARN, "failed to allocate memory", K(ret), K(cp_sz));
    } else {
      MEMCPY(data, tmp_res.items_, cp_sz);
      decint = reinterpret_cast<ObDecimalInt *>(data);
      val_len = cp_sz;
    }
    if (warning != OB_SUCCESS) { ret = warning; }
  }
  return ret;
}

} // end namespace wide
} // end namespace common
} // end namespace oceanbase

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
#define USING_LOG_PREFIX LIB
#include "ob_lob_base.h"

namespace oceanbase {
namespace common {


int ObILobCursor::check_and_get(int64_t offset, int64_t len, const char *&ptr, int64_t &avail_len) const
{
  INIT_SUCC(ret);
  int64_t total_len = get_length();
  if (offset >= total_len) {
    ret = OB_ERR_UNEXPECTED;
  } else if ((avail_len = std::min(total_len - offset, len)) <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_ptr(offset, avail_len, ptr))) {
  } else if (OB_ISNULL(ptr)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObILobCursor::read_i8(int64_t offset, int8_t *val) const
{
  INIT_SUCC(ret);
  static const int64_t max_i8_len = sizeof(int8_t);
  int64_t avail_len = 0;
  const char* ptr = nullptr;
  if (OB_FAIL(check_and_get(offset, max_i8_len, ptr, avail_len))) {
  } else if (avail_len < max_i8_len) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    *val = *reinterpret_cast<const int8_t*>(ptr);
  }
  return ret;
}

int ObILobCursor::read_double(int64_t offset, double *val) const
{
  INIT_SUCC(ret);
  static const int64_t max_double_len = sizeof(double);
  int64_t avail_len = 0;
  const char* ptr = nullptr;
  if (OB_FAIL(check_and_get(offset, max_double_len, ptr, avail_len))) {
  } else if (avail_len < max_double_len) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    *val = *reinterpret_cast<const double*>(ptr);
  }
  return ret;
}

int ObILobCursor::decode_i16(int64_t &offset, int16_t *val) const
{
  INIT_SUCC(ret);
  static const int64_t max_i16_len = sizeof(int16_t);
  int64_t avail_len = 0;
  const char* ptr = nullptr;
  int64_t pos = 0;
  if (OB_FAIL(check_and_get(offset, max_i16_len, ptr, avail_len))) {
  } else if (OB_FAIL(serialization::decode_i16(ptr, avail_len, pos, val))) {
  } else {
    offset += pos;
  }
  return ret;
}

int ObILobCursor::decode_vi64(int64_t &offset, int64_t *val) const
{
  INIT_SUCC(ret);
  static const int64_t max_vi64_len = serialization::encoded_length_vi64(UINT64_MAX);
  int64_t avail_len = 0;
  const char* ptr = nullptr;
  int64_t pos = 0;
  if (OB_FAIL(check_and_get(offset, max_vi64_len, ptr, avail_len))) {
  } else if (OB_FAIL(serialization::decode_vi64(ptr, avail_len, pos, val))) {
  } else {
    offset += pos;
  }
  return ret;
}

int ObILobCursor::deserialize(int64_t &offset, number::ObNumber *number) const
{
  INIT_SUCC(ret);
  static const int64_t max_ob_number_len = sizeof(uint32_t) + sizeof(uint32_t) * number::ObNumber::MAX_CALC_LEN;
  int64_t avail_len = 0;
  const char* ptr = nullptr;
  int64_t pos = 0;
  if (OB_FAIL(check_and_get(offset, max_ob_number_len, ptr, avail_len))) {
  } else if (OB_FAIL(number->deserialize(ptr, avail_len, pos))) {
  } else {
    offset += pos;
  }
  return ret;
}


int ObLobInRowUpdateCursor::init(const ObILobCursor *cursor)
{
  INIT_SUCC(ret);
  ObString data;
  if (OB_ISNULL(cursor)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(cursor->get_data(data))) {
  } else if (OB_FAIL(data_.append(data))) {
  }
  return ret;
}

int ObLobInRowUpdateCursor::set(int64_t offset, const char *buf, int64_t buf_len, bool use_memmove)
{
  INIT_SUCC(ret);
  int64_t append_len = offset + buf_len - data_.length();
  if (OB_FAIL(data_.reserve(append_len))) {
  } else if (append_len > 0 && OB_FAIL(data_.set_length(data_.length() + append_len))) {
  } else {
    if (use_memmove) {
      MEMMOVE(data_.ptr() + offset, buf, buf_len);
    } else {
      MEMCPY(data_.ptr() + offset, buf, buf_len);
    }
  }
  return ret;
}

} // common
} // oceanbase

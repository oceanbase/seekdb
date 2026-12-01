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

#pragma once

#include "lib/utility/serialization.h"

namespace oceanbase
{
namespace sql
{
struct ObSerializeFuncTag {};
typedef void (*serializable_function)(ObSerializeFuncTag &);
} // namespace sql

namespace common
{
namespace serialization
{

inline int64_t encoded_length(sql::serializable_function func)
{
  return encoded_length(reinterpret_cast<uint64_t>(func));
}

inline int encode(char *buf, const int64_t buf_len, int64_t &pos,
                  sql::serializable_function func)
{
  return encode(buf, buf_len, pos, reinterpret_cast<uint64_t>(func));
}

inline int decode(const char *buf, const int64_t data_len, int64_t &pos,
                  sql::serializable_function &func)
{
  int ret = OB_SUCCESS;
  uint64_t ptr = 0;
  ret = decode(buf, data_len, pos, ptr);
  if (OB_SUCC(ret)) {
    func = reinterpret_cast<sql::serializable_function>(ptr);
  }
  return ret;
}

} // namespace serialization
} // namespace common
} // namespace oceanbase

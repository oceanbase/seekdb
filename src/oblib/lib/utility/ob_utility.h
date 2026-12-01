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

#ifndef OB_UTILITY_H_
#define OB_UTILITY_H_

#include <stdint.h>
#include <time.h>

namespace oceanbase
{
namespace common
{
template <typename Integer>
constexpr int compare_integer(const Integer lhs, const Integer rhs)
{
  if (lhs == rhs) {
    return 0;
  }
  return lhs < rhs ? -1 : 1;
}

int64_t lower_align(int64_t input, int64_t align);
inline int64_t upper_align(int64_t input, int64_t align)
{
  return (input + align - 1) & ~(align - 1);
}
int mprotect_page(const void *mem_ptr, int64_t len, int prot, const char *addr_name);
char* upper_align_buf(char *in_buf, int64_t align);
}
}
#endif /* OB_UTILITY_H_ */

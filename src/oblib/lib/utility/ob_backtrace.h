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

#ifndef OCEANBASE_COMMON_OB_BACKTRACE_H_
#define OCEANBASE_COMMON_OB_BACKTRACE_H_

#include<inttypes.h>

#ifdef __ANDROID__
// Android Bionic doesn't provide execinfo.h / backtrace().
// Provide an inline stub that returns 0 frames.
#include <string.h>
static inline int backtrace(void **buffer, int size)
{
  if (size > 0) memset(buffer, 0, sizeof(void*) * size);
  return 0;
}
#elif !defined(_WIN32) && !defined(__EMSCRIPTEN__)
#include <execinfo.h>
#endif

namespace oceanbase
{
namespace common
{
extern bool g_enable_backtrace;
const int64_t LBT_BUFFER_LENGTH = 1024;
#if defined(_WIN32) || defined(__EMSCRIPTEN__)
int _ob_backtrace(void** buffer, int size);
#define ob_backtrace(buffer, size)                                \
  ({                                                              \
    int rv = 0;                                                   \
    if (OB_LIKELY(::oceanbase::common::g_enable_backtrace)) {     \
      rv = _ob_backtrace(buffer, size);                           \
    }                                                             \
    rv;                                                           \
  })
#else
// save one layer of call stack
#define ob_backtrace(buffer, size)                                \
  ({                                                              \
    int rv = 0;                                                   \
    if (OB_LIKELY(::oceanbase::common::g_enable_backtrace)) {     \
      rv = backtrace(buffer, size);                               \
    }                                                             \
    rv;                                                           \
  })
#endif
char *lbt();
char *lbt(char *buf, int32_t len);
char *parray(char *buf, int64_t len, int64_t *array, int size);
} // end namespace common
} // end namespace oceanbase

#endif //OCEANBASE_COMMON_OB_BACKTRACE_H_

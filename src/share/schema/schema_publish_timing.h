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

#include <cstdlib>
#include <cstring>
#include "lib/time/ob_time_utility.h"

namespace oceanbase
{
namespace share
{
namespace schema
{

// Temporary research instrumentation. Opt in at process startup; this is not a
// database configuration parameter. Stage durations are inclusive microseconds.
class SchemaPublishTiming
{
public:
  static bool enabled()
  {
    static const bool value = [] {
      const char *env = std::getenv("SEEKDB_SCHEMA_TIMING");
      return env != nullptr && std::strcmp(env, "1") == 0;
    }();
    return value;
  }

  static int64_t now()
  {
    return enabled() ? common::ObTimeUtility::current_monotonic_time() : 0;
  }

  static int64_t elapsed(const int64_t start)
  {
    return enabled() ? now() - start : 0;
  }

  template <typename F>
  static int measure(int64_t &duration_us, F &&operation)
  {
    const int64_t start = now();
    const int ret = operation();
    duration_us += elapsed(start);
    return ret;
  }
};

} // namespace schema
} // namespace share
} // namespace oceanbase

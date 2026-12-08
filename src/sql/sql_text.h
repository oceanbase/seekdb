// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include "lib/string/ob_string.h"
#include "rust/cxx.h"

namespace oceanbase::sql {
inline rust::Slice<const uint8_t> sql_bytes(const common::ObString &sql)
{
  return {reinterpret_cast<const uint8_t *>(sql.ptr()), static_cast<size_t>(sql.length())};
}

template <typename Text>
inline common::ObString syntax_text(const Text &text)
{
  return common::ObString(text.size(), reinterpret_cast<const char *>(text.data()));
}

} // namespace oceanbase::sql

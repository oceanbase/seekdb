/*
 * Copyright (c) 2026 OceanBase.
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

#include "rust/sql_parser.h"
#include "lib/ob_errno.h"
#include <new>
#include <string>
#include <utility>

namespace oceanbase { namespace sql {

// Owned declaration, not a catalog object or an activation capability. AS uses
// logical module/implementation IDs in SeekDB's stable C ABI, never a library
// path or a C++ address. SQL name/signature remain in the CREATE FUNCTION tree.
// No function lookup by SQL alias, DSO load, schema write or privilege check is
// performed here. The install coordinator must admit all of those separately.
struct NativeFunctionDeclaration final
{
  std::string module_id_;
  std::string implementation_id_;

  static bool is_native(const peg::Node *body)
  { return body != nullptr && body->kind() == peg::NodeKind::NativeFunctionBody; }

  // Output is reset even on malformed trees/unsupported languages. Own strings
  // before parser arenas or package source buffers are released.
  static int read(const peg::Node *body, NativeFunctionDeclaration &output)
  {
    output = {};
    if (!is_native(body)) return common::OB_INVALID_ARGUMENT;
    const auto module = peg::native_function_module(*body);
    const auto implementation = peg::native_function_implementation(*body);
    const auto language = peg::native_function_language(*body);
    if (language.size() != 1 || (language[0] != 'c' && language[0] != 'C')) {
      return common::OB_NOT_SUPPORTED;
    }
    if (!valid_id(module) || !valid_id(implementation)) return common::OB_INVALID_ARGUMENT;
    try {
      NativeFunctionDeclaration candidate;
      candidate.module_id_.assign(reinterpret_cast<const char *>(module.data()), module.size());
      candidate.implementation_id_.assign(reinterpret_cast<const char *>(implementation.data()), implementation.size());
      output = std::move(candidate);
      return common::OB_SUCCESS;
    } catch (const std::bad_alloc &) {
      return common::OB_ALLOCATE_MEMORY_FAILED;
    }
  }

private:
  static bool valid_id(rust::Slice<const uint8_t> id)
  {
    if (id.empty() || id.size() > 255) return false;
    for (const auto value : id) {
      if (!((value >= 'a' && value <= 'z') || (value >= '0' && value <= '9') ||
            value == '.' || value == '_' || value == '-')) return false;
    }
    return true;
  }
};

} }

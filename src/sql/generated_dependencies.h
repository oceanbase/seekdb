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

#include "common/ob_common_types.h"
#include "lib/container/ob_iarray.h"
#include "lib/string/ob_string.h"
#include "query/engine/expr/ob_item_type.h"

namespace oceanbase::sql {
namespace command { enum class GeneratedColumnRole : uint8_t; }

int read_generated_column_metadata(const common::ObString &source, common::ObIAllocator &allocator,
                                   command::GeneratedColumnRole &role, common::ObIArray<common::ObString> &columns);
int read_generated_dependencies(const common::ObString &source, common::ObIAllocator &allocator,
                                ObItemType &root, common::ObIArray<common::ObString> &columns);
}

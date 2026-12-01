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

#include "lib/charset/ob_charset.h"
#include "lib/container/ob_iarray.h"
#include <optional>
#include "rust/fulltext.h"

namespace oceanbase
{
namespace sql
{

int prepare_special_fts_query(
    const common::ObString &text,
    common::ObCollationType collation,
    fulltext::QuerySyntax syntax,
    bool compact,
    common::ObIAllocator &allocator,
    common::ObIArray<common::ObString> &tokens,
    common::ObIArray<double> *boosts,
    std::optional<rust::Box<fulltext::BooleanProgram>> *boolean,
    bool *has_duplicate_terms);

} // namespace sql
} // namespace oceanbase

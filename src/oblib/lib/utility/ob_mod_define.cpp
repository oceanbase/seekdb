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


#include "lib/allocator/ob_slice_alloc.h"

namespace oceanbase
{
namespace common
{

#define LABEL_ITEM_DEF(name, ...) constexpr const char ObModIds::name[];
#include "lib/utility/ob_mod_define.h"
#undef LABEL_ITEM_DEF

}; // end namespace common
}; // end namespace oceanbase

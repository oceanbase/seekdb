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

#define USING_LOG_PREFIX STORAGE
#include "storage/ob_row_bitmap.h"

namespace oceanbase
{
namespace storage
{

int ObRowBitmap::bit_and(const common::ObBitmap &right)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(bitmap_.size() != right.size())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(bitmap_.bit_and(right))) {
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase

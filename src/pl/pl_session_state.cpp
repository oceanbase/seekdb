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

#define USING_LOG_PREFIX PL
#include "pl/ob_pl.h"
#include "pl/ob_pl_user_type.h"

namespace oceanbase::pl
{
using namespace common;

void ObPLCtx::reset_obj()
{
  int tmp_ret = OB_SUCCESS;
  for (int64_t i = 0; i < objects_.count(); ++i) {
    if (OB_SUCCESS != (tmp_ret = ObUserDefinedType::destruct_obj(objects_.at(i)))) {
      LOG_WARN_RET(tmp_ret, "failed to destruct pl object", K(i), K(tmp_ret));
    }
  }
  objects_.reset();
}

void ObPLCtx::reset_obj_range_to_end(int64_t index)
{
  int tmp_ret = OB_SUCCESS;
  if (index < objects_.count() && index >= 0) {
    for (int64_t i = objects_.count() - 1; i >= index; i--) {
      if (OB_SUCCESS != (tmp_ret = ObUserDefinedType::destruct_obj(objects_.at(i)))) {
        LOG_WARN_RET(tmp_ret, "failed to destruct pl object", K(i), K(tmp_ret));
      }
      objects_.pop_back();
    }
  }
}

ObPLCtx::~ObPLCtx()
{
  reset_obj();
}
}

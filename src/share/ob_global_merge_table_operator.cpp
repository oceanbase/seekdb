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

#define USING_LOG_PREFIX SHARE

#include "share/ob_global_merge_table_operator.h"
#include "lib/utility/ob_smart_var.h"
#include "share/inner_table/ob_inner_table_schema.h"
#include "share/ob_merge_info.h"
#include "share/ob_dml_sql_splicer.h"
#include "share/storage/ob_merge_info_table_storage.h"
#include "share/ob_server_struct.h"

namespace oceanbase
{
namespace share
{
using namespace oceanbase::common;
using namespace oceanbase::common::sqlclient;

// Static storage instance
ObMergeInfoTableStorage ObGlobalMergeTableOperator::storage_;

int ObGlobalMergeTableOperator::init(LocalStore &store)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(storage_.init(&store))) {
  }
  return ret;
}

int ObGlobalMergeTableOperator::load_global_merge_info(
    ObISQLClient &sql_client,
    ObGlobalMergeInfo &info,
    const bool print_sql)
{
  int ret = OB_SUCCESS;
  if (!storage_.is_inited()) {
    ret = OB_NOT_INIT;
  } else {
    ret = storage_.get(info);
    if (OB_FAIL(ret) && OB_ENTRY_NOT_EXIST != ret) {
    } else if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_SUCCESS; // Return empty info
    }
  }
  return ret;
}

int ObGlobalMergeTableOperator::insert_global_merge_info(
    ObISQLClient &sql_client,
    const ObGlobalMergeInfo &info)
{
  int ret = OB_SUCCESS;
  if (!storage_.is_inited()) {
    ret = OB_NOT_INIT;
  } else if (!info.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = storage_.insert_or_update(info);
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObGlobalMergeTableOperator::update_partial_global_merge_info(
    ObISQLClient &sql_client,
    const ObGlobalMergeInfo &info)
{
  int ret = OB_SUCCESS;
  if (!storage_.is_inited()) {
    ret = OB_NOT_INIT;
  } else {
    // Use local storage - partial update is same as full update for local storage
    ret = storage_.insert_or_update(info);
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

} // end namespace share
} // end namespace oceanbase

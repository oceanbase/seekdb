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

#ifdef CTX_ITEM_DEF
CTX_ITEM_DEF(DEFAULT_CTX_ID)
CTX_ITEM_DEF(PLAN_CACHE_CTX_ID)
CTX_ITEM_DEF(WORK_AREA)
CTX_ITEM_DEF(GLIBC)
CTX_ITEM_DEF(CO_STACK)
CTX_ITEM_DEF(KVSTORE_CACHE_ID)
CTX_ITEM_DEF(META_OBJ_CTX_ID)
CTX_ITEM_DEF(VECTOR_CTX_ID)
CTX_ITEM_DEF(MAX_CTX_ID)
#endif

#ifndef __OB_COMMON_OB_MOD_DEFINE2_H__
#define __OB_COMMON_OB_MOD_DEFINE2_H__
#include <cstdint>

#include "lib/utility/alloc_assist.h"
#include "lib/utility/ob_template_utils.h"

namespace oceanbase
{
namespace common
{



struct ObCtxIds
{
  enum ObCtxIdEnum
  {
#define CTX_ITEM_DEF(name) name,
#include "lib/utility/ob_mod_define.h"
#undef CTX_ITEM_DEF
  };
  static constexpr int SCHEMA_SERVICE = DEFAULT_CTX_ID;
  static constexpr int MEMSTORE_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int EXECUTE_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int TRANS_CTX_MGR_ID = DEFAULT_CTX_ID;
  static constexpr int TX_CALLBACK_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int LOB_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int TX_DATA_TABLE = DEFAULT_CTX_ID;
  static constexpr int MDS_DATA_ID = DEFAULT_CTX_ID;
  static constexpr int MDS_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int MERGE_RESERVE_CTX_ID = DEFAULT_CTX_ID;
  static constexpr int MERGE_NORMAL_CTX_ID = DEFAULT_CTX_ID;
};

class ObCtxInfo
{
public:
  enum { CTX_COUNT_LIMIT = ObCtxIds::MAX_CTX_ID };

  ObCtxInfo()
    : ctx_names_()
  {
#define CTX_ITEM_DEF(id) set_ctx_name(ObCtxIds::id, #id);
#include "lib/utility/ob_mod_define.h"
#undef CTX_ITEM_DEF
  }
  const char* get_ctx_name(uint64_t ctx_id) const
  {
    const char *name = "INVALID_CTX_NAME";
    return ctx_id < ObCtxIds::MAX_CTX_ID ? ctx_names_[ctx_id] : name;
  }

private:
  void set_ctx_name(uint64_t ctx_id, const char *ctx_name)
  {
    if (ctx_id < ObCtxIds::MAX_CTX_ID) {
      ctx_names_[ctx_id] = ctx_name;
    }
  }

private:
  const char *ctx_names_[CTX_COUNT_LIMIT];
};



}; // end namespace common
}; // end namespace oceanbase

#endif /* __OB_COMMON_OB_MOD_DEFINE2_H__ */

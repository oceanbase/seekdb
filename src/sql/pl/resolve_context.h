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

#include "sql/pl/ob_pl.h"
#include "sql/resolver/ob_resolver_define.h"

namespace oceanbase::pl
{
class ObPLPackageGuard;
class ObPLResolveCtx : public ObPLINS
{
public:
  ObPLResolveCtx(common::ObIAllocator &allocator,
                 sql::ObSQLSessionInfo &session_info,
                 share::schema::ObSchemaGetterGuard &schema_guard,
                 ObPLPackageGuard &package_guard,
                 common::ObMySQLProxy &sql_proxy,
                 bool is_ps,
                 bool is_check_mode = false,
                 bool is_sql_scope_ = false,
                 const ParamStore *param_list = NULL,
                 sql::ExternalParams *extern_param_info = NULL,
                 TgTimingEvent tg_timing_event = TgTimingEvent::TG_TIMING_EVENT_INVALID,
                 bool need_add_pl_cache = true) :
        allocator_(allocator),
        session_info_(session_info),
        schema_guard_(schema_guard),
        package_guard_(package_guard),
        sql_proxy_(sql_proxy),
        params_(),
        is_prepare_protocol_(is_ps),
        is_check_mode_(is_check_mode),
        is_sql_scope_(is_sql_scope_),
        extern_param_info_(extern_param_info),
        need_add_pl_cache_(need_add_pl_cache)
  {
    params_.param_list_ = param_list;
    params_.tg_timing_event_ = tg_timing_event;
  }
  virtual ~ObPLResolveCtx() {
  }

  virtual int get_user_type(uint64_t type_id,
                            const ObUserDefinedType *&user_type,
                            ObIAllocator *allocator = NULL) const;

  common::ObIAllocator &allocator_;
  sql::ObSQLSessionInfo &session_info_;
  share::schema::ObSchemaGetterGuard &schema_guard_;
  ObPLPackageGuard &package_guard_;
  common::ObMySQLProxy &sql_proxy_;
  sql::ObResolverParams params_;
  bool is_prepare_protocol_;
  bool is_check_mode_;
  bool is_sql_scope_; // Indicates whether the expression parsing request comes from a pure SQL statement
  sql::ExternalParams *extern_param_info_;
  bool need_add_pl_cache_; // indicate if this pl object need add into pl cache when re_compile
  ObSEArray<const ObUserDefinedType *, 32> type_buffer_;
  ObPLEnumSetCtx *enum_set_ctx_;
};
}

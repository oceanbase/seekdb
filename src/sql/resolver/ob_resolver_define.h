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

#ifndef _OB_RESOLVER_DEFINE_H
#define _OB_RESOLVER_DEFINE_H

#include "lib/ob_name_def.h"
#include "lib/string/ob_string.h"
#include "lib/container/ob_iarray.h"
#include "lib/container/ob_fast_array.h"
#include "lib/container/ob_tuple.h"
#include "lib/thread_local/ob_tsi_factory.h"
#include "lib/utility/ob_print_utils.h"
#include "lib/charset/ob_charset.h"
#include "common/object/ob_object.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/plan_cache/ob_plan_cache_util.h"
#include "sql/plan_cache/ob_plan_cache_struct.h"
#include "query/engine/expr/ob_item_type.h"
#include "sql/plan_cache/ob_cache_object_factory.h"

namespace oceanbase
{
namespace query
{
class ObIRootCommandService;
}
namespace sql
{
class ObIPLSqlRuntime;
class ObMaintainDepInfoTaskQueue;
struct GraphPathDesc;
enum ObStmtScope
{
  /*
  * Expressions from different scope have different limitations,
  * we need a flag to distinguish where they are from.
  */
  T_NONE_SCOPE,
  T_FIELD_LIST_SCOPE,
  T_WHERE_SCOPE,
  T_ON_SCOPE,
  T_GROUP_SCOPE,
  T_HAVING_SCOPE,
  T_INSERT_SCOPE,
  T_UPDATE_SCOPE,
  T_AGG_SCOPE,
  T_VARIABLE_SCOPE,
  T_WHEN_SCOPE,
  T_ORDER_SCOPE,
  T_PARTITION_SCOPE,
  T_FROM_SCOPE,
  T_LIMIT_SCOPE,
  T_PARTITION_RANGE_SCOPE,
  T_INTO_SCOPE,
  T_WITH_CLAUSE_SCOPE,
  T_WITH_CLAUSE_SEARCH_SCOPE,
  T_WITH_CLAUSE_CYCLE_SCOPE,
  T_NAMED_WINDOWS_SCOPE,
  T_PL_SCOPE,
  T_LOAD_DATA_SCOPE
};

inline const char *get_scope_name(const ObStmtScope &scope)
{
  const char *str = "none";
  switch (scope) {
  case T_FROM_SCOPE:
    str = "from clause";
    break;
  case T_FIELD_LIST_SCOPE:
    str = "field list";
    break;
  case T_WHERE_SCOPE:
    str = "where clause";
    break;
  case T_ON_SCOPE:
    str = "on clause";
    break;
  case T_GROUP_SCOPE:
    str = "group statement";
    break;
  case T_HAVING_SCOPE:
    str = "having clause";
    break;
  case T_INSERT_SCOPE:
    str = "field list";
    break;
  case T_UPDATE_SCOPE:
    str = "field list";
    break;
  case T_AGG_SCOPE:
    str = "aggregate function";
    break;
  case T_VARIABLE_SCOPE:
    str = "set clause";
    break;
  case T_ORDER_SCOPE:
    str = "order clause";
    break;
  case T_PARTITION_SCOPE:
    str = "partition function";
    break;
  case T_PL_SCOPE:
    str = "PL";
    break;
  case T_NONE_SCOPE:
  default:
    break;
  }
  return str;
}

//don't use me in other place
enum { CSTRING_BUFFER_LEN = 1024 };

inline char *get_sql_string_buffer()
{
  char *ret = nullptr;
  const int64_t BUF_COUNT = 8;
  char *buf = reinterpret_cast<char *>(GET_TSI(ByteBuf<BUF_COUNT*CSTRING_BUFFER_LEN>));
  RLOCAL_INLINE(uint32_t, cur_buf_idx);
  if (OB_LIKELY(buf != nullptr)) {
    char (&BUFFERS)[BUF_COUNT][CSTRING_BUFFER_LEN]
      = *reinterpret_cast<char (*)[BUF_COUNT][CSTRING_BUFFER_LEN]>(buf);
    ret = BUFFERS[cur_buf_idx++ % BUF_COUNT];
  }
  return ret;
}

inline common::ObString concat_qualified_name(const common::ObString &db_name, const common::ObString &tbl_name, const common::ObString &col_name)
{
  char *buffer = get_sql_string_buffer();
  int64_t pos = 0;
  if (OB_LIKELY(buffer != nullptr)) {
    if (tbl_name.length() > 0 && db_name.length() > 0) {
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, db_name);
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, ".");
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, tbl_name);
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, ".");
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, col_name);
    } else if (tbl_name.length() > 0) {
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, tbl_name);
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, ".");
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, col_name);
    } else {
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, col_name);
    }
  }
  return common::ObString(pos, buffer);
}

inline common::ObString concat_table_name(const common::ObString &db_name, const common::ObString &tbl_name)
{
  char *buffer = get_sql_string_buffer();
  int64_t pos = 0;
  if (OB_LIKELY(buffer != nullptr)) {
    if (db_name.length() > 0) {
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, db_name);
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, ".");
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, tbl_name);
    } else {
      common::databuff_printf(buffer, CSTRING_BUFFER_LEN, pos, tbl_name);
    }
  }
  return common::ObString(pos, buffer);
}
} // end namespace sql

namespace common
{
class ObMySQLProxy;
class ObOptStatManager;
class ObISrsProvider;
const char *get_stmt_scope_str(const sql::ObStmtScope &scope);

inline const char *get_stmt_scope_str(const sql::ObStmtScope &scope)
{
  const char *str = "NONE";
  switch (scope) {
    case sql::T_FIELD_LIST_SCOPE:
      str = "FIELD";
      break;
    case sql::T_WHERE_SCOPE:
      str = "WHERE";
      break;
    case sql::T_ON_SCOPE:
      str = "ON";
      break;
    case sql::T_GROUP_SCOPE:
      str = "GROUP";
      break;
    case sql::T_HAVING_SCOPE:
      str = "HAVING";
      break;
    case sql::T_INSERT_SCOPE:
      str = "INSERT";
      break;
    case sql::T_UPDATE_SCOPE:
      str = "UPDATE";
      break;
    case sql::T_AGG_SCOPE:
      str = "AGG";
      break;
    case sql::T_VARIABLE_SCOPE:
      str = "VARIABLE";
      break;
    case sql::T_WHEN_SCOPE:
      str = "WHEN";
      break;
    case sql::T_ORDER_SCOPE:
      str = "ORDER";
      break;
    case sql::T_PARTITION_SCOPE:
      str = "PARTITION";
      break;
    case sql::T_NONE_SCOPE:
    default:
      break;
  }
  return str;
}

template<>
inline int databuff_print_obj(char *buf, const int64_t buf_len, int64_t &pos,
                              const sql::ObStmtScope &scope)
{

  return databuff_printf(buf, buf_len, pos, "\"%s\"", get_stmt_scope_str(scope));
}
template<>
inline int databuff_print_key_obj(char *buf, const int64_t buf_len, int64_t &pos, const char *key,
                                  const bool with_comma, const sql::ObStmtScope &scope)
{
  return databuff_printf(buf, buf_len, pos, WITH_COMMA("%s:\"%s\""), key, get_stmt_scope_str(scope));
}
}  // namespace common

namespace pl
{
class ObPL;
class ObPLBlockNS;
class ObPLPackageGuard;
}

namespace sql
{
class ObSQLSessionInfo;
class ObSchemaChecker;
class ObRawExprFactory;
class ObStmtFactory;
struct ObQueryCtx;
class ObRawExpr;
class ObConstRawExpr;
const int64_t FAST_ARRAY_COUNT = OB_DEFAULT_SE_ARRAY_COUNT;
typedef common::ObFastArray<int64_t, FAST_ARRAY_COUNT> IntFastArray;
typedef common::ObFastArray<uint64_t, FAST_ARRAY_COUNT> UIntFastArray;
typedef common::ObFastArray<ObRawExpr *, FAST_ARRAY_COUNT> RawExprFastArray;
typedef common::ObTuple<ObRawExpr*, ObConstRawExpr*, int64_t> ExternalParamInfo;

struct ExternalParams{
  ExternalParams() : by_name_(false), need_clear_(false), params_() {}
  ~ExternalParams() {}

public:
  int64_t count() { return params_.count(); }
  bool empty() { return params_.empty(); }
  int assign(ExternalParams &other)
  {
    by_name_ = other.by_name_;
    need_clear_ = need_clear_;
    return params_.assign(other.params_);
  }
  ExternalParamInfo &at(int64_t i)
  {
    return params_.at(i);
  }
  int push_back(const ExternalParamInfo &param)
  {
    return params_.push_back(param);
  }

public:
  bool by_name_;
  bool need_clear_ = false;
  common::ObSEArray<ExternalParamInfo, 8> params_;
};

struct ObStarExpansionInfo{
  ObStarExpansionInfo()
      :start_pos_(0),
       end_pos_(0),
       column_name_list_()
  {}

  ~ObStarExpansionInfo() {}

public:
  int64_t start_pos_;
  int64_t end_pos_;
  common::ObArray<ObString> column_name_list_;

  TO_STRING_KV(K_(start_pos), K_(end_pos), K_(column_name_list));
};

class ParsedSql;

struct ObResolverParams
{
  ObResolverParams()
      :allocator_(NULL),
       schema_checker_(NULL),
       secondary_namespace_(NULL),
       session_info_(NULL),
       plan_cache_(NULL),
       pl_sql_runtime_(NULL),
       pl_engine_(NULL),
       dependency_info_queue_(NULL),
       root_command_service_(NULL),
       srs_provider_(NULL),
       lob_read_service_(NULL),
       query_ctx_(NULL),
       param_list_(NULL),
       parameterization_(nullptr),
       syntax_(nullptr),
       select_item_param_infos_(NULL),
       prepare_param_count_(0),
       external_param_info_(),
       sql_proxy_(NULL),
       database_id_(common::OB_INVALID_ID),
       disable_privilege_check_(PRIV_CHECK_FLAG_NORMAL),
       force_trace_log_(false),
       expr_factory_(NULL),
       stmt_factory_(NULL),
       is_from_show_resolver_(false),
       is_restore_(false),
       is_from_create_view_(false),
       is_from_create_table_(false),
       is_prepare_protocol_(false),
       is_mock_prepare_(false),
       is_prepare_stage_(false),
       is_dynamic_sql_(false),
       statement_id_(common::OB_INVALID_ID),
       resolver_scope_stmt_type_(ObItemType::T_INVALID),
       cur_sql_(),
       contain_dml_(false),
       is_ddl_from_primary_(false),
       is_cursor_(false),
       have_same_table_name_(false),
       is_default_param_(false),
       is_batch_stmt_(false),
       batch_stmt_num_(0),
       new_gen_did_(common::OB_INVALID_ID - 1),
       new_gen_cid_(common::OB_MAX_TMP_COLUMN_ID),
       new_gen_qid_(1),
       new_cte_tid_(common::OB_MIN_CTE_TABLE_ID + 1),
       new_gen_wid_(1),
       is_resolve_table_function_expr_(false),
       tg_timing_event_(-1),
       is_column_ref_(true),
       hidden_column_scope_(T_NONE_SCOPE),
       hidden_column_name_(NULL),
       outline_(nullptr),
       is_execute_call_stmt_(false),
       enable_res_map_(false),
       need_check_col_dup_(true),
       is_specified_col_name_(false),
       is_in_sys_view_(false),
       is_expanding_view_(false),
       is_resolve_lateral_derived_table_(false),
       package_guard_(NULL),
       star_expansion_infos_(),
       is_resolve_fake_cte_table_(false),
       is_in_view_(false)
  {}
  bool is_force_trace_log() { return force_trace_log_; }

public:
  common::ObIAllocator *allocator_;
  ObSchemaChecker *schema_checker_;
  pl::ObPLBlockNS *secondary_namespace_;
  ObSQLSessionInfo *session_info_;
  ObPlanCache *plan_cache_;
  ObIPLSqlRuntime *pl_sql_runtime_;
  pl::ObPL *pl_engine_;
  ObMaintainDepInfoTaskQueue *dependency_info_queue_;
  query::ObIRootCommandService *root_command_service_;
  common::ObISrsProvider *srs_provider_;
  common::ObILobReadService *lob_read_service_;
  ObQueryCtx *query_ctx_;
  const ParamStore *param_list_;
  const ParameterizationResult *parameterization_;
  const ParsedSql *syntax_;
  const SelectItemParamInfoMap *select_item_param_infos_;
  int64_t prepare_param_count_;
  ExternalParams external_param_info_;
  common::ObMySQLProxy *sql_proxy_;
  uint64_t database_id_;
  //internal user set disable privilege check
  bool disable_privilege_check_;
  bool force_trace_log_;
  ObRawExprFactory *expr_factory_;
  ObStmtFactory *stmt_factory_;
  
  bool is_from_show_resolver_;
  bool is_restore_;
  // Query table creation, creating views cannot include temporary tables;
  // The former is an implementation issue, the latter is for MySQL compatibility;
  bool is_from_create_view_;
  bool is_from_create_table_;
  bool is_prepare_protocol_;
  bool is_mock_prepare_;
  bool is_prepare_stage_;
  bool is_dynamic_sql_;
  uint64_t statement_id_;
  // Record the type of top-level stmt. If it is prepare or outline,
  // Then record the type of stmt to be executed (such as select, insert, etc.)
  ObItemType resolver_scope_stmt_type_;
  common::ObString cur_sql_;
  bool contain_dml_;
  bool is_ddl_from_primary_;
  bool is_cursor_;
  bool have_same_table_name_;
  bool is_default_param_;
  bool is_batch_stmt_;
  int64_t batch_stmt_num_;
private:
  uint64_t new_gen_did_;
  uint64_t new_gen_cid_;
  uint64_t new_gen_qid_;
  uint64_t new_cte_tid_;
  int64_t new_gen_wid_;   // when number
  friend class ObStmtResolver;
public:
  bool is_resolve_table_function_expr_;  // used to mark resolve table function expr.
  int64_t tg_timing_event_;      // mysql mode, trigger timing and type
  bool is_column_ref_;                   // used to mark normal column ref
  ObStmtScope hidden_column_scope_; // record scope for first hidden column which need check hidden_column_visable in opt_param hint
  const char *hidden_column_name_;  // record column name for first hidden column which need check hidden_column_visable in opt_param hint
  const ParsedSql *outline_;
  bool is_execute_call_stmt_;
  bool enable_res_map_;
  bool need_check_col_dup_;
  bool is_specified_col_name_;//mark if specify the column name in create view or create table as..
  bool is_in_sys_view_;
  bool is_expanding_view_;
  bool is_resolve_lateral_derived_table_; // used to mark resolve lateral derived table.
  pl::ObPLPackageGuard *package_guard_;
  common::ObArray<ObStarExpansionInfo> star_expansion_infos_;
  bool is_resolve_fake_cte_table_;
  bool is_in_view_;
  // Scoped metadata for a generated GRAPH_TABLE feedback-loop parse tree.
  // resolve_graph_table() owns the pointed descriptor and restores this field
  // immediately after resolving that generated table.
  const GraphPathDesc *internal_graph_path_desc_{nullptr};
};
} // end namespace sql
} // end namespace oceanbase

#endif /* _OB_RESOLVER_DEFINE_H */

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

#ifndef OCEANBASE_SQL_PLAN_CACHE_OB_PLAN_CACHE_STRUCT_
#define OCEANBASE_SQL_PLAN_CACHE_OB_PLAN_CACHE_STRUCT_

#include <functional>
#include "lib/container/ob_iarray.h"
#include "lib/container/ob_fixed_array.h"
#include "lib/container/ob_se_array.h"
#include "lib/hash/ob_hashmap.h"
#include "lib/hash_func/murmur_hash.h"
#include "lib/time/ob_time_utility.h"
#include "lib/allocator/ob_allocator.h"
#include "lib/string/ob_string.h"
#include "lib/utility/serialization.h"
#include "sql/plan_cache/ob_lib_cache_register.h"
#include "sql/plan_cache/ob_i_lib_cache_key.h"
#include "sql/plan_cache/ob_i_lib_cache_context.h"
#include "sql/ob_sql_utils.h"
#include "sql/plan_cache/ob_plan_cache_util.h"
#include "sql/resolver/parameterization_result.h"
#include "sql/syntax.h"

namespace oceanbase
{
namespace common
{
class ObString;
}

namespace sql
{
class ObPhysicalPlan;
class ObPlanCache;

// Immutable settings shared by a cache node and its physical plans.
class ObPlanCacheEnvironment
{
public:
  static int create(ObPlanCache &cache, const common::ObString &sys_vars,
                    const common::ObString &config, ObPlanCacheEnvironment *&env);
  void retain() { ATOMIC_INC(&ref_count_); }
  void release();

  common::ObString sys_vars() const
  {
    return common::ObString(sys_vars_len_, reinterpret_cast<const char *>(this + 1));
  }
  common::ObString config() const
  {
    return common::ObString(config_len_, reinterpret_cast<const char *>(this + 1) + sys_vars_len_);
  }

private:
  ObPlanCacheEnvironment(ObPlanCache &cache, const int32_t sys_vars_len, const int32_t config_len)
    : cache_(cache), ref_count_(1), sys_vars_len_(sys_vars_len), config_len_(config_len)
  {}

  ObPlanCache &cache_;
  int64_t ref_count_;
  int32_t sys_vars_len_;
  int32_t config_len_;
  DISALLOW_COPY_AND_ASSIGN(ObPlanCacheEnvironment);
};

typedef common::ObSEArray<ObString, 1, common::ModulePageAllocator, true> TmpTableNameArray;

enum PlanCacheMode
{
  PC_INVALID_MODE = -1,
  PC_TEXT_MODE = 0,
  PC_PS_MODE = 1,
  PC_PL_MODE = 2,
  PC_MAX_MODE = 3
};

struct ObParamInfo
{
  ObParamInfo()
  : scale_(0),
    type_(common::ObNullType),
    ext_real_type_(common::ObNullType),
    is_typed_null_value_(false),
    col_type_(common::CS_TYPE_INVALID),
    precision_(PRECISION_UNKNOWN_YET)
  {}
  virtual ~ObParamInfo() {}
  void reset();

  TO_STRING_KV(K_(flag),
               K_(scale),
               K_(type),
               K_(ext_real_type),
               K_(is_typed_null_value),
               K_(col_type),
               K_(precision));

  static const int64_t MAX_STR_DES_LEN = 17;
  // Store whether to check type and bool value, as well as the expected bool value
  common::ParamFlag flag_;
  common::ObScale scale_;
  common::ObObjType type_;
  common::ObObjType ext_real_type_; // use as high 4 bytes of udt id if type is sql udt
  // Process typed null value matching in plan cache.
  bool is_typed_null_value_;
  common::ObCollationType col_type_;
  common::ObPrecision precision_;
};

struct ObPlanCacheKey : public ObILibCacheKey
{
  ObPlanCacheKey()
      : key_id_(common::OB_INVALID_ID),
        db_id_(common::OB_INVALID_ID),
        sessid_(0),
        mode_(PC_TEXT_MODE),
        flag_(0),
        sys_var_config_hash_val_(0) {}

  inline void reset()
  {
    name_.reset();
    key_id_ = common::OB_INVALID_ID;
    db_id_ = common::OB_INVALID_ID;
    sessid_ = 0;
    mode_ = PC_TEXT_MODE;
    sys_vars_str_.reset();
    config_str_.reset();
    flag_ = 0;
    namespace_ = NS_INVALID;
    sys_var_config_hash_val_ = 0;
  }

  virtual inline int deep_copy(common::ObIAllocator &allocator,
                               const ObILibCacheKey &other)
  {
    return deep_copy(allocator, static_cast<const ObPlanCacheKey &>(other), nullptr);
  }

  int deep_copy(common::ObIAllocator &allocator, const ObPlanCacheKey &pc_key,
                const ObPlanCacheEnvironment *env)
  {
    int ret = common::OB_SUCCESS;
    if (OB_FAIL(common::ob_write_string(allocator, pc_key.name_, name_))) {
    } else if (env != nullptr) {
      sys_vars_str_ = env->sys_vars();
      config_str_ = env->config();
    } else if (OB_FAIL(common::ob_write_string(allocator, pc_key.sys_vars_str_, sys_vars_str_))) {
    } else if (OB_FAIL(common::ob_write_string(allocator, pc_key.config_str_, config_str_))) {
    }
    if (OB_SUCC(ret)) {
      db_id_ = pc_key.db_id_;
      key_id_ = pc_key.key_id_;
      sessid_ = pc_key.sessid_;
      mode_ = pc_key.mode_;
      namespace_ = pc_key.namespace_;
      flag_ = pc_key.flag_;
      sys_var_config_hash_val_ = pc_key.sys_var_config_hash_val_;
    }
    return ret;
  }

  virtual inline uint64_t hash() const
  {
    int ret = common::OB_SUCCESS;
    uint64_t hash_ret = sys_var_config_hash_val_;
    hash_ret = name_.hash(hash_ret);
    hash_ret = common::murmurhash(&key_id_, sizeof(uint64_t), hash_ret);
    hash_ret = common::murmurhash(&db_id_, sizeof(uint64_t), hash_ret);
    hash_ret = common::murmurhash(&sessid_, sizeof(uint32_t), hash_ret);
    hash_ret = common::murmurhash(&mode_, sizeof(PlanCacheMode), hash_ret);
    hash_ret = common::murmurhash(&flag_, sizeof(flag_), hash_ret);
    hash_ret = common::murmurhash(&namespace_, sizeof(ObLibCacheNameSpace), hash_ret);
    return hash_ret;
  }

  virtual inline bool is_equal(const ObILibCacheKey &other) const
  {
    const ObPlanCacheKey &pc_key = static_cast<const ObPlanCacheKey&>(other);
    bool cmp_ret = name_ == pc_key.name_ &&
                   db_id_ == pc_key.db_id_ &&
                   key_id_ == pc_key.key_id_ &&
                   sessid_ == pc_key.sessid_ &&
                   mode_ == pc_key.mode_ &&
                   sys_vars_str_ == pc_key.sys_vars_str_ &&
                   config_str_ == pc_key.config_str_ &&
                   flag_ == pc_key.flag_ &&
                   namespace_ == pc_key.namespace_&&
                   sys_var_config_hash_val_ == pc_key.sys_var_config_hash_val_;

    return cmp_ret;
  }
  TO_STRING_KV(K_(name),
               K_(key_id),
               K_(db_id),
               K_(sessid),
               K_(mode),
               K_(sys_vars_str),
               K_(config_str),
               K_(flag),
               K_(namespace));
  // Search by name, generally shared sql/procedure
  //cursor is used in this way, the corresponding namespace is CRSR
  common::ObString name_;
  // Through schema id to look up, this method is generally a direct schema obj that needs to be cached in plan
  //cachein，for examplestore procedure, package, function
  uint64_t key_id_; // In ps, key_id_ contains the statement id
  uint64_t db_id_;
  uint32_t sessid_;
  PlanCacheMode mode_;
  common::ObString sys_vars_str_;
  common::ObString config_str_;
  union
  {
    uint16_t flag_;
    struct
    {
      uint16_t enable_mysql_compatible_dates_ : 1;
      uint16_t reserved_ : 15; // reserved
    };
  };
  uint64_t sys_var_config_hash_val_;
};
// Record the original string and related information of quick parameters that do not need to deduct parameters
struct NotParamInfo
{
  int64_t idx_;
  common::ObString raw_text_;

  NotParamInfo()
    :idx_(common::OB_INVALID_ID)
  {}

  void reset()
  {
    idx_ = common::OB_INVALID_ID;
    raw_text_.reset();
  }

  TO_STRING_KV(K_(idx), K_(raw_text));
};

typedef common::ObSEArray<NotParamInfo, 4> NotParamInfoList;

// Template SQL Constant Constraints
typedef common::ObSEArray<NotParamInfoList, 4> TplSqlConstCons;

struct PsNotParamInfo
{
  int64_t idx_;
  common::ObObjParam ps_param_;
  TO_STRING_KV(K_(idx), K_(ps_param));
};

struct ObValuesTokenPos {
	ObValuesTokenPos() : no_param_sql_pos_(0), param_idx_(0) {}
	ObValuesTokenPos(const int64_t no_param_pos, const int64_t param_idx)
		: no_param_sql_pos_(no_param_pos), param_idx_(param_idx) {}
  int64_t no_param_sql_pos_;
  int64_t param_idx_;
  TO_STRING_KV(K(no_param_sql_pos_), K(param_idx_));
};

typedef common::ObFixedArray<ObPCParam *, common::ObIAllocator> ObArrayPCParam;

struct ObFastParserResult
{
private:
  common::ModulePageAllocator inner_alloc_;

public:
  ObFastParserResult()
    : inner_alloc_("FastParserRes"),
      parameterized_params_(&inner_alloc_),
      cache_params_(NULL),
      values_token_pos_(0)
  {
    reset_question_mark_ctx();
  }
  ObPlanCacheKey pc_key_; //plan cache key, parameterized by fast parser
  common::ObSEArray<ObPCParam *, 16> raw_params_;
  common::ObFixedArray<const common::ObObjParam *, common::ObIAllocator> parameterized_params_;
  ParamStore *cache_params_;
  ObQuestionMarkCtx question_mark_ctx_;
  int64_t values_token_pos_; // for insert values
  common::ObSEArray<ObValuesTokenPos, 4> values_tokens_; // for values table
  common::ObSEArray<ObArrayPCParam *, 4, common::ModulePageAllocator, true> array_params_;

  void reset() {
    pc_key_.reset();
    raw_params_.reuse();
    parameterized_params_.reuse();
    cache_params_ = NULL;
    values_token_pos_ = 0;
    values_tokens_.reset();
    array_params_.reuse();
  }
  void reset_question_mark_ctx()
  {
    question_mark_ctx_ = {};
  }
  int assign(const ObFastParserResult &other)
  {
    int ret = OB_SUCCESS;
    pc_key_ = other.pc_key_;
    parameterized_params_.set_allocator(&inner_alloc_);
    cache_params_ = other.cache_params_;
    question_mark_ctx_ = other.question_mark_ctx_;
    if (OB_FAIL(raw_params_.assign(other.raw_params_))) {
    } else if (OB_FAIL(parameterized_params_.assign(other.parameterized_params_))) {
    } else if (OB_FAIL(values_tokens_.assign(other.values_tokens_))) {
    } else if (OB_FAIL(array_params_.assign(other.array_params_))) {
    }
    return ret;
  }
  TO_STRING_KV(K(pc_key_), K(raw_params_), K(parameterized_params_), K(cache_params_), K(values_token_pos_),
               K(values_tokens_), K(array_params_));
};

enum WayToGenPlan {
  WAY_DEPENDENCE_ENVIRONMENT,
  WAY_ACS,
  WAY_OPTIMIZER,
};

struct SelectItemParamInfo
{
  // buffer that is twice as long as the longest column name
  static const int64_t PARAMED_FIELD_BUF_LEN = MAX_COLUMN_CHAR_LENGTH;
  // For select -1 + a + 1 + b + 2 from dual, parameterized sql is select ? + a + ? b + ? from dual
  // questions_pos_records the offset of each ? relative to the column expression, i.e., [0, 4, 9]
  // params_idx_ records the index of each ? in raw_params, i.e., [0, 1, 2]
  // neg_params_idx_ records which constant is the negative sign, i.e. [0]
  // paramed_field_name_records parameterized column template, i.e., '? + a + ? + b + ?'
  // esc_str_flag_ marks whether this column is a string constant, for example select 'abc' from dual, 'abc' corresponds to the mark true
  common::ObSEArray<int64_t, 16> questions_pos_;
  common::ObSEArray<int64_t, 16> params_idx_;
  common::ObBitSet<> neg_params_idx_;
  char paramed_field_name_[PARAMED_FIELD_BUF_LEN];
  int64_t name_len_;
  bool esc_str_flag_;
  bool null_literal_;

  SelectItemParamInfo()
    : questions_pos_(),
      params_idx_(),
      neg_params_idx_(),
      name_len_(0),
      esc_str_flag_(false),
      null_literal_(false) {}

  void reset()
  {
    questions_pos_.reset();
    params_idx_.reset();
    neg_params_idx_.reset();
    esc_str_flag_ = false;
    null_literal_ = false;
    name_len_ = 0;
  }

  TO_STRING_KV(K_(questions_pos),
               K_(params_idx),
               K_(neg_params_idx),
               K_(name_len),
               K_(esc_str_flag),
               K(common::ObString(name_len_, paramed_field_name_)));
};

struct SyntaxIdentityHash
{
  int operator()(const peg::Node *node, uint64_t &hash) const
  {
    hash = reinterpret_cast<uintptr_t>(node);
    return common::OB_SUCCESS;
  }
};

// Projection identities are borrowed only during this compilation, never stored in the plan cache.
using SelectItemParamInfoMap = common::hash::ObHashMap<const peg::Node *, SelectItemParamInfo,
    common::hash::NoPthreadDefendMode, SyntaxIdentityHash, std::equal_to<const peg::Node *>>;

typedef common::ObFixedArray<ObPCParam *, common::ObIAllocator> ObRawParams;
typedef common::ObFixedArray<ObRawParams *, common::ObIAllocator> ObRawParams2DArray;


struct ObInsertBatchOptInfo
{

  ObInsertBatchOptInfo(common::ObIAllocator &allocator)
    : insert_params_count_(0),
      update_params_count_(0),
      sql_delta_length_(0),
      multi_raw_params_(allocator),
      new_reconstruct_sql_()
  {}

  TO_STRING_KV(K_(insert_params_count), K_(update_params_count),
      K_(sql_delta_length), K_(new_reconstruct_sql));

  int64_t insert_params_count_;
  int64_t update_params_count_;
  int64_t sql_delta_length_;
  ObRawParams2DArray multi_raw_params_;
  ObString new_reconstruct_sql_;
};

struct ObPlanCacheCtx : public ObILibCacheCtx
{
  ObPlanCacheCtx(const common::ObString &sql,
                 const PlanCacheMode mode,
                 common::ObIAllocator &allocator,
                 ObSqlCtx &sql_ctx,
                 ObExecContext &exec_ctx)
    : mode_(mode),
      raw_sql_(sql),
      allocator_(allocator),
      sql_ctx_(sql_ctx),
      exec_ctx_(exec_ctx),
      fp_result_(),
      compiled_param_infos_(allocator),
      not_param_info_(allocator),
      not_param_var_(allocator),
      param_charset_type_(allocator),
      normal_parse_const_cnt_(0),
      select_item_param_infos_(),
      should_add_plan_(true),
      begin_commit_stmt_(false),
      must_be_positive_index_(),
      multi_stmt_fp_results_(allocator),
      is_parameterized_execute_(false),
      ps_need_parameterized_(false),
      fixed_param_idx_(allocator),
      need_add_obj_stat_(true),
      is_inner_sql_(false),
      ab_params_(NULL),
      new_raw_sql_(),
      need_retry_add_plan_(true),
      insert_batch_opt_info_(allocator),
      is_batch_insert_opt_(false),
      is_arraybinding_(false),
      exist_local_plan_(false),
      regenerating_expired_plan_(false)
  {
    fp_result_.pc_key_.mode_ = mode_;
  }

  int init_compiled_param_infos(const ParamStore &params);

  int get_not_param_info_str(common::ObIAllocator &allocator, common::ObString &str)
  {
    int ret = common::OB_SUCCESS;
    if (not_param_info_.count() > 0) {
      int64_t size = 0;
      int64_t not_param_num = not_param_info_.count();
      for (int64_t i = 0; i < not_param_num; i++) {
        size += not_param_info_.at(i).raw_text_.length() + 2;
      }
      char *buf = (char *)allocator.alloc(size);
      if (OB_ISNULL(buf)) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
        SQL_PC_LOG(WARN, "fail to alloc memory for special param info", K(ret));
      } else {
        int64_t pos = 0;
        for (int64_t i = 0; i < not_param_num; i++) {
          pos += not_param_info_.at(i).raw_text_.to_string(buf + pos, size - pos);
          if (i != not_param_num - 1) {
            pos += snprintf(buf + pos, size - pos, ",");
          }
        }
        str = common::ObString::make_string(buf);
      }
    } else {
      /*do nothing*/
    }

    return ret;
  }

  void set_begin_commit_stmt() { begin_commit_stmt_ = true; }
  bool is_begin_commit_stmt() const { return begin_commit_stmt_; }
  void set_is_parameterized_execute() { is_parameterized_execute_ = true; }
  bool is_parameterized_execute() { return is_parameterized_execute_; }
  void set_is_inner_sql(bool v) { is_inner_sql_ = v; };
  bool is_inner_sql() const { return is_inner_sql_; } 
void set_need_retry_add_plan(bool v) { need_retry_add_plan_ = v; }
  bool need_retry_add_plan() const { return need_retry_add_plan_; }
  void set_pc_key_mode() { fp_result_.pc_key_.mode_ = mode_; }
  TO_STRING_KV(
    K(mode_),
    K(raw_sql_),
    K(not_param_info_),
    K(not_param_var_),
    K(not_param_index_),
    K(neg_param_index_),
    K(param_charset_type_),
    K(should_add_plan_),
    K(begin_commit_stmt_),
    K(is_parameterized_execute_),
    K(ps_need_parameterized_),
    K(fixed_param_idx_),
    K(need_add_obj_stat_),
    K(is_inner_sql_),
    K(new_raw_sql_),
    K(need_retry_add_plan_),
    K(insert_batch_opt_info_),
    K(is_batch_insert_opt_),
    K(is_arraybinding_),
    K(exist_local_plan_),
    K(regenerating_expired_plan_)
    );
  PlanCacheMode mode_; //control use which variables to do match

  const common::ObString &raw_sql_; //query sql
  common::ObIAllocator &allocator_; //result mem_pool
  ObSqlCtx &sql_ctx_;
  ObExecContext &exec_ctx_;
  ObFastParserResult fp_result_; //result after fast parser
  common::ObFixedArray<ObParamInfo, common::ObIAllocator> compiled_param_infos_; // used when adding a new plan
  common::ObFixedArray<NotParamInfo, common::ObIAllocator> not_param_info_; //used for match pcv in pcv_set, gen when add plan
  common::ObFixedArray<PsNotParamInfo, common::ObIAllocator> not_param_var_; //used for ps mode not param
  common::ObBitSet<common::OB_DEFAULT_BITSET_SIZE, common::ModulePageAllocator, true> not_param_index_;
  // Record negative number information, in get plan add negative sign to fast parser's negative numbers, now it is for compatibility with signature generation in outline,
  // Previously to solve the negative number issue, when introducing the normal parser to recognize negative numbers, then remove the negative sign of ?sql in the fast parser, and keep the parameterized parameters as they are
  // Add '-' before the start string, so that the generated plan cache key does not contain a negative sign. Now the plan cache handling of negative signs does not rely on this scheme,
  // But outline's signature generation depends on plan cache key, leading to the need to retain the handling of negative signs.
  common::ObBitSet<common::OB_DEFAULT_BITSET_SIZE, common::ModulePageAllocator, true> neg_param_index_;
  common::ObFixedArray<common::ObCharsetType, common::ObIAllocator> param_charset_type_;
  // Used to store the temporary table names included in the temporary table plan
  TmpTableNameArray tmp_table_names_;
  ObSqlTraits sql_traits_;
  int64_t normal_parse_const_cnt_;
  // select item parameterized information
  ParameterizationResult parameterization_;
  SelectItemParamInfoMap select_item_param_infos_;
  // According to some information when get plan fails, determine whether the newly generated plan should be added to plan cache
  bool should_add_plan_;
  // Record whether it is a begin/commit statement, used to optimize some path calls
  bool begin_commit_stmt_;

  // record which const param must be positive
  common::ObBitSet<common::OB_DEFAULT_BITSET_SIZE,
                   common::ModulePageAllocator, true> must_be_positive_index_;
  // used for store fp results for multi_stmt optimization
  common::ObFixedArray<ObFastParserResult, common::ObIAllocator> multi_stmt_fp_results_;
  bool is_parameterized_execute_;
  bool ps_need_parameterized_;
  common::ObFixedArray<int64_t, common::ObIAllocator> fixed_param_idx_;
  bool need_add_obj_stat_;
  bool is_inner_sql_;
  ParamStore *ab_params_;  // arraybinding batch parameters,
  ObString new_raw_sql_;  // values clause rebuild raw sql

  // when schema version of cache node is old, whether remove this node and retry add cache obj.
  bool need_retry_add_plan_;
  ObInsertBatchOptInfo insert_batch_opt_info_;
  bool is_batch_insert_opt_;

  bool is_arraybinding_;
  bool exist_local_plan_;
  common::ObBitSet<common::OB_DEFAULT_BITSET_SIZE, common::ModulePageAllocator, true> fmt_int_or_ch_decint_idx_;
  bool regenerating_expired_plan_;
};

struct ObPlanCacheStat
{
  uint64_t access_count_;
  uint64_t hit_count_;

  ObPlanCacheStat()
    : access_count_(0),
      hit_count_(0)
  {}

  TO_STRING_KV("access_count", access_count_,
               "hit_count", hit_count_);
};

}
}
#endif //OCEANBASE_SQL_PLAN_CACHE_OB_PLAN_CACHE_STRUCT_

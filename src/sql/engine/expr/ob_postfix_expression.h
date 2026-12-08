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

#ifndef OCEANBASE_SQL_ENGINE_EXPR_POSTFIX_EXPRESSION_
#define OCEANBASE_SQL_ENGINE_EXPR_POSTFIX_EXPRESSION_

#include "lib/string/ob_string.h"
#include "lib/container/ob_array.h"
#include "lib/container/ob_fixed_array.h"
#include "share/ob_errno.h"
#include "common/ob_string_buf.h"
#include "common/object/ob_object.h"
#include "common/row/ob_row.h"
#include "query/engine/expr/ob_sql_expression.h"
#include "query/engine/expr/ob_item_type.h"
#include "sql/engine/expr/ob_expr_operator.h"
#include "sql/engine/ob_physical_plan_ctx.h"
#include "sql/session/ob_system_variable.h"
namespace oceanbase
{
namespace common
{
class ObRowkeyInfo;
}
namespace sql
{
class ObResultSet;
class ObExprOperator;

template<typename T>
class ObSqlFixedArray
{
public:
  ObSqlFixedArray():
    data_(NULL), cap_(0), count_(0) {}
  int init(int64_t cap, common::ObIAllocator &allocator)
  {
    int ret = OB_SUCCESS;
    void *buf = NULL;
    if (cap < 0 || cap > INT32_MAX) {
      ret = OB_INVALID_ARGUMENT;
      SQL_ENG_LOG(WARN, "invalid argument", K(ret), K(cap));
    } else if (0 == cap) {
      // do nothing
    } else if (OB_ISNULL(buf = allocator.alloc(sizeof(T) * cap))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      SQL_ENG_LOG(WARN, "failed to allocate memory", K(ret), K(cap), K(sizeof(T)));
    } else {
      data_ = static_cast<T *>(buf);
      for (int32_t i = 0; i < cap; i++) {
        new (data_ + i)T();
      }
      cap_ = static_cast<int32_t>(cap);
      count_ = 0;
    }
    return ret;
  }

  int push_back(const T& obj)
  {
    int ret = OB_SUCCESS;
    if (NULL == data_) {
      ret = OB_NOT_INIT;
      SQL_ENG_LOG(WARN, "array not init", K(ret), K(data_));
    } else if (count_ >= cap_) {
      ret = OB_SIZE_OVERFLOW;
      SQL_ENG_LOG(WARN, "sql fixed array size overflow", K(ret), K(cap_), K(count_));
    } else if (OB_FAIL(copy_assign(data_[count_], obj))) {
    } else {
      count_++;
    }
    return ret;
  }
  inline T& at(const int64_t idx)
  {
    return const_cast<T &>(static_cast<const ObSqlFixedArray &>(*this).at(idx));
  }
  inline const T& at(const int64_t idx) const
  {
    OB_ASSERT(idx >= 0 && idx < cap_);
    return data_[idx];
  }
  inline T& operator[](const int64_t idx) { return at(idx); }
  inline const T& operator[](const int64_t idx) const { return at(idx); }
  inline bool empty() const { return 0 == count_; }
  inline int64_t count() const { return static_cast<int64_t>(count_); }

  int reserve(const int64_t cap, common::ObIAllocator &allocator)
  {
    int ret = OB_SUCCESS;
    if (cap < 0 || cap > INT32_MAX) {
      ret = OB_INVALID_ARGUMENT;
      SQL_ENG_LOG(WARN, "invalid argument", K(ret), K(cap));
    } else if (NULL == data_) {
      if (OB_FAIL(init(cap, allocator))) {
      }
    } else {
      if (cap > cap_) {
        ret = OB_SIZE_OVERFLOW;
        SQL_ENG_LOG(WARN, "failed to reserve capacity", K(ret), K(cap), K(cap_));
      }
    }
    return ret;
  }

  inline void reset(common::ObIAllocator &alloc) { destroy(alloc); }
  inline void reuse(common::ObIAllocator &alloc) { destroy(alloc); }
  inline void destroy(common::ObIAllocator &allocator)
  {
    if (NULL != data_) {
      for (int32_t i = 0; i < cap_; i++) {
        data_[i].~T();
      }
      allocator.free(data_);
      data_ = NULL;
    }
    cap_ = 0;
    count_ = 0;
  }

  int64_t to_string(char *buf, int64_t buf_len) const
  {
    int64_t pos = 0;
    J_ARRAY_START();
    int64_t N = count();
    for (int64_t i = 0; i < N - 1; i++) {
      BUF_PRINTO(at(i));
      J_COMMA();
    }
    if (N > 0) {
      BUF_PRINTO(at(N-1));
    }
    J_ARRAY_END();
    return pos;
  }

  const T* get_ptr() const { return data_; }

private:
  T *data_;
  int32_t cap_;
  int32_t count_;
};

class ObPostExprItem
{
public:
  ObPostExprItem()
      : v2_(),
        accuracy_(),
        item_type_(::T_INVALID)
  {}
  // setters
  OB_INLINE void set_item_type(ObItemType item_type) { item_type_ = item_type; }
  OB_INLINE void set_accuracy(const common::ObAccuracy &accuracy) { accuracy_ = accuracy; }
  int assign(const common::ObObj &obj);
  int assign(ObExprOperator *op);
  int assign(ObItemType item_type);
  int set_column(int64_t index);
  // getters
  inline ObItemType get_item_type() const {return item_type_;}
  inline const common::ObObj &get_obj() const { return *reinterpret_cast<const common::ObObj *>(&(v2_.v1_)); }
  OB_INLINE int64_t get_column() const { return v2_.cell_index_; }
  inline ObExprOperator *get_expr_operator() {return v2_.op_;}
  inline const ObExprOperator *get_expr_operator() const {return v2_.op_;}
  const common::ObAccuracy &get_accuracy() const { return accuracy_; }

  int64_t to_string(char *buf, const int64_t buf_len) const;
  // for testing
  void set_int(int64_t v) { common::ObObj obj; obj.set_int(v); assign(obj); }
  /* for unittest only */
  ///* for unittest only */

  uint16_t get_param_idx() const { return 0; }
  uint16_t get_param_num() const { return 0; }

protected:
  //common::ObObj v1_;
  // To save memory, considering that the members of v1_ and union are mutually exclusive, move v1_ inside the union
  // But the members of union can only be simple data types, so it can only construct an obobj through one buf space;
  // To ensure that the memory of v1_ is aligned.
  union
  {
    char v1_[sizeof(common::ObObj)]; // used to save obobj
    int64_t query_id_;
    int64_t cell_index_;  // column reference, aka cell index in ObRow
    ObExprOperator *op_;  // expression operator
  } v2_;
  common::ObAccuracy accuracy_;  // for const, column, questionmark
  ObItemType  item_type_;
private:
  // we need push ObPostExprItem object into ObIArray, so must allow copy and assign.
  // DISALLOW_COPY_AND_ASSIGN(ObPostExprItem);
};

// When item is column or constant (including param constant), you can directly get the value, avoiding redundant parameter checks
enum ObSqlParamNumFlag
{
  TWO_OR_THREE = -3,
  OCCUR_AS_PAIR = -2,
  MORE_THAN_ZERO = -1,
};

} // namespace sql
}// namespace oceanbase

#endif // OCEANBASE_SQL_ENGINE_EXPR_POSTFIX_EXPRESSION_H_

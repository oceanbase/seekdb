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

#ifndef OCEANBASE_SQL_ENGINE_EXPR_SQL_EXPRESSION_H_
#define OCEANBASE_SQL_ENGINE_EXPR_SQL_EXPRESSION_H_

#include "common/object/ob_object.h"
#include "common/row/ob_row.h"
#include "query/engine/expr/ob_sql_expression.h"

#include "sql/engine/expr/ob_postfix_expression.h"
#include "sql/engine/expr/ob_infix_expression.h"
#include "sql/engine/expr/ob_sql_expression_factory.h"
#include "sql/engine/sort/ob_base_sort.h"
#include "sql/engine/ob_operator.h"         // ObOpSchemaObj
namespace oceanbase
{
namespace sql
{
class ObPhysicalPlan;

class ObSqlExpression: public common::ObISqlExpression, public common::ObDLinkBase<ObSqlExpression>
{
public:
  ObSqlExpression(common::ObIAllocator &alloc, int64_t item_count = 0);
  virtual ~ObSqlExpression();

  int assign(const ObSqlExpression &other);

  int set_item_count(int64_t count);
  /**
    common::ObIAllocator &alloc, * set expression
   * @param expr [in] expression, the expression format is related to the implementation, currently defined as postfix expression
   *
   * @return error code
   */
  virtual int add_expr_item(const ObPostExprItem &item, const ObRawExpr *raw_expr = nullptr);
  inline const ObSqlFixedArray<ObInfixExprItem> &get_expr_items() const
  {
    return infix_expr_.get_exprs();
  }
  virtual void reset();

  ObInfixExpression &get_infix_expr() { return infix_expr_; }

  TO_STRING_KV(K_(infix_expr), KP(expr_));

  // check expression type
  int generate_idx_for_regexp_ops(int16_t &cur_regexp_op_count);
  inline bool is_empty() const;


  void set_is_pl_mock_default_expr(bool v) { is_pl_mock_default_expr_ = v; }
  bool get_is_pl_mock_default_expr() const { return is_pl_mock_default_expr_; }

  void set_expr(const ObExpr *expr) { expr_ = expr; }

  virtual const ObExpr *get_expr() const override { return expr_; }
private:
  DISALLOW_COPY_AND_ASSIGN(ObSqlExpression);
protected:
  ObInfixExpression infix_expr_;

  // expression for static engine, only used in PL
  bool is_pl_mock_default_expr_;
  const ObExpr *expr_;
};

inline void ObSqlExpression::reset(void)
{
  common::ObDLinkBase<ObSqlExpression>::reset();
  infix_expr_.reset();
}

inline bool ObSqlExpression::is_empty() const
{
  return infix_expr_.is_empty();
}

// ObExprOperatorFetcher is used fetch the ObExprOperator of ObExprGeneratorImpl.
// only override the add_expr_item.
struct ObExprOperatorFetcher: public ObSqlExpression
{
public:
  ObExprOperatorFetcher()
      //  the allocator is never used
      : ObSqlExpression(*lib::ObMallocAllocator::get_instance(), 0), op_(NULL)
  {}

  virtual int add_expr_item(const ObPostExprItem &item, const ObRawExpr *raw_expr) override
   {
    UNUSED(raw_expr);
    int ret = common::OB_SUCCESS;
    if (IS_EXPR_OP(item.get_item_type())) {
      if (NULL != op_) {
        ret = common::OB_ERR_UNEXPECTED;
        SQL_ENG_LOG(WARN, "only one expr operator expected", K(ret));
      } else {
        op_ = item.get_expr_operator();
      }
    } else {
      op_ = NULL;
    }
    return ret;
  }

  void reset() { op_ = NULL; }

  const ObExprOperator *op_;
};

} // end namespace sql
} // end namespace oceanbase

#endif /* OCEANBASE_SQL_ENGINE_EXPR_SQL_EXPRESSION_H_ */

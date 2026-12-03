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

#ifndef _OB_SQL_EXPR_TYPE_TO_STR_H_
#define _OB_SQL_EXPR_TYPE_TO_STR_H_

#include "sql/engine/expr/ob_expr_operator.h"
#include "sql/engine/expr/ob_i_expr_extra_info.h"
#include "sql/engine/expr/ob_expr_lob_utils.h"

namespace oceanbase
{
namespace common
{
class ObString;
}
namespace sql
{
class ObExprResType;
class ObExprTypeToStr : public ObFuncExprOperator
{
public:
    ObExprTypeToStr(common::ObIAllocator &alloc, ObExprOperatorType type,
                    const char *name, int32_t param_num, ObValidForGeneratedColFlag valid_for_generated_col, int32_t dimension,
                    bool is_internal_for_mysql = false)
      : ObFuncExprOperator(alloc, type, name, param_num, valid_for_generated_col, dimension, is_internal_for_mysql),
      alloc_(alloc), str_values_(alloc)
  {
    disable_operand_auto_cast();
  };
  virtual ~ObExprTypeToStr() {}
  virtual inline void reset();
  virtual int assign(const ObExprOperator &other);

  virtual int calc_result_type2(ObExprResType &type,
                                ObExprResType &type1,
                                ObExprResType &type2,
                                common::ObExprTypeCtx &type_ctx) const;
  virtual const common::ObIArray<common::ObString> &get_str_values() const {return str_values_;}
  virtual int shallow_copy_str_values(const common::ObIArray<common::ObString> &str_values);
  //this func is used in code generator
  virtual int deep_copy_str_values(const common::ObIArray<common::ObString> &str_values);
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const = 0;
protected:
public:
  static const int64_t EFFECTIVE_COUNT = 64;
protected:
  int cg_enum_set_expr(
      common::ObIAllocator *allocator, ObExpr &expr, ObExpr::EvalFunc eval_func) const;
  common::ObIAllocator &alloc_;
  common::ObFixedArray<common::ObString, common::ObIAllocator> str_values_;
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprTypeToStr) const;
};

inline void ObExprTypeToStr::reset()
{
  ObExprOperator::reset();
  str_values_.reset();
}

struct ObEnumSetInfo : public ObIExprExtraInfo
{
  OB_UNIS_VERSION(1);
public:
  ObEnumSetInfo(common::ObIAllocator &alloc, ObExprOperatorType type)
    : ObIExprExtraInfo(alloc, type),
      cast_mode_(0), str_values_(alloc)
  {}

 virtual ~ObEnumSetInfo() { str_values_.destroy(); }

  inline void set_allocator(common::ObIAllocator *alloc)
  {
    str_values_.set_allocator(alloc);
  }
  static int shallow_copy_str_values(
      const common::ObIArray<common::ObString> &str_values, ObStrValues &copied_values);
  static int copy_str_values(common::ObIAllocator &allocator,
                             const common::ObIArray<common::ObString> &str_values,
                             ObStrValues &copied_values);
  static int init_enum_set_info(common::ObIAllocator *allocator,
                                ObExpr &expr,
                                const ObExprOperatorType type,
                                const uint64_t cast_mode,
                                const common::ObIArray<common::ObString> &str_values);

  virtual int deep_copy(common::ObIAllocator &allocator,
                        const ObExprOperatorType type,
                        ObIExprExtraInfo *&copied_info) const override;
  TO_STRING_KV(K_(cast_mode), K_(str_values));

  uint64_t cast_mode_;
  ObStrValues str_values_;
};

class ObExprSetToStr : public ObExprTypeToStr
{
public:
  explicit ObExprSetToStr(common::ObIAllocator &alloc);
  virtual ~ObExprSetToStr();
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const override;
  static int calc_to_str_expr(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum);
  static int inner_to_str(const ObCollationType cs_type,
                          const uint64_t enum_val,
                          const ObIArray<common::ObString> &str_values,
                          common::ObTextStringResult &text_result);
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprSetToStr) const;
};

class ObExprEnumToStr : public ObExprTypeToStr
{
public:
  explicit ObExprEnumToStr(common::ObIAllocator &alloc);
  virtual ~ObExprEnumToStr();
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const override;
  static int calc_to_str_expr(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum);
  static int inner_to_str(const uint64_t enum_val,
                          const ObIArray<common::ObString> &str_values,
                          common::ObTextStringResult &text_result);
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprEnumToStr) const;
};

class ObExprSetToInnerType : public ObExprTypeToStr
{
public:
  explicit ObExprSetToInnerType(common::ObIAllocator &alloc);
  virtual ~ObExprSetToInnerType();
  virtual int calc_result_type2(ObExprResType &type,
                                ObExprResType &type1,
                                ObExprResType &type2,
                                common::ObExprTypeCtx &type_ctx) const;
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const override;
  static int calc_to_inner_expr(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum);

private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprSetToInnerType) const;
};

class ObExprEnumToInnerType : public ObExprTypeToStr
{
public:
  explicit ObExprEnumToInnerType(common::ObIAllocator &alloc);
  virtual ~ObExprEnumToInnerType();
  virtual int calc_result_type2(ObExprResType &type,
                                ObExprResType &type1,
                                ObExprResType &type2,
                                common::ObExprTypeCtx &type_ctx) const;
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const override;
  static int calc_to_inner_expr(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum);

private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprEnumToInnerType) const;
};

class ObExprInnerTypeToEnumSet : public ObExprOperator
{
public:
  explicit ObExprInnerTypeToEnumSet(common::ObIAllocator &alloc);
  virtual ~ObExprInnerTypeToEnumSet();
  virtual int calc_result_type2(ObExprResType &type,
                                ObExprResType &type1,
                                ObExprResType &type2,
                                common::ObExprTypeCtx &type_ctx) const;
  virtual int cg_expr(ObExprCGCtx &op_cg_ctx,
                      const ObRawExpr &raw_expr,
                      ObExpr &rt_expr) const override;

  static int eval_inner_type_to_enumset(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum);
private:
  DISALLOW_COPY_AND_ASSIGN(ObExprInnerTypeToEnumSet);
};

} // sql
} // oceanbase
#endif

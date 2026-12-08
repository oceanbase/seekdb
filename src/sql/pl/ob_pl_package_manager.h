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

#ifndef SRC_PL_OB_PL_PACKAGE_MANAGER_H_
#define SRC_PL_OB_PL_PACKAGE_MANAGER_H_

#include <stdint.h>
#include "lib/utility/ob_macro_utils.h"
#include "share/ob_define.h"
#include "share/schema/ob_package_info.h"

namespace oceanbase
{
namespace common
{
class ObObj;
class ObString;
}

namespace sql
{
class ObExecContext;
class ObSQLSessionInfo;
class ObSqlExpression;
class ObBasicSessionInfo;
class ObSessionVariable;
class ObRawExprFactory;
class ObRawExpr;
}

namespace share
{
namespace schema
{
class ObSchemaGetterGuard;
class ObPackageInfo;
}
}

namespace pl
{
class ObPLResolveCtx;
class ObUserDefinedType;
class ObPLVar;
class ObPLPackage;
class ObPLFunction;
struct ObPackageStateVersion;
class ObPLPackageState;
class ObPLCondition;
class ObPLCursor;
class ObPLCacheCtx;

class ObPLPackageManager
{
public:
  ObPLPackageManager() {}
  virtual ~ObPLPackageManager() {}

  int get_package_var(const ObPLResolveCtx &resolve_ctx, uint64_t package_id,
                      const common::ObString &var_name, const ObPLVar *&var, int64_t &var_idx);
  int get_package_var(const ObPLResolveCtx &resolve_ctx,
                      uint64_t package_id,
                      int64_t var_idx,
                      const ObPLVar *&var);

  int get_package_type(const ObPLResolveCtx &resolve_ctx,
                       uint64_t package_id,
                       const common::ObString &type_name,
                       const ObUserDefinedType *&user_type,
                       bool log_user_error = true);
  int get_package_type(const ObPLResolveCtx &resolve_ctx, uint64_t package_id,
                       uint64_t type_id, const ObUserDefinedType *&user_type);

  int get_package_expr(const ObPLResolveCtx &resolve_ctx,
                       uint64_t package_id, int64_t expr_idx, sql::ObSqlExpression *&expr);
  int get_package_expr(const ObPLResolveCtx &resolve_ctx, sql::ObRawExprFactory &expr_factory,
                       uint64_t package_id, int64_t expr_idx, sql::ObRawExpr *&expr);

  int get_package_spec_cursor(const ObPLResolveCtx &resolve_ctx,
                              uint64_t package_id,
                              const ObString &cursor_name,
                              const ObPLCursor *&cursor,
                              int64_t &cursor_idx);


  int get_package_cursor(const ObPLResolveCtx &resolve_ctx,
                         uint64_t package_id,
                         const common::ObString &cursor_name,
                         const ObPLCursor *&cursor,
                         int64_t &cursor_idx);


  int get_package_routine(const ObPLResolveCtx &resolve_ctx, sql::ObExecContext &exec_ctx,
                          uint64_t package_id,
                          int64_t routine_idx, ObPLFunction *&routine);

  int get_package_var_val(const ObPLResolveCtx &resolve_ctx,
                          sql::ObExecContext &exec_ctx,
                          uint64_t package_id,
                          int64_t spec_version,
                          int64_t body_version,
                          const int64_t var_idx,
                          common::ObObj &var_val);
  int set_package_var_val(const ObPLResolveCtx &resolve_ctx,
                          sql::ObExecContext &exec_ctx,
                          uint64_t package_id,
                          const int64_t var_idx,
                          const common::ObObj &var_val);

  int load_package_spec(const ObPLResolveCtx &resolve_ctx,
                        const share::schema::ObPackageInfo &package_spec_info,
                        ObPLPackage *&package_spec);
  int load_package_body(const ObPLResolveCtx &resolve_ctx,
                        const share::schema::ObPackageInfo &package_spec_info,
                        const share::schema::ObPackageInfo &package_body_info,
                        ObPLPackage *&package_body);
  int get_package_state(const ObPLResolveCtx &resolve_ctx,
                        sql::ObExecContext &exec_ctx,
                        uint64_t package_id,
                        ObPLPackageState *&package_state,
                        bool for_static_member = false);

  static int add_package_to_plan_cache(const ObPLResolveCtx &resolve_ctx, ObPLPackage *package);
  static int get_package_from_plan_cache(const ObPLResolveCtx &resolve_ctx,
                uint64_t package_id,
                ObPLPackage *&package);
  static int get_package_schema_info(share::schema::ObSchemaGetterGuard &schema_guard,
                                     uint64_t package_id,
                                     const share::schema::ObPackageInfo *&package_spec_info,
                                     const share::schema::ObPackageInfo *&package_body_info);
  int get_cached_package(const ObPLResolveCtx &resolve_ctx, uint64_t package_id,
                                ObPLPackage *&package_spec,
                                ObPLPackage *&package_body,
                                bool for_static_member = false);


private:
  DISALLOW_COPY_AND_ASSIGN(ObPLPackageManager);

  int get_cached_package_spec(const ObPLResolveCtx &resolve_ctx, uint64_t package_id,
                              ObPLPackage *&package_spec);

  int get_package_item_state(const ObPLResolveCtx &resolve_ctx,
                             sql::ObExecContext &exec_ctx,
                             ObPLPackage &package,
                             const ObPackageStateVersion &state_version,
                             ObPLPackageState *&package_state,
                             const ObPLPackage *package_for_verify);

};
} //end namespace pl
} //end namespace oceanbase
#endif /* SRC_PL_OB_PL_PACKAGE_MANAGER_H_ */

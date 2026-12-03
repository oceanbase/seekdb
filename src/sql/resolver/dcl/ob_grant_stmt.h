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

#ifndef OCEANBASE_SQL_RESOLVER_DCL_OB_GRANT_STMT_
#define OCEANBASE_SQL_RESOLVER_DCL_OB_GRANT_STMT_
#include "lib/string/ob_strings.h"
#include "share/schema/ob_priv_type.h"
#include "share/schema/ob_schema_struct.h"
#include "sql/resolver/dcl/access_privilege_stmt.h"
#include "share/ob_priv_common.h"

namespace oceanbase
{

namespace sql
{

class ObGrantStmt: public AccessPrivilegeStmt
{
public:
  explicit ObGrantStmt(common::ObIAllocator *name_pool);
  ObGrantStmt();
  virtual ~ObGrantStmt();
  int add_user(const common::ObString &user_name, const common::ObString &host_name,
               const common::ObString &pwd, const common::ObString &need_enc);
  
  void set_need_create_user(bool need_create_user) { need_create_user_ = need_create_user; }
  void set_need_create_user_priv(bool need_create_user_priv)
  { need_create_user_priv_ = need_create_user_priv; }
  void set_option(uint64_t option) { option_ = option; }
  void set_grantor_id(uint64_t grantor_id) { grantor_id_ = grantor_id; }
  bool get_need_create_user() const { return need_create_user_; }
  bool need_create_user_priv() const { return need_create_user_priv_; }
  const common::ObStrings& get_users() const { return users_; }
  const common::ObSArray<common::ObString>& get_role_names() const { return grant_arg_.roles_; };
  const ObIArray<uint64_t>& get_sel_col_ids() const { return sel_col_ids_; }
  const ObIArray<uint64_t>& get_ins_col_ids() const { return ins_col_ids_; }
  const ObIArray<uint64_t>& get_upd_col_ids() const { return upd_col_ids_; }
  const ObIArray<uint64_t>& get_ref_col_ids() const { return ref_col_ids_; }
  uint64_t get_object_id() const { return object_id_;}
  void set_object_id(uint64_t object_id) { object_id_ = object_id; }
  int set_sel_col_ids(ObSEArray<uint64_t, 4> &col_ids) { return sel_col_ids_.assign(col_ids); }
  int set_ins_col_ids(ObSEArray<uint64_t, 4> &col_ids) { return ins_col_ids_.assign(col_ids); }
  int set_upd_col_ids(ObSEArray<uint64_t, 4> &col_ids) { return upd_col_ids_.assign(col_ids); }
  int set_ref_col_ids(ObSEArray<uint64_t, 4> &col_ids) { return ref_col_ids_.assign(col_ids); }
  void set_ref_query(ObSelectStmt* ref_query) { ref_query_ = ref_query; }
  void set_grant_all_tab_priv(bool is_grant_all) { is_grant_all_tab_priv_ = is_grant_all; }

  uint64_t get_option() const { return option_; }; 
  uint64_t get_grantor_id() const { return grantor_id_; }
  ObSelectStmt* get_ref_query() const { return ref_query_; }
  
  bool is_grant_all_tab_priv() const { return is_grant_all_tab_priv_; }

  obcall::NativeRoutinePrivilegeTarget &native_target() { return grant_arg_.native_target_; }
  const obcall::NativeRoutinePrivilegeTarget &native_target() const { return grant_arg_.native_target_; }
  virtual obcall::ObDDLArg &get_ddl_arg() { return grant_arg_; }
  int add_column_privs(const ObString& column_name,const ObPrivSet priv_set) { return column_names_priv_.push_back(std::make_pair(column_name, priv_set)); }
  const ObIArray<std::pair<ObString, ObPrivType>> &get_column_privs() const { return column_names_priv_; }

  bool is_grant_stmt() const { return true; }
  DECLARE_VIRTUAL_TO_STRING;
private:
  // data members
  common::ObStrings users_;//user1, host1, pwd1, nec1; user2, host2, pwd2, nec2;..
  bool need_create_user_;
  bool need_create_user_priv_; // grant user identified by pwd
  obcall::ObGrantArg grant_arg_; // used to return exec_tid_
  common::hash::ObPlacementHashSet<common::ObString, common::MAX_ENABLED_ROLES> user_name_set_;
  common::hash::ObPlacementHashSet<common::ObString, common::MAX_ENABLED_ROLES> role_name_set_;
  uint64_t object_id_;
  uint64_t grantor_id_;
  uint64_t option_;
  ObSEArray<uint64_t, 4, common::ModulePageAllocator, true> sel_col_ids_;
  ObSEArray<uint64_t, 4, common::ModulePageAllocator, true> ins_col_ids_;
  ObSEArray<uint64_t, 4, common::ModulePageAllocator, true> upd_col_ids_;
  ObSEArray<uint64_t, 4, common::ModulePageAllocator, true> ref_col_ids_;
  ObSelectStmt *ref_query_; // Used for grant view to recursively check permissions on dependent tables, views, etc.
  bool is_grant_all_tab_priv_;

  ObSEArray<std::pair<ObString, ObPrivType>, 4> column_names_priv_;

private:
  DISALLOW_COPY_AND_ASSIGN(ObGrantStmt);
};
} // end namespace sql
} // end namespace oceanbase

#endif //OCEANBASE_SQL_RESOLVER_DCL_OB_GRANT_STMT_

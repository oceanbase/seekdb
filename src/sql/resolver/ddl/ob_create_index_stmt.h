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

#ifndef OCEANBASE_SQL_RESOLVER_DDL_CREATE_INDEX_STMT_
#define OCEANBASE_SQL_RESOLVER_DDL_CREATE_INDEX_STMT_

#include <optional>
#include "rust/cxx.h"
#include "lib/container/ob_se_array.h"
#include "lib/string/ob_string.h"
#include "lib/allocator/ob_allocator.h"
#include "common/object/ob_object.h"
#include "share/schema/ob_table_schema.h"
#include "sql/syntax.h"
#include "sql/resolver/ddl/ob_partitioned_stmt.h"
namespace oceanbase
{
namespace sql
{
namespace command
{
struct CreateIndexBinding;
}
class ObCreateIndexStmt : public ObPartitionedStmt
{
  const static int OB_DEFAULT_ARRAY_SIZE = 16;
public:
  command::DispatchRoute dispatch_route() const override;
  explicit ObCreateIndexStmt(common::ObIAllocator *name_pool);
  ObCreateIndexStmt();
  virtual ~ObCreateIndexStmt();

  obcall::ObCreateIndexArg &get_create_index_arg();
  void set_create_index_binding(rust::Box<command::CreateIndexBinding> binding);
  const command::CreateIndexBinding *get_create_index_binding() const;
  int add_storing_column(const common::ObString &column_name);
  int add_hidden_storing_column(const common::ObString &column_name);
  int add_sort_column(const obcall::ObColumnSortItem &sort_column);
  void set_comment(const common::ObString &comment);
  void set_index_name(const common::ObString &index_name);
  
  void set_index_dop(int64_t index_dop);
  int64_t get_index_dop();
  inline void set_database_name(const common::ObString &db_name);
  inline const common::ObString &get_database_name() const;
  inline const common::ObString &get_table_name() const;
  common::ObString &get_table_name();
  inline const common::ObString &get_index_name() const;
  common::ObString &get_index_name();
  inline void set_index_using_type(const share::schema::ObIndexUsingType index_using_type) {
    create_index_arg_.index_using_type_ = index_using_type;
  }
  inline void set_index_status(share::schema::ObIndexStatus status) {
     create_index_arg_.index_option_.index_status_ = status;
  }
  inline void set_if_not_exists(const bool if_not_exist) {
    create_index_arg_.if_not_exist_ = if_not_exist;
  }
  inline bool get_if_not_exists() const {
    return create_index_arg_.if_not_exist_;
  }
  inline share::schema::ObIndexUsingType get_index_using_type() const { return create_index_arg_.index_using_type_; }
  void set_table_name(const common::ObString &table_name);
  void set_name_generated_type(const ObNameGeneratedType type);

  inline void set_data_table_id(const uint64_t table_id);
  inline void set_data_index_id(const uint64_t table_id);
  inline uint64_t get_data_table_id() const;
  inline uint64_t get_data_index_id() const;
  inline void set_table_id(const uint64_t table_id);
  inline uint64_t get_table_id() const;

  virtual bool cause_implicit_commit() const { return true; }
  virtual obcall::ObDDLArg &get_ddl_arg() { return create_index_arg_; }
private:
  std::optional<rust::Box<command::CreateIndexBinding>> create_index_binding_;
  obcall::ObCreateIndexArg create_index_arg_;
  uint64_t table_id_;
  DISALLOW_COPY_AND_ASSIGN(ObCreateIndexStmt);
};

inline void ObCreateIndexStmt::set_data_table_id(const uint64_t table_id)
{
  create_index_arg_.data_table_id_ = table_id;
}

inline void ObCreateIndexStmt::set_data_index_id(const uint64_t table_id)
{
  create_index_arg_.index_table_id_ = table_id;
}

inline uint64_t ObCreateIndexStmt::get_data_table_id() const
{
  return create_index_arg_.data_table_id_;
}

inline uint64_t ObCreateIndexStmt::get_data_index_id() const
{
  return create_index_arg_.index_table_id_;
}

inline void ObCreateIndexStmt::set_table_id(const uint64_t table_id)
{
  table_id_ = table_id;
}

inline uint64_t ObCreateIndexStmt::get_table_id() const
{
  return table_id_;
}

inline void ObCreateIndexStmt::set_database_name(const common::ObString &db_name)
{
  create_index_arg_.database_name_ = db_name;
}

inline const common::ObString &ObCreateIndexStmt::get_database_name() const
{
  return create_index_arg_.database_name_;
}

inline void ObCreateIndexStmt::set_table_name(const common::ObString &table_name)
{
  create_index_arg_.table_name_ = table_name;
}

inline void ObCreateIndexStmt::set_name_generated_type(const ObNameGeneratedType type)
{
  create_index_arg_.index_schema_.set_name_generated_type(type);
}



inline const common::ObString &ObCreateIndexStmt::get_table_name() const
{
  return create_index_arg_.table_name_;
}

inline common::ObString &ObCreateIndexStmt::get_table_name()
{
  return create_index_arg_.table_name_;
}

inline const common::ObString &ObCreateIndexStmt::get_index_name() const
{
  return create_index_arg_.index_name_;
}

inline common::ObString &ObCreateIndexStmt::get_index_name()
{
  return create_index_arg_.index_name_;
}

inline void ObCreateIndexStmt::set_index_dop(int64_t index_dop) 
{
  create_index_arg_.index_schema_.set_dop(index_dop);
}

inline int64_t ObCreateIndexStmt::get_index_dop()
{
  return create_index_arg_.index_schema_.get_dop();
}
}//namespace sql
}//namespace oceanbase

#endif //OCEANBASE_SQL_RESOLVER_DDL_CREATE_INDEX_STMT_

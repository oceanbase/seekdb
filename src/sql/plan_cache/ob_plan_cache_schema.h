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

#include "share/schema/ob_table_schema.h"

namespace oceanbase
{
namespace sql
{

struct PCVSchemaObj
{
  uint64_t database_id_;
  int64_t schema_id_;
  int64_t schema_version_;
  share::schema::ObSchemaType schema_type_;
  share::schema::ObTableType table_type_;
  common::ObString table_name_;
  bool is_tmp_table_;
  bool is_explicit_db_name_;
  common::ObIAllocator *inner_alloc_;

  PCVSchemaObj() : PCVSchemaObj(nullptr) {}

  explicit PCVSchemaObj(common::ObIAllocator *alloc):
    database_id_(common::OB_INVALID_ID),
    schema_id_(common::OB_INVALID_ID),
    schema_version_(0),
    schema_type_(share::schema::OB_MAX_SCHEMA),
    table_type_(share::schema::MAX_TABLE_TYPE),
    is_tmp_table_(false),
    is_explicit_db_name_(false),
    inner_alloc_(alloc) {}

  int init(const share::schema::ObTableSchema *schema);
  int init_with_version_obj(const share::schema::ObSchemaObjVersion &schema_obj_version);
  int init_without_copy_name(const share::schema::ObSimpleTableSchemaV2 *schema);
  void set_allocator(common::ObIAllocator *alloc)
  {
    inner_alloc_ = alloc;
  }

  bool compare_schema(const share::schema::ObTableSchema &schema) const
  {
    bool ret = false;
    ret = true &&
          database_id_ == schema.get_database_id() &&
          schema_id_ == schema.get_table_id() &&
          schema_version_ == schema.get_schema_version() &&
          table_type_ == schema.get_table_type();
    return ret;
  }

  bool match_compare(const PCVSchemaObj &other) const
  {
    bool ret = true;
    ret = true
          && database_id_ == other.database_id_
          && table_type_ == other.table_type_;
    return ret;
  }

  bool operator==(const PCVSchemaObj &other) const;

  bool operator!=(const PCVSchemaObj &other) const
  {
    return !operator==(other);
  }

  void reset();
  ~PCVSchemaObj();

  TO_STRING_KV(K_(database_id),
               K_(schema_id),
               K_(schema_version),
               K_(schema_type),
               K_(table_type),
               K_(table_name),
               K_(is_tmp_table),
               K_(is_explicit_db_name));

protected:
  void reset_schema_metadata();

private:
  void assign_table_schema_metadata(const share::schema::ObSimpleTableSchemaV2 &schema);
};

} // namespace sql
} // namespace oceanbase

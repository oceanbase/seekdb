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

#define USING_LOG_PREFIX SHARE_SCHEMA
#include <algorithm>
#include "share/schema/ob_schema_service.h"
#include "lib/utility/ob_fast_convert.h"
#include "share/ob_core_table_cells.h"
#include "share/schema/ob_schema_struct.h"

namespace oceanbase
{
namespace share
{
namespace schema
{
using namespace oceanbase::common;
DEFINE_ENUM_FUNC(ObSchemaOperationType, op_type, OP_TYPE_DEF);

static_assert(OB_DDL_TABLE_OPERATION_BEGIN == 1 && OB_DDL_TABLE_OPERATION_END == 100);

static bool is_table_operation_code(int64_t code)
{
  return code > OB_DDL_TABLE_OPERATION_BEGIN && code < OB_DDL_TABLE_OPERATION_END;
}

bool is_table_operation(ObSchemaOperationType type)
{
  return is_table_operation_code(type);
}

int ObSchemaService::read_ddl_operations(const ObRefreshSchemaStatus &status, int64_t after, int64_t through,
    SchemaOperationSetWithAlloc &operations)
{
  if (after < 0 || through < 0) {
    return OB_INVALID_ARGUMENT;
  }
  operations.reset();
  return visit_ddl_operations(after, through, status.snapshot_timestamp_, [&](const DdlLogRow &row) {
    ObSchemaOperation operation;
    operation.op_type_ = static_cast<ObSchemaOperationType>(row.operation);
    if (operation.op_type_ == OB_INVALID_DDL_OP) {
      return OB_ERR_UNEXPECTED;
    }
    operation.table_id_ = row.table_id;
    operation.database_id_ = row.database_id;
    operation.column_id_ = row.column_id;
    operation.user_id_ = row.user_id;
    operation.schema_version_ = row.version;
    int ret = OB_SUCCESS;
    if (OB_FAIL(operations.write_string(row.database_name, &operation.database_name_))) {
    } else if (OB_FAIL(operations.write_string(row.table_name, &operation.table_name_))) {
    } else if (OB_FAIL(operations.push_back(operation))) {
    }
    return ret;
  });
}

int ObSchemaService::has_ddl_table_changes(const ObRefreshSchemaStatus &status, const ObArray<uint64_t> &tables,
    int64_t after, int64_t through, bool &changed)
{
  if (after >= through || tables.empty()) {
    changed = false;
    return OB_SUCCESS;
  }
  ObArray<uint64_t> sorted_tables;
  int ret = sorted_tables.assign(tables);
  if (OB_SUCC(ret)) {
    auto *begin = &sorted_tables.at(0);
    auto *end = begin + sorted_tables.count();
    std::sort(begin, end);
    ret = find_ddl_table_change(after, through, status.snapshot_timestamp_,
        [&](int64_t code, uint64_t id) {
          return is_table_operation_code(code) && std::binary_search(begin, end, id);
        }, changed);
  }
  return ret;
}

ObSchemaOperation::ObSchemaOperation()
    : schema_version_(OB_INVALID_VERSION),
      user_id_(0),
      database_id_(0),
      database_name_(""),
      column_id_(0),
      table_id_(0),
      table_name_(""),
      op_type_(OB_INVALID_DDL_OP),
      ddl_stmt_str_("")
{
}

uint64_t ObSchemaOperation::get_obj_type() const 
{
  return ObFastAtoi<uint64_t>::atoi_positive_unchecked(table_name_.ptr(), 
                                                       table_name_.ptr() + table_name_.length());
}

void ObSchemaOperation::reset()
{
  schema_version_ = OB_INVALID_VERSION;
  user_id_ = 0;
  database_id_ = 0;
  database_name_.reset();
  column_id_ = 0;
  table_id_ = 0;
  table_name_.reset();
  op_type_ = OB_INVALID_DDL_OP;
  ddl_stmt_str_.reset();
}
// Shallow copy
ObSchemaOperation& ObSchemaOperation::operator=(const ObSchemaOperation &other)
{
  if (this != &other) {
    reset();
    schema_version_ = other.schema_version_;
    user_id_ = other.user_id_;
    database_id_ = other.database_id_;
    database_name_ = other.database_name_;
    column_id_ = other.column_id_;
    table_id_ = other.table_id_;
    table_name_ = other.table_name_;
    op_type_ = other.op_type_;
    ddl_stmt_str_ = other.ddl_stmt_str_;
  }
  return *this;
}
// Not all content is serialized, obstring is not serialized
OB_SERIALIZE_MEMBER(ObSchemaOperation,
                    schema_version_,
                    user_id_,
                    table_id_,
                    database_id_,
                    column_id_,
                    op_type_,
                    outline_id_,
                    grantee_id_,
                    grantor_id_);

bool ObSchemaOperation::is_valid() const
{
  return schema_version_ >= 0 && OB_INVALID_DDL_OP != op_type_;
}

const char *ObSchemaOperation::type_str(ObSchemaOperationType op_type)
{
  return get_op_type_string(op_type);
}


int64_t ObSchemaOperation::to_string(char *buf, const int64_t buf_len) const
{
  int64_t pos = 0;
  J_KV(K_(schema_version), K_(database_id), K_(user_id), K_(database_name),
       K_(column_id), K_(table_id), "operation_type", type_str(op_type_),
       K_(outline_id),
       K_(grantee_id), K_(grantor_id),
       K_(ddl_stmt_str));
  return pos;
}

int AlterTableSchema::deserialize_columns(const char *buf, const int64_t data_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  AlterColumnSchema column;
  int64_t count = 0;
  if (OB_ISNULL(buf) || OB_UNLIKELY(data_len <= 0) || OB_UNLIKELY(pos > data_len)) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_SCHEMA_LOG(WARN, "buf should not be null", K(buf), K(data_len), K(pos), K(ret));
  } else if (pos == data_len) {
    //do nothing
  } else if (OB_FAIL(serialization::decode_vi64(buf, data_len, pos, &count))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      column.reset();
      if (OB_FAIL(column.deserialize(buf, data_len, pos))) {
      } else if (OB_FAIL(add_alter_column(column, true))) {
      } else {
      }
    }
  }
  return ret;
}


void AlterColumnSchema::reset()
{
  ObColumnSchemaV2::reset();
  alter_type_ = OB_INVALID_DDL_OP;
  origin_column_name_.reset();
  is_primary_key_ = false;
  is_autoincrement_ = false;
  is_unique_key_ = false;
  is_drop_default_ = false;
  is_set_nullable_ = false;
  is_set_default_ = false;
  check_timestamp_column_order_ = false;
  is_no_zero_date_ = false;
  next_column_name_.reset();
  prev_column_name_.reset();
  is_first_ = false;
  is_set_comment_ = false;
}


OB_SERIALIZE_MEMBER((AlterColumnSchema, ObColumnSchemaV2),
                    alter_type_,
                    origin_column_name_,
                    is_primary_key_,
                    is_autoincrement_,
                    is_unique_key_,
                    is_drop_default_,
                    is_set_nullable_,
                    is_set_default_,
                    check_timestamp_column_order_,
                    is_no_zero_date_,
                    next_column_name_,
                    prev_column_name_,
                    is_first_,
                    is_set_comment_);

DEFINE_SERIALIZE(AlterTableSchema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObTableSchema::serialize(buf, buf_len, pos))) {
  } else if (OB_FAIL(serialization::encode_vi32(buf, buf_len, pos, alter_type_))) {
  } else if (OB_FAIL(origin_table_name_.serialize(buf, buf_len, pos))) {
  } else if (OB_FAIL(new_database_name_.serialize(buf, buf_len, pos))) {
  } else if (OB_FAIL(origin_database_name_.serialize(buf, buf_len, pos))) {
  } else if (OB_FAIL(alter_option_bitset_.serialize(buf, buf_len, pos))) {
  } else if (OB_FAIL(serialization::encode_vi64(buf, buf_len, pos, sql_mode_))) {
  } else if (OB_FAIL(new_part_name_.serialize(buf, buf_len, pos))) {
  }
  return ret;
}
//
DEFINE_DESERIALIZE(AlterTableSchema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObTableSchema::deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(serialization::decode_vi32(buf, data_len, pos, ((int32_t *)(&alter_type_))))) {
  } else if (OB_FAIL(origin_table_name_.deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(new_database_name_.deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(origin_database_name_.deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(alter_option_bitset_.deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(serialization::decode_vi64(buf, data_len, pos, ((int64_t *)(&sql_mode_))))) {
  } else if (OB_FAIL(new_part_name_.deserialize(buf, data_len, pos))) {
  }
  return ret;
}

void AlterTableSchema::reset()
{
  ObTableSchema::reset();
  alter_type_ = OB_INVALID_DDL_OP,
  origin_table_name_.reset();
  new_database_name_.reset();
  origin_database_name_.reset();
  alter_option_bitset_.reset();
  sql_mode_ = SMO_DEFAULT;
  new_part_name_.reset();
}

int64_t AlterTableSchema::to_string(char *buf, const int64_t buf_len) const
{
  int64_t pos = 0;
  J_OBJ_START();
  J_KV(N_ALTER_TYPE, ObSchemaOperation::type_str(alter_type_),
       K_(origin_table_name),
       K_(new_database_name),
       K_(origin_database_name),
       K_(new_part_name));
  J_COMMA();
  J_NAME(N_ALTER_TABLE_SCHEMA);
  J_COLON();
  pos += ObTableSchema::to_string(buf + pos, buf_len - pos);
  J_OBJ_END();

  return pos;

}

int64_t AlterColumnSchema::to_string(char* buf, const int64_t buf_len) const
{
  int64_t pos = 0;
  J_OBJ_START();
  J_KV(N_ALTER_TYPE, ObSchemaOperation::type_str(alter_type_),
       K_(is_drop_default),
       K_(is_set_nullable),
       K_(is_set_default),
       K_(origin_column_name),
       K_(next_column_name),
       K_(prev_column_name),
       K_(is_unique_key),
       K_(is_set_comment));
  J_COMMA();
  J_NAME(N_ALTER_COLUMN_SCHEMA);
  J_COLON();
  pos += ObColumnSchemaV2::to_string(buf + pos, buf_len - pos);
  J_OBJ_END();
  return pos;
}

int AlterColumnSchema::assign(const ObColumnSchemaV2 &other)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObColumnSchemaV2::assign(other))) {
  }
  return ret;
}

AlterColumnSchema &AlterColumnSchema::operator=(const AlterColumnSchema &src_schema)
{
  int ret = OB_SUCCESS;
  if (this != &src_schema) {
    reset();
    alter_type_ = src_schema.alter_type_;
    is_primary_key_ = src_schema.is_primary_key_;
    is_autoincrement_ = src_schema.is_autoincrement_;
    is_unique_key_ = src_schema.is_unique_key_;
    is_drop_default_ = src_schema.is_drop_default_;
    is_set_nullable_ = src_schema.is_set_nullable_;
    is_set_default_ = src_schema.is_set_default_;
    check_timestamp_column_order_ = src_schema.check_timestamp_column_order_;
    is_no_zero_date_ = src_schema.is_no_zero_date_;
    if (OB_FAIL(ObColumnSchemaV2::assign(src_schema))) {
    } else if (OB_FAIL(deep_copy_str(src_schema.get_origin_column_name(), origin_column_name_))) {
    } else if (OB_FAIL(deep_copy_str(src_schema.get_next_column_name(), next_column_name_))) {
    } else if (OB_FAIL(deep_copy_str(src_schema.get_prev_column_name(), prev_column_name_))) {
    } else {
      is_first_ = src_schema.is_first_;
      is_set_comment_ = src_schema.is_set_comment_;
    }
  }
  if (OB_FAIL(ret)) {
    error_ret_ = ret;
  }
  return *this;
}


int AlterTableSchema::assign(const ObTableSchema &src_schema)
{
  int ret = OB_SUCCESS;
  if (this != &src_schema) {
    reset();
    int ret = common::OB_SUCCESS;
    char *buf = NULL;
    int64_t column_cnt = 0;

    if (OB_FAIL(ObSimpleTableSchemaV2::assign(src_schema))) {
    } else {
      error_ret_ = src_schema.error_ret_;
      max_used_column_id_ = src_schema.max_used_column_id_;
      rowkey_column_num_ = src_schema.rowkey_column_num_;
      index_column_num_ = src_schema.index_column_num_;
      rowkey_split_pos_ = src_schema.rowkey_split_pos_;
      part_key_column_num_ = src_schema.part_key_column_num_;
      subpart_key_column_num_ = src_schema.subpart_key_column_num_;
      block_size_ = src_schema.block_size_;
      progressive_merge_num_ = src_schema.progressive_merge_num_;
      tablet_size_ = src_schema.tablet_size_;
      pctfree_ = src_schema.pctfree_;
      autoinc_column_id_ = src_schema.autoinc_column_id_;
      auto_increment_ = src_schema.auto_increment_;
      read_only_ = src_schema.read_only_;
      load_type_ = src_schema.load_type_;
      index_using_type_ = src_schema.index_using_type_;
      def_type_ = src_schema.def_type_;
      charset_type_ = src_schema.charset_type_;
      collation_type_ = src_schema.collation_type_;
      index_attributes_set_ = src_schema.index_attributes_set_;
      session_id_ = src_schema.session_id_;
      compressor_type_ = src_schema.compressor_type_;
      lob_inrow_threshold_ = src_schema.lob_inrow_threshold_;
      micro_index_clustered_ = src_schema.micro_index_clustered_;
      if (OB_FAIL(deep_copy_str(src_schema.comment_, comment_))) {
      } else if (OB_FAIL(deep_copy_str(src_schema.parser_name_, parser_name_))) {
      } else if (OB_FAIL(deep_copy_str(src_schema.parser_properties_, parser_properties_))) {
      }

      //view schema
      view_schema_ = src_schema.view_schema_;

      reserved_table_ids_ = src_schema.reserved_table_ids_;

      depend_table_ids_ = src_schema.depend_table_ids_;
      depend_mock_fk_parent_table_ids_ = src_schema.depend_mock_fk_parent_table_ids_;

      //copy columns
      column_cnt = src_schema.column_cnt_;

      aux_lob_meta_tid_ = src_schema.aux_lob_meta_tid_;
      aux_lob_piece_tid_ = src_schema.aux_lob_piece_tid_;
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(set_simple_index_infos(src_schema.get_simple_index_infos()))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(assign_constraint(src_schema))) {
      }
    }

    //prepare memory
    if (OB_SUCC(ret)) {
      if (OB_FAIL(rowkey_info_.reserve(src_schema.rowkey_info_.get_size()))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(shadow_rowkey_info_.reserve(src_schema.shadow_rowkey_info_.get_size()))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(index_info_.reserve(src_schema.index_info_.get_size()))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(partition_key_info_.reserve(src_schema.partition_key_info_.get_size()))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(subpartition_key_info_.reserve(src_schema.subpartition_key_info_.get_size()))) {
      }
    }

    if (OB_SUCC(ret)) {
      int64_t id_hash_array_size = get_id_hash_array_mem_size(column_cnt);
      if (NULL == (buf = static_cast<char*>(alloc(id_hash_array_size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
        LOG_ERROR("Fail to allocate memory for id_hash_array, ", K(id_hash_array_size), K(ret));
      } else if (NULL == (id_hash_array_ = new (buf) IdHashArray(id_hash_array_size))) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    if (OB_SUCC(ret)) {
      int64_t name_hash_array_size = get_name_hash_array_mem_size(column_cnt);
      if (NULL == (buf = static_cast<char*>(alloc(name_hash_array_size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (NULL == (name_hash_array_ = new (buf) NameHashArray(name_hash_array_size))) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    if (OB_SUCCESS == ret && column_cnt > 0) {
      column_array_ = static_cast<ObColumnSchemaV2**>(alloc(sizeof(AlterColumnSchema*)
                                                            * column_cnt));
      if (NULL == column_array_) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
        LOG_ERROR("Fail to allocate memory for column_array_", K(ret));
      } else {
        MEMSET(column_array_, 0, sizeof(AlterColumnSchema*) * column_cnt);
        column_array_capacity_ = column_cnt;
      }
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < column_cnt; ++i) {
      AlterColumnSchema column;
      if (OB_FAIL(column.assign(*src_schema.column_array_[i]))) {
      } else if (OB_FAIL(add_column<AlterColumnSchema>(column))) {
      } else {
      }
    }

  }
  if (OB_SUCC(ret) && OB_FAIL(deep_copy_str(src_schema.index_params_, index_params_))) {
  }

  if (OB_SUCC(ret)) {
    semistruct_encoding_type_ = src_schema.semistruct_encoding_type_;
  }
  return ret;
}

int AlterTableSchema::add_alter_column(const AlterColumnSchema &alter_column_schema,
                                       const bool need_allocate)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  AlterColumnSchema *local_column = NULL;
  if (!alter_column_schema.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_LOG(WARN, "The column is not valid, ", K(ret));
  } else if (need_allocate) {
    if (NULL == (buf = static_cast<char*>(alloc(sizeof(AlterColumnSchema))))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      SHARE_LOG(ERROR, "Fail to allocate memory, ", "size", sizeof(AlterColumnSchema), K(ret));
    } else {
      //deep copy
      if (NULL == (local_column = new (buf) AlterColumnSchema(allocator_))) {
        ret = OB_ERR_UNEXPECTED;
        SHARE_LOG(WARN, "Fail to new local_column", K(ret));
      } else {
        *local_column = alter_column_schema;
        if (!local_column->is_valid()) {
          ret = OB_ERR_UNEXPECTED;
          SHARE_LOG(WARN, "The local column is not valid, ", K(ret));
        } else if (OB_FAIL(add_col_to_column_array(local_column))) {
        } else {
        }
      }
    }
  } else {
    if (OB_FAIL(add_col_to_column_array(const_cast<AlterColumnSchema *>(&alter_column_schema)))) {
    }
  }
  return ret;
}

int AlterTableSchema::assign_subpartition_key_info(const common::ObPartitionKeyInfo& src_info)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(subpartition_key_info_.reserve(src_info.get_size()))) {
  } else {
    const ObRowkeyColumn *ObRowkeyInfo = NULL;
    for (int i = 0; OB_SUCC(ret) && i < src_info.get_size(); i++) {
      ObRowkeyInfo = src_info.get_column(i);
      if (OB_FAIL(subpartition_key_info_.set_column(i, *ObRowkeyInfo))) {
      }
    }
  }
  return ret;
}

DEFINE_GET_SERIALIZE_SIZE(AlterTableSchema)
{
  int64_t size = 0;
  size += ObTableSchema::get_serialize_size();
  size += serialization::encoded_length_vi32(static_cast<int32_t>(alter_type_));
  size += origin_table_name_.get_serialize_size();
  size += new_database_name_.get_serialize_size();
  size += origin_database_name_.get_serialize_size();
  size += alter_option_bitset_.get_serialize_size();
  size += serialization::encoded_length_vi64(sql_mode_);
  size += new_part_name_.get_serialize_size();
  return size;
}

bool ObSchemaService::is_formal_version(const int64_t schema_version)
{
  return schema_version % SCHEMA_VERSION_INC_STEP == 0;
}


int ObSchemaService::gen_core_temp_version(const int64_t schema_version,
                                           int64_t &core_temp_version)
{
  int ret = OB_SUCCESS;
  if (!is_formal_version(schema_version)) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_SCHEMA_LOG(WARN, "schema_version is not formal version", K(schema_version), K(ret));
  } else {
    core_temp_version = schema_version - 2;
  }
  return ret;
}

int ObSchemaService::gen_sys_temp_version(const int64_t schema_version,
                                          int64_t &sys_temp_version)
{
  int ret = OB_SUCCESS;
  if (!is_formal_version(schema_version)) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_SCHEMA_LOG(WARN, "schema_version is not formal version", K(schema_version), K(ret));
  } else {
    sys_temp_version = schema_version - 1;
  }
  return ret;
}

int ObSchemaService::alloc_table_schema(const ObTableSchema &table,
                                        ObIAllocator &allocator,
                                        ObTableSchema *&allocated_table_schema)
{
  int ret = OB_SUCCESS;
  allocated_table_schema = NULL;
  void *buf = NULL;
  if (NULL == (buf = allocator.alloc(sizeof(ObTableSchema)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    SHARE_SCHEMA_LOG(ERROR, "alloc table schema failed", K(ret));
  } else if (NULL == (allocated_table_schema = new (buf) ObTableSchema(&allocator))) {
    ret = OB_ERR_UNEXPECTED;
    SHARE_SCHEMA_LOG(WARN, "placement new failed", K(ret));
  } else if (OB_FAIL((*allocated_table_schema).assign(table))){
  }
  return ret;
}

} //end of namespace schema
} //end of namespace share
} //end of namespace oceanbase

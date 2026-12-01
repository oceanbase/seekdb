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

#define USING_LOG_PREFIX SQL_RESV
#include "rust/config.h"
#include "rust/sql_command.h"
#include "sql/resolver/ddl/ob_create_index_resolver.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"
#include "sql/session/ob_local_session_var.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share::schema;
namespace sql
{
ObCreateIndexResolver::ObCreateIndexResolver(ObResolverParams &params)
   : ObDDLResolver(params)
{
}

ObCreateIndexResolver::~ObCreateIndexResolver()
{
}

namespace command
{
struct IndexDefinitionAdapter
{
  ObCreateIndexResolver &resolver;
  ObCreateIndexStmt *stmt = nullptr;
  const ObTableSchema *table = nullptr;

  IndexTableResult load_target(TableNameInput input, IndexForm form);
  IndexQualifierResult compare_qualifier(rust::Slice<const uint8_t> qualifier) const;
  int lower_name(rust::Slice<const uint8_t> input);
  IndexOptionsResult lower_columns_and_options(const peg::Node &syntax,
      rust::Slice<const IndexColumnInput> columns, bool use_hash);
  int build(const peg::Node &syntax, const IndexBuildLayout &layout);
};

static ObString index_definition_text(rust::Slice<const uint8_t> text)
{
  return ObString(static_cast<int32_t>(text.size()), reinterpret_cast<const char *>(text.data()));
}

static rust::Vec<uint8_t> index_definition_bytes(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (int32_t i = 0; i < text.length(); ++i) {
    bytes.push_back(text.ptr()[i]);
  }
  return bytes;
}

IndexTableResult IndexDefinitionAdapter::load_target(TableNameInput input, IndexForm form)
{
  int ret = OB_SUCCESS;
  IndexTableResult result{};
  ObString table_name;
  ObString database_name;
  bool explicit_database = false;
  switch (form) {
    case IndexForm::Normal: resolver.index_keyname_ = ObDDLResolver::NORMAL_KEY; break;
    case IndexForm::Unique: resolver.index_keyname_ = ObDDLResolver::UNIQUE_KEY; break;
    case IndexForm::Spatial: resolver.index_keyname_ = ObDDLResolver::SPATIAL_KEY; break;
    case IndexForm::Fulltext: resolver.index_keyname_ = ObDDLResolver::FTS_KEY; break;
    case IndexForm::Vector: resolver.index_keyname_ = ObDDLResolver::VEC_KEY; break;
    case IndexForm::Multivalue:
    case IndexForm::UniqueMultivalue: ret = OB_ERR_UNEXPECTED; break;
  }

  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(stmt = resolver.create_stmt<ObCreateIndexStmt>())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("create index stmt failed", K(ret));
  } else if (OB_ISNULL(resolver.session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(resolver.stmt_ = stmt)) {
  } else if (OB_FAIL(resolver.fill_session_info_into_arg(resolver.session_info_, stmt))) {
  } else if (OB_FAIL(resolver.resolve_table_name(index_definition_text(input.table), input.has_database,
      index_definition_text(input.database), table_name, database_name, explicit_database))) {
  } else if (OB_FAIL(resolver.set_database_name(database_name))) {
  } else {
    stmt->set_database_name(database_name);
    stmt->set_table_name(table_name);
    stmt->set_name_generated_type(GENERATED_TYPE_USER);
    if (OB_FAIL(resolver.schema_checker_->get_table_schema(database_name, table_name, false, table))) {
      if (ret == OB_TABLE_NOT_EXIST) {
        ObCStringHelper helper;
        LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database_name), helper.convert(table_name));
        LOG_WARN("table not exist", K(ret), K(database_name), K(table_name));
      }
    } else if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      stmt->set_table_id(table->get_table_id());
      result.database = index_definition_bytes(database_name);
      result.table = index_definition_bytes(table_name);
      result.partitioned = table->is_partitioned_table();
    }
  }
  result.code = ret;
  return result;
}

IndexQualifierResult IndexDefinitionAdapter::compare_qualifier(rust::Slice<const uint8_t> qualifier) const
{
  int ret = OB_SUCCESS;
  uint64_t table_database = OB_INVALID_ID;
  uint64_t named_database = OB_INVALID_ID;
  if (OB_FAIL(resolver.schema_checker_->get_database_id(stmt->get_database_name(), table_database))) {
  } else if (OB_FAIL(resolver.schema_checker_->get_database_id(index_definition_text(qualifier), named_database))) {
  }
  return {ret, table_database == named_database};
}

int IndexDefinitionAdapter::lower_name(rust::Slice<const uint8_t> input)
{
  int ret = OB_SUCCESS;
  ObString index_name;
  ObCollationType collation = CS_TYPE_INVALID;
  if (OB_FAIL(ob_write_string(*resolver.allocator_, index_definition_text(input), index_name))) {
  } else if (OB_FAIL(resolver.session_info_->get_collation_connection(collation))) {
  } else if (OB_FAIL(ObSQLUtils::check_index_name(collation, index_name))) {
  } else {
    stmt->set_index_name(index_name);
  }
  return ret;
}

IndexOptionsResult IndexDefinitionAdapter::lower_columns_and_options(const peg::Node &syntax,
    rust::Slice<const IndexColumnInput> columns, bool use_hash)
{
  int ret = OB_SUCCESS;
  const auto definition = peg::index_definition(syntax);
  IndexOptionsResult result{};
  if (OB_FAIL(resolver.resolve_index_columns(columns, resolver.index_keyname_,
      definition.options, stmt, table))) {
  } else if (FALSE_IT(stmt->set_index_using_type(use_hash ? USING_HASH : USING_BTREE))) {
  } else if (OB_FAIL(resolver.resolve_index_options(definition.options, *stmt))) {
  } else {
    switch (resolver.index_keyname_) {
      case ObDDLResolver::NORMAL_KEY: result.form = IndexForm::Normal; break;
      case ObDDLResolver::UNIQUE_KEY: result.form = IndexForm::Unique; break;
      case ObDDLResolver::SPATIAL_KEY: result.form = IndexForm::Spatial; break;
      case ObDDLResolver::FTS_KEY: result.form = IndexForm::Fulltext; break;
      case ObDDLResolver::VEC_KEY: result.form = IndexForm::Vector; break;
      case ObDDLResolver::MULTI_KEY: result.form = IndexForm::Multivalue; break;
      case ObDDLResolver::MULTI_UNIQUE_KEY: result.form = IndexForm::UniqueMultivalue; break;
      default: ret = OB_ERR_UNEXPECTED; break;
    }
    switch (resolver.index_scope_) {
      case ObDDLResolver::NOT_SPECIFIED: result.scope = IndexScope::Default; break;
      case ObDDLResolver::LOCAL_INDEX: result.scope = IndexScope::Local; break;
      case ObDDLResolver::GLOBAL_INDEX: result.scope = IndexScope::Global; break;
    }
  }
  result.code = ret;
  return result;
}

int IndexDefinitionAdapter::build(const peg::Node &syntax, const IndexBuildLayout &layout)
{
  int ret = OB_SUCCESS;
  auto &index = stmt->get_create_index_arg();
  if (OB_FAIL(resolver.apply_index_layout(*table, layout))) {
  } else if (layout.global && OB_FAIL(resolver.generate_global_index_schema(stmt))) {
  } else if (peg::index_definition(syntax).has_partition &&
             OB_FAIL(resolver.resolve_index_partition_node(peg::index_definition_partition(syntax), stmt))) {
  } else {
    stmt->set_if_not_exists(layout.if_not_exists);
    if (layout.inherit_block_size) {
      index.index_option_.block_size_ = table->get_block_size();
    }
  }

  if (OB_SUCC(ret) && OB_FAIL(resolver.resolve_hints(peg::index_hints(syntax), *stmt, *table))) {
  }
  if (OB_SUCC(ret) && is_vec_index(index.index_type_)) {
    int64_t pos = 0;
    char *buf = nullptr;
    if (!is_vec_index(resolver.vec_index_type_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (FALSE_IT(index.index_type_ = resolver.vec_index_type_)) {
    } else if (FALSE_IT(index.index_schema_.set_index_params(resolver.index_params_))) {
    } else if (table->is_view_table()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "create vector index on view table is");
    } else if (OB_ISNULL(buf = static_cast<char *>(resolver.allocator_->alloc(OB_MAX_PROC_ENV_LENGTH)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(ObExecEnv::gen_exec_env(*resolver.session_info_, buf, OB_MAX_PROC_ENV_LENGTH, pos))) {
    } else {
      index.vidx_refresh_info_.exec_env_.assign_ptr(buf, pos);
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(share::ObFtsIndexBuilderUtil::check_supportability_for_building_index(table, &index))) {
      LOG_WARN("fail to check supportability for building index", K(table), K(index));
    } else if (OB_FAIL(index.based_schema_object_infos_.push_back(
        ObBasedSchemaObjectInfo(table->get_table_id(), TABLE_SCHEMA, table->get_schema_version())))) {
    } else if (OB_FAIL(resolver.add_based_udt_info(*table))) {
    }
  }
  return ret;
}

IndexTableResult load_index_table(IndexDefinitionAdapter &ctx, TableNameInput table, IndexForm form) noexcept
{
  return ctx.load_target(table, form);
}

IndexQualifierResult compare_index_qualifier(const IndexDefinitionAdapter &ctx,
    rust::Slice<const uint8_t> qualifier) noexcept
{
  return ctx.compare_qualifier(qualifier);
}

int32_t lower_index_name(IndexDefinitionAdapter &ctx, rust::Slice<const uint8_t> name) noexcept
{
  return ctx.lower_name(name);
}

IndexOptionsResult lower_index_columns_and_options(IndexDefinitionAdapter &ctx, const peg::Node &statement,
    rust::Slice<const IndexColumnInput> columns, bool use_hash) noexcept
{
  return ctx.lower_columns_and_options(statement, columns, use_hash);
}

int32_t build_index_schema(IndexDefinitionAdapter &ctx, const peg::Node &statement, IndexBuildLayout layout) noexcept
{
  return ctx.build(statement, layout);
}
} // namespace command

int ObCreateIndexResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  command::IndexDefinitionAdapter adapter{*this};
  auto binding = command::bind_index_definition(statement, adapter);
  using Status = command::IndexDefinitionStatus;
  switch (binding->index_definition_status()) {
    case Status::Bound:
      adapter.stmt->set_create_index_binding(std::move(binding));
      break;
    case Status::UnexpectedStatement:
      ret = OB_ERR_UNEXPECTED;
      break;
    case Status::SemanticError:
      ret = binding->index_definition_code();
      break;
    case Status::QualifiedName:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "Index name including database name is");
      break;
    case Status::MultipleVectorColumns:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "multi vector index column is");
      break;
    case Status::GlobalFulltext:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "global fulltext index is");
      break;
    case Status::GlobalMultivalue:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "not support global multivalue index");
      break;
    case Status::GlobalVector:
      ret = OB_NOT_SUPPORTED;
      break;
    case Status::GlobalSpatialOnPartitionedTable:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "spatial global index");
      break;
  }
  if (adapter.stmt != nullptr) {
    DEBUG_SYNC(HANG_BEFORE_RESOLVER_FINISH);
  }
  return ret;
}

int ObCreateIndexResolver::resolve_index_columns(
    rust::Slice<const command::IndexColumnInput> columns,
    const int64_t index_keyname_value,
    rust::Slice<const peg::Node> options,
    ObCreateIndexStmt *crt_idx_stmt,
    const ObTableSchema *tbl_schema)
{
  int ret = OB_SUCCESS;
  bool is_prefix_index = false;
  if (OB_ISNULL(crt_idx_stmt) || OB_ISNULL(tbl_schema) || OB_ISNULL(params_.syntax_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const bool is_vec_index = (index_keyname_ == INDEX_KEYNAME::VEC_KEY);
    for (int32_t i = 0; OB_SUCC(ret) && i < columns.size(); ++i) {
      const auto &column = columns[i];
      const auto &expression = column.expression;
      ObColumnSortItem sort_item;
      {
        sort_item.is_func_index_ = column.functional;
        const ObString spelling = column.functional ? params_.syntax_->source(expression)
            : command::index_definition_text(column.name);
        if (OB_FAIL(ob_write_string(*allocator_, spelling, sort_item.column_name_))) {
        }
        bool is_multi_value_index = false;
        if (OB_SUCC(ret) && OB_FAIL(share::ObMulValueIndexBuilderUtil::adjust_index_type(sort_item.column_name_,
                                                                  is_multi_value_index,
                                                                  reinterpret_cast<int*>(&index_keyname_)))) {
        } else if (is_multi_value_index
                   && column.explicit_direction) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "ASC/DESC for multivalue index is");
        } else if (is_multi_value_index) {
          ObCreateIndexArg &index_arg =crt_idx_stmt->get_create_index_arg();
          if (index_keyname_ == MULTI_KEY) {
            index_arg.index_type_ = INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL;
          }
        }
        if (OB_SUCC(ret)) {
          const ObColumnSchemaV2 *column_schema = NULL;
          if (OB_NOT_NULL(column_schema = tbl_schema->get_column_schema(sort_item.column_name_))) {
            if (ob_is_collection_sql_type(column_schema->get_data_type())) {
              bool is_sparse_vec_col = false;
              if (index_keyname_ != INDEX_KEYNAME::VEC_KEY) {
                ret = OB_NOT_SUPPORTED;
                LOG_USER_ERROR(OB_NOT_SUPPORTED, "create index on vector or array column is");
              } else if (OB_FAIL(share::ObVectorIndexUtil::is_sparse_vec_col(column_schema->get_extended_type_info(), is_sparse_vec_col))) {
              }
            }
          }
        }
      }
      // Prefix index prefix length
      if (OB_FAIL(ret)) {
      } else if (column.has_prefix) {
        sort_item.prefix_len_ = column.prefix;
        if (0 == sort_item.prefix_len_) {
          ret = OB_KEY_PART_0;
          LOG_USER_ERROR(OB_KEY_PART_0, sort_item.column_name_.length(), sort_item.column_name_.ptr());
        }
        is_prefix_index = true;
      } else {
        sort_item.prefix_len_ = 0;
      }
      // not support fts or vec index in same table
      if (OB_SUCC(ret)) {
        bool has_fts_index = false;
        bool has_vec_index = false;
        if (OB_ISNULL(session_info_)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(share::ObVectorIndexUtil::check_table_has_vector_of_fts_index(
            *tbl_schema, *(schema_checker_->get_schema_guard()), has_fts_index, has_vec_index))) {
        }
      }
      if (OB_FAIL(ret)) {
        // do nothing
      } else if (index_keyname_ == MULTI_KEY || index_keyname_ == MULTI_UNIQUE_KEY) {
        if (!config::_enable_add_fulltext_index_to_existing_table()) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "build multivalue index afterward");
        }
      } else if (index_keyname_ == FTS_KEY) {
        if (OB_ISNULL(session_info_)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(resolve_fts_index_constraint(*tbl_schema,
                                                        sort_item.column_name_,
                                                        index_keyname_value))) {
        }
      } else if (index_keyname_ == INDEX_KEYNAME::VEC_KEY) {
        if (sort_item.is_func_index_) {
          ret = OB_ERR_FUNCTIONAL_INDEX_ON_FIELD;
        } else if (OB_FAIL(resolve_vec_index_constraint(*tbl_schema,
                                                        *schema_checker_,
                                                        sort_item.column_name_,
                                                        index_keyname_value,
                                                        options))) {
        }
      } else { // spatial index, NOTE resolve_spatial_index_constraint() will set index_keyname
        const bool is_explicit_order = column.explicit_direction;
        if (OB_FAIL(resolve_spatial_index_constraint(*tbl_schema, sort_item.column_name_,
            columns.size(), index_keyname_value, is_explicit_order, sort_item.is_func_index_ ? &expression : nullptr, NULL, is_prefix_index))) {
        }
      }
      // Index sorting method
      if (OB_FAIL(ret)) {
      } else {
        sort_item.order_type_ = common::ObOrderType::ASC;
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(add_sort_column(sort_item))) {
      } else { /*do nothing*/ }
    }
    ObCreateIndexArg &index_arg = crt_idx_stmt->get_create_index_arg();
    if (OB_SUCC(ret) && is_vec_index && index_arg.index_columns_.count() > 0) {
      const ObColumnSortItem &sort_item = index_arg.index_columns_.at(0);
      if (OB_FAIL(set_vec_column_name(sort_item.column_name_))) {
      } else if (OB_FAIL(set_table_name(tbl_schema->get_table_name()))) {
      }
    }

    // Check whether the new index is on the same columns as old indexes.
  }
  return ret;
}

int ObCreateIndexResolver::resolve_index_options(rust::Slice<const peg::Node> options, ObCreateIndexStmt &stmt)
{
  int ret = OB_SUCCESS;
  if (!options.empty()) {
    if (OB_FAIL(resolve_table_options(options, true))) {
    } else {
      stmt.set_index_dop(table_dop_);
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < store_column_names_.count(); ++i) {
    ret = stmt.add_storing_column(store_column_names_.at(i));
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < hidden_store_column_names_.count(); ++i) {
    ret = stmt.add_hidden_storing_column(hidden_store_column_names_.at(i));
  }
  if (OB_SUCC(ret) && has_index_using_type_) {
    stmt.set_index_using_type(index_using_type_);
  }
  return ret;
}

/**
 * @brief Add some information from the session to arg
 * @param session Current session
 * @param crt_idx_stmt stmt
 * @return ret
 */
int ObCreateIndexResolver::fill_session_info_into_arg(const sql::ObSQLSessionInfo *session,
                                                      ObCreateIndexStmt *crt_idx_stmt)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(session));
  CK (OB_NOT_NULL(crt_idx_stmt));
  if (OB_SUCC(ret)) {
    ObCreateIndexArg &arg = crt_idx_stmt->get_create_index_arg();
    if (OB_FAIL(ObLocalSessionVarHelper::load_session_vars(session, arg.local_session_var_))) {
    }
  }
  return ret;
}

int ObCreateIndexResolver::add_sort_column(const ObColumnSortItem &sort_column)
{
  int ret = OB_SUCCESS;
  ObCreateIndexStmt *create_index_stmt = NULL;
  ObColumnNameWrapper column_key(sort_column.column_name_, sort_column.prefix_len_);
  bool check_prefix_len = false;
  if (OB_ISNULL(stmt_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    create_index_stmt = static_cast<ObCreateIndexStmt*>(stmt_);
  }
  if (OB_FAIL(ret)) {
    //empty
  } else if (is_column_exists(sort_column_array_, column_key, check_prefix_len)) {
    ret = OB_ERR_COLUMN_DUPLICATE;
    LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, sort_column.column_name_.length(), sort_column.column_name_.ptr());
   } else if (OB_FAIL(sort_column_array_.push_back(column_key))) {
  } else if (OB_FAIL(create_index_stmt->add_sort_column(sort_column))) {
  }
  return ret;
}

int ObCreateIndexResolver::apply_index_layout(const ObTableSchema &table,
    const command::IndexBuildLayout &layout)
{
  int ret = OB_SUCCESS;
  if (table.get_table_id() == OB_INVALID_ID) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(stmt_) || OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto &stmt = static_cast<ObCreateIndexStmt &>(*stmt_);
    auto &index = stmt.get_create_index_arg();
    index.index_key_ = static_cast<int64_t>(index_keyname_);
    index.index_option_.index_status_ = INDEX_STATUS_UNAVAILABLE;
    global_ = layout.global;
    using Form = command::IndexForm;
    switch (layout.form) {
      case Form::Normal:
        index.index_type_ = global_ ? INDEX_TYPE_NORMAL_GLOBAL : INDEX_TYPE_NORMAL_LOCAL;
        break;
      case Form::Unique:
        index.index_type_ = global_ ? INDEX_TYPE_UNIQUE_GLOBAL : INDEX_TYPE_UNIQUE_LOCAL;
        break;
      case Form::Spatial:
        index.index_type_ = global_ ? INDEX_TYPE_SPATIAL_GLOBAL : INDEX_TYPE_SPATIAL_LOCAL;
        break;
      case Form::Fulltext: index.index_type_ = INDEX_TYPE_FTS_INDEX_LOCAL; break;
      case Form::Multivalue: index.index_type_ = INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL; break;
      case Form::UniqueMultivalue: index.index_type_ = INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL; break;
      case Form::Vector: index.index_type_ = INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL; break;
    }
    index.index_option_.block_size_ = block_size_;
    index.index_option_.progressive_merge_num_ = progressive_merge_num_;
    index.index_option_.index_attributes_set_ = index_attributes_set_;
    index.index_option_.parser_name_ = parser_name_;
    index.index_option_.parser_properties_ = parser_properties_;
    index.with_rowid_ = with_rowid_;
    index.sql_mode_ = session_info_->get_sql_mode();
    index.is_index_scope_specified_ = layout.explicit_scope;
    stmt.set_comment(comment_);
    if (layout.form == Form::Vector &&
        OB_FAIL(share::ObVecIndexBuilderUtil::generate_vec_index_name(
            allocator_, index.index_type_, index.index_name_, index.index_name_))) {
    } else if (layout.form == Form::Fulltext &&
        OB_FAIL(share::ObFtsIndexBuilderUtil::generate_fts_parser_name_and_property(table, index, allocator_))) {
    }
  }
  return ret;
}

int ObCreateIndexResolver::add_based_udt_info(const share::schema::ObTableSchema &tbl_schema)
{
  int ret = OB_SUCCESS;
  ObCreateIndexStmt *create_index_stmt = static_cast<ObCreateIndexStmt*>(stmt_);
  if (OB_ISNULL(create_index_stmt) || OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTableSchema::const_column_iterator begin = tbl_schema.column_begin();
    ObTableSchema::const_column_iterator end = tbl_schema.column_end();
    ObCreateIndexArg &arg = create_index_stmt->get_create_index_arg();
    for (; OB_SUCC(ret) && begin != end; begin++) {
      ObColumnSchemaV2 *col = (*begin);
      if (OB_ISNULL(col)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col->is_extend()) {
      }
    }
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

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
#include "sql/resolver/ddl/ob_index_builder_util.h"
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
  const ObTableSchema *global_table = nullptr;
  ObColumnSortItem key;
  const ObColumnSchemaV2 *key_column = nullptr;

  IndexTableResult load_target(TableNameInput input, IndexForm form);
  IndexQualifierResult compare_qualifier(rust::Slice<const uint8_t> qualifier) const;
  int lower_name(rust::Slice<const uint8_t> input);
  StandaloneIndexKeyStart begin_key(const IndexColumnInput &column);
  int check_key_catalog() const;
  int check_key_domain(const IndexColumnInput &column, StandaloneIndexDomainCheck input);
  int append_key(int32_t prefix);
  int finish_vector_key();
  IndexOptionsResult lower_options(const BoundIndexOptions &options, bool use_hash);
  int apply_layout(const IndexBuildLayout &layout);
  GlobalIndexTargetResult lookup_global_target();
  int build_global_schema();
  int report_wrong_global_target() const;
  int apply_partition(const BoundPartition &partition);
  int apply_hint(DdlParallelHint hint);
  int finalize(IndexFinalizationStep step);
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
  if (OB_FAIL(ob_write_string(*resolver.allocator_, index_definition_text(input), index_name))) {
  } else if (OB_FAIL(resolver.check_index_name(index_name))) {
  } else {
    stmt->set_index_name(index_name);
  }
  return ret;
}

StandaloneIndexKeyStart IndexDefinitionAdapter::begin_key(const IndexColumnInput &column)
{
  int ret = OB_SUCCESS;
  StandaloneIndexKeyStart result{};
  key.reset();
  key_column = nullptr;
  if (OB_ISNULL(stmt) || OB_ISNULL(table) || OB_ISNULL(resolver.params_.syntax_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    key.is_func_index_ = column.functional;
    const ObString spelling = column.functional ? resolver.params_.syntax_->source(column.expression)
        : index_definition_text(column.name);
    if (OB_FAIL(ob_write_string(*resolver.allocator_, spelling, key.column_name_))) {
    } else if (OB_FAIL(resolver.bind_index_key_expression(
        key.column_name_, column.explicit_direction, result.multivalue_expression))) {
    } else if (OB_FAIL(resolver.index_form(resolver.index_keyname_, result.form))) {
    } else {
      key_column = table->get_column_schema(key.column_name_);
      result.collection = key_column != nullptr && ob_is_collection_sql_type(key_column->get_data_type());
    }
  }
  result.code = ret;
  return result;
}

int IndexDefinitionAdapter::check_key_catalog() const
{
  int ret = OB_SUCCESS;
  bool has_fts_index = false;
  bool has_vec_index = false;
  if (OB_ISNULL(resolver.session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = share::ObVectorIndexUtil::check_table_has_vector_of_fts_index(
        *table, *resolver.schema_checker_->get_schema_guard(), has_fts_index, has_vec_index);
  }
  return ret;
}

int IndexDefinitionAdapter::check_key_domain(const IndexColumnInput &column, StandaloneIndexDomainCheck input)
{
  int ret = OB_SUCCESS;
  const auto declared = resolver.index_keyname(input.declared);
  switch (input.domain) {
    case StandaloneIndexKeyDomain::Fulltext:
      ret = resolver.resolve_fts_index_constraint(*table, key.column_name_, declared);
      break;
    case StandaloneIndexKeyDomain::Vector:
      ret = resolver.resolve_vec_index_constraint(*table, *resolver.schema_checker_,
          key.column_name_, declared, input.has_vector_parameters);
      break;
    case StandaloneIndexKeyDomain::Spatial:
      ret = resolver.resolve_spatial_index_constraint(*table, key.column_name_, input.count, declared,
          column.explicit_direction, column.functional ? &column.expression : nullptr, nullptr, input.has_prefix);
      break;
  }
  return ret;
}

int IndexDefinitionAdapter::append_key(int32_t prefix)
{
  key.prefix_len_ = prefix;
  return resolver.add_sort_column(key);
}

int IndexDefinitionAdapter::finish_vector_key()
{
  int ret = OB_SUCCESS;
  const auto &columns = stmt->get_create_index_arg().index_columns_;
  if (OB_FAIL(resolver.set_vec_column_name(columns.at(0).column_name_))) {
  } else if (OB_FAIL(resolver.set_table_name(table->get_table_name()))) {
  }
  return ret;
}

IndexOptionsResult IndexDefinitionAdapter::lower_options(const BoundIndexOptions &options, bool use_hash)
{
  IndexOptionsResult result{};
  stmt->set_index_using_type(use_hash ? USING_HASH : USING_BTREE);
  result.code = resolver.apply_index_definition_options(options, *stmt);
  if (OB_SUCCESS == result.code) {
    result.code = resolver.index_form(resolver.index_keyname_, result.form);
  }
  return result;
}

int IndexDefinitionAdapter::apply_layout(const IndexBuildLayout &layout)
{
  return resolver.apply_index_layout(*table, layout);
}

GlobalIndexTargetResult IndexDefinitionAdapter::lookup_global_target()
{
  int ret = OB_SUCCESS;
  GlobalIndexTargetResult result{};
  const auto &arg = stmt->get_create_index_arg();
  if (OB_ISNULL(resolver.schema_checker_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolver.schema_checker_->get_table_schema(
      arg.database_name_, arg.table_name_, false, global_table))) {
  } else if (OB_ISNULL(global_table)) {
    ret = OB_TABLE_NOT_EXIST;
  } else {
    result.allow_system_ddl = config::enable_sys_table_ddl();
    result.is_base_table = global_table->is_user_table() || global_table->is_tmp_table();
  }
  if (OB_TABLE_NOT_EXIST == ret) {
    ObCStringHelper helper;
    LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(arg.database_name_), helper.convert(arg.table_name_));
    LOG_WARN("table not exist", K(ret), "database_name", arg.database_name_, "table_name", arg.table_name_);
  }
  result.code = ret;
  return result;
}

int IndexDefinitionAdapter::report_wrong_global_target() const
{
  const int ret = OB_ERR_WRONG_OBJECT;
  const auto &arg = stmt->get_create_index_arg();
  ObCStringHelper helper;
  LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(arg.database_name_), helper.convert(arg.table_name_), "BASE_TABLE");
  const ObTableType table_type = global_table->get_table_type();
  LOG_WARN("Not support to create index on non-normal table", K(ret), K(table_type), K(arg));
  return ret;
}

struct GlobalIndexSchemaWriter
{
  ObCreateIndexArg &source;
  const ObTableSchema &catalog_table;
  ObIAllocator &allocator;
  ObCreateIndexArg &draft;
  ObTableSchema table;
  ObArray<ObColumnSchemaV2 *> generated_columns;
};

int32_t write_global_index_schema(GlobalIndexSchemaWriter &ctx, GlobalIndexSchemaWrite step) noexcept
{
  int ret = OB_SUCCESS;
  switch (step) {
    case GlobalIndexSchemaWrite::CopyTable:
      ret = ctx.table.assign(ctx.catalog_table);
      break;
    case GlobalIndexSchemaWrite::CopyArgument:
      ret = ctx.draft.assign(ctx.source);
      break;
    case GlobalIndexSchemaWrite::BindKeys:
      ret = share::ObIndexBuilderUtil::adjust_expr_index_args(
          ctx.draft, ctx.table, ctx.allocator, ctx.generated_columns);
      break;
    case GlobalIndexSchemaWrite::BuildColumns:
      ret = share::ObIndexBuilderUtil::set_index_table_columns(ctx.draft, ctx.table, ctx.draft.index_schema_);
      break;
    case GlobalIndexSchemaWrite::PublishSchema:
      ret = ctx.source.index_schema_.assign(ctx.draft.index_schema_);
      break;
  }
  return ret;
}

int IndexDefinitionAdapter::build_global_schema()
{
  int ret = OB_SUCCESS;
  auto &source = stmt->get_create_index_arg();
  SMART_VAR(ObCreateIndexArg, draft) {
    source.index_schema_.set_table_type(USER_INDEX);
    source.index_schema_.set_index_type(source.index_type_);
    GlobalIndexSchemaWriter writer{source, *global_table, *resolver.allocator_, draft, {}, {}};
    ret = bind_global_index_schema(writer);
  }
  return ret;
}

int IndexDefinitionAdapter::apply_partition(const BoundPartition &partition)
{
  return resolver.apply_index_partition(partition, stmt);
}

int IndexDefinitionAdapter::apply_hint(DdlParallelHint hint)
{
  int ret = OB_SUCCESS;
  OZ(resolver.apply_parallel_hint(hint, *stmt, stmt->get_index_dop()));
  return ret;
}

int IndexDefinitionAdapter::finalize(IndexFinalizationStep step)
{
  int ret = OB_SUCCESS;
  auto &index = stmt->get_create_index_arg();
  switch (step) {
    case IndexFinalizationStep::InheritBlockSize:
      index.index_option_.block_size_ = table->get_block_size();
      break;
    case IndexFinalizationStep::VectorMetadata:
      if (!is_vec_index(resolver.vec_index_type_)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        index.index_type_ = resolver.vec_index_type_;
        index.index_schema_.set_index_params(resolver.index_params_);
      }
      break;
    case IndexFinalizationStep::VectorEnvironment: {
      int64_t pos = 0;
      char *buf = static_cast<char *>(resolver.allocator_->alloc(OB_MAX_PROC_ENV_LENGTH));
      if (OB_ISNULL(buf)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(ObExecEnv::gen_exec_env(*resolver.session_info_, buf, OB_MAX_PROC_ENV_LENGTH, pos))) {
      } else {
        index.vidx_refresh_info_.exec_env_.assign_ptr(buf, pos);
      }
      break;
    }
    case IndexFinalizationStep::CheckSupport:
      if (OB_FAIL(share::ObFtsIndexBuilderUtil::check_supportability_for_building_index(table, &index))) {
        LOG_WARN("fail to check supportability for building index", K(table), K(index));
      }
      break;
    case IndexFinalizationStep::TableDependency:
      ret = index.based_schema_object_infos_.push_back(
          ObBasedSchemaObjectInfo(table->get_table_id(), TABLE_SCHEMA, table->get_schema_version()));
      break;
    case IndexFinalizationStep::UdtDependencies:
      ret = resolver.add_based_udt_info(*table);
      break;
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

StandaloneIndexKeyStart begin_standalone_index_key(IndexDefinitionAdapter &ctx, const IndexColumnInput &column) noexcept
{
  return ctx.begin_key(column);
}

void set_standalone_multivalue_storage(IndexDefinitionAdapter &ctx) noexcept
{
  ctx.stmt->get_create_index_arg().index_type_ = INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL;
}

int32_t validate_standalone_vector_type(const IndexDefinitionAdapter &ctx) noexcept
{
  bool is_sparse = false;
  return share::ObVectorIndexUtil::is_sparse_vec_col(ctx.key_column->get_extended_type_info(), is_sparse);
}

int32_t check_standalone_index_key_catalog(const IndexDefinitionAdapter &ctx) noexcept
{
  return ctx.check_key_catalog();
}

bool standalone_multivalue_enabled() noexcept
{
  return config::_enable_add_fulltext_index_to_existing_table();
}

int32_t check_standalone_index_key_domain(IndexDefinitionAdapter &ctx, const IndexColumnInput &column,
    StandaloneIndexDomainCheck input) noexcept
{
  return ctx.check_key_domain(column, input);
}

int32_t append_standalone_index_key(IndexDefinitionAdapter &ctx, int32_t prefix) noexcept
{
  return ctx.append_key(prefix);
}

int32_t finish_standalone_vector_key(IndexDefinitionAdapter &ctx) noexcept
{
  return ctx.finish_vector_key();
}

int32_t report_standalone_index_key_error(const IndexDefinitionAdapter &ctx,
    StandaloneIndexKeyDiagnostic diagnostic) noexcept
{
  switch (diagnostic) {
    case StandaloneIndexKeyDiagnostic::Collection:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "create index on vector or array column is");
      return OB_NOT_SUPPORTED;
    case StandaloneIndexKeyDiagnostic::ZeroPrefix:
      LOG_USER_ERROR(OB_KEY_PART_0, ctx.key.column_name_.length(), ctx.key.column_name_.ptr());
      return OB_KEY_PART_0;
    case StandaloneIndexKeyDiagnostic::MultivalueDisabled:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "build multivalue index afterward");
      return OB_NOT_SUPPORTED;
    case StandaloneIndexKeyDiagnostic::FunctionalVector:
      return OB_ERR_FUNCTIONAL_INDEX_ON_FIELD;
  }
  return OB_ERR_UNEXPECTED;
}

IndexOptionsResult lower_index_definition_options(IndexDefinitionAdapter &ctx,
    const BoundIndexOptions &options, bool use_hash) noexcept
{
  return ctx.lower_options(options, use_hash);
}

int32_t apply_index_build_layout(IndexDefinitionAdapter &ctx, IndexBuildLayout layout) noexcept
{
  return ctx.apply_layout(layout);
}

GlobalIndexTargetResult lookup_global_index_target(IndexDefinitionAdapter &ctx) noexcept
{
  return ctx.lookup_global_target();
}

int32_t with_global_index_schema(IndexDefinitionAdapter &ctx) noexcept
{
  return ctx.build_global_schema();
}

int32_t apply_index_build_partition(IndexDefinitionAdapter &ctx, const BoundPartition &partition) noexcept
{
  return ctx.apply_partition(partition);
}

void set_index_build_existence(IndexDefinitionAdapter &ctx, bool if_not_exists) noexcept
{
  ctx.stmt->set_if_not_exists(if_not_exists);
}

int32_t apply_index_build_hint(IndexDefinitionAdapter &ctx, DdlParallelHint hint) noexcept
{
  return ctx.apply_hint(hint);
}

bool index_build_is_vector(const IndexDefinitionAdapter &ctx) noexcept
{
  return is_vec_index(ctx.stmt->get_create_index_arg().index_type_);
}

bool index_build_is_view(const IndexDefinitionAdapter &ctx) noexcept
{
  return ctx.table->is_view_table();
}

int32_t apply_index_finalization(IndexDefinitionAdapter &ctx, IndexFinalizationStep step) noexcept
{
  return ctx.finalize(step);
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
    case Status::VectorOnView:
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "create vector index on view table is");
      break;
    case Status::GlobalWrongObject:
      ret = adapter.report_wrong_global_target();
      break;
  }
  if (adapter.stmt != nullptr) {
    DEBUG_SYNC(HANG_BEFORE_RESOLVER_FINISH);
  }
  return ret;
}

int ObCreateIndexResolver::apply_index_definition_options(const command::BoundIndexOptions &options, ObCreateIndexStmt &stmt)
{
  int ret = OB_SUCCESS;
  if (options.present) {
    if (OB_FAIL(apply_index_options(options))) {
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
    index.index_type_ = index_storage_type(layout.storage);
    index.index_option_.block_size_ = block_size_;
    index.index_option_.progressive_merge_num_ = progressive_merge_num_;
    index.index_option_.index_attributes_set_ = index_attributes_set_;
    index.index_option_.parser_name_ = parser_name_;
    index.index_option_.parser_properties_ = parser_properties_;
    index.with_rowid_ = with_rowid_;
    index.sql_mode_ = session_info_->get_sql_mode();
    index.is_index_scope_specified_ = layout.explicit_scope;
    stmt.set_comment(comment_);
    if (layout.storage == command::IndexStorage::VectorLocal &&
        OB_FAIL(share::ObVecIndexBuilderUtil::generate_vec_index_name(
            allocator_, index.index_type_, index.index_name_, index.index_name_))) {
    } else if (layout.storage == command::IndexStorage::FulltextLocal &&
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

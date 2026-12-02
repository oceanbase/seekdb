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
#include "sql/resolver/ddl/ob_create_table_resolver.h"
#include "sql/resolver/ddl/create_table_command.h"
#include "common/timezone/ob_time_convert.h"
#include "sql/syntax.h"
#include "sql/resolver/dml/ob_select_resolver.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"
#include "sql/rewrite/ob_transform_utils.h"
#include "sql/optimizer/ob_optimizer_util.h"
#include "sql/resolver/ddl/ob_index_builder_util.h"
#include "share/ob_server_struct.h"
#include "sql/optimizer/ob_optimizer_util.h"
#include "query/vector/ob_vector_index_util.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share;
using namespace share::schema;
using namespace omt;
namespace sql
{
ObCreateTableResolver::ObCreateTableResolver(ObResolverParams &params)
    : ObCreateTableResolverBase(params),
      cur_column_id_(OB_APP_MIN_COLUMN_ID - 1),
      primary_keys_(),
      column_name_set_(),
      index_arg_(),
      current_index_name_set_(),
      cur_udt_set_id_(0),
      vec_index_col_ids_(),
      has_vec_index_(false),
      has_fts_index_(false),
      has_multivalue_index_(false)
{
}

ObCreateTableResolver::~ObCreateTableResolver()
{
}

uint64_t ObCreateTableResolver::gen_column_id()
{
  return ++cur_column_id_;
}

int64_t ObCreateTableResolver::get_primary_key_size() const
{
  return primary_keys_.count();
}

int ObCreateTableResolver::add_primary_key_part(const ObString &column_name,
                                                ObArray<ObColumnResolveStat> &stats,
                                                int64_t &pk_data_length)
{
  int ret = OB_SUCCESS;
  ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
  ObColumnSchemaV2 *col = NULL;
  if (OB_ISNULL(create_table_stmt)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "stmt is null", KP(create_table_stmt), K(ret));
  } else if (OB_FAIL(ObCreateTableResolverBase::add_primary_key_part(column_name,
                                                              create_table_stmt->get_create_table_arg().schema_,
                                                              primary_keys_.count(),
                                                              pk_data_length,
                                                              col))) {
  } else if (OB_FAIL(primary_keys_.push_back(col->get_column_id()))) {
  } else {
    // Primary key columns cannot be set null or default null; the following
    // check enforces that rule during create table.
    ObColumnResolveStat *stat = NULL;
    for (int64_t i = 0; NULL == stat && OB_SUCC(ret) && i < stats.count(); ++i) {
      if (stats.at(i).column_id_ == col->get_column_id()) {
        stat = &stats.at(i);
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(stat)) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(WARN, "fail to find column stat", K(ret), K(column_name));
    } else if (stat->is_set_null_ || (stat->is_set_default_value_ && col->get_cur_default_value().is_null())) {
      ret = OB_ERR_PRIMARY_CANT_HAVE_NULL;
    }
  }
  return ret;
}

int ObCreateTableResolver::add_hidden_tablet_seq_col()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt_)) {
    ret = OB_INVALID_ARGUMENT;
    SQL_RESV_LOG(WARN, "stmt is NULL", K(stmt_), K(ret));
  } else if (0 == get_primary_key_size()) {
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    ObTableSchema &table_schema = create_table_stmt->get_create_table_arg().schema_;
    ObColumnSchemaV2 hidden_pk;
    hidden_pk.reset();
    hidden_pk.set_column_id(OB_HIDDEN_PK_INCREMENT_COLUMN_ID);
    hidden_pk.set_data_type(ObUInt64Type);
    hidden_pk.set_nullable(false);
    hidden_pk.set_is_hidden(true);
    hidden_pk.set_charset_type(CHARSET_BINARY);
    hidden_pk.set_collation_type(CS_TYPE_BINARY);
    if (OB_FAIL(hidden_pk.set_column_name(OB_HIDDEN_PK_INCREMENT_COLUMN_NAME))) {
    } else if (OB_FAIL(primary_keys_.push_back(OB_HIDDEN_PK_INCREMENT_COLUMN_ID))) {
    } else {
      hidden_pk.set_rowkey_position(primary_keys_.count());
      if (OB_FAIL(table_schema.add_column(hidden_pk))) {
      }
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(WARN, "tablet seq expects to be the first primary key", K(stmt_), K(ret));
  }
  return ret;
}

namespace command
{
static CreationStorageLimits creation_storage_limits()
{
  return {OB_MAX_USER_ROW_LENGTH, OB_MAX_VARCHAR_LENGTH, OB_MAX_LOB_HANDLE_LENGTH, OB_MAX_VARCHAR_LENGTH_KEY};
}

static int read_creation_column_width(const ObColumnSchemaV2 &column, CreationColumnWidth &width)
{
  const auto type = column.get_data_type();
  width.varchar = ob_is_string_tc(type);
  width.lob = is_lob_storage(type);
  if (width.lob) {
    width.lob_max = ObAccuracy::MAX_ACCURACY[type].get_length();
  }
  return column.is_string_type() || width.lob
      ? column.get_byte_length(width.bytes, false) : OB_SUCCESS;
}

struct CreateTableCompileAdapter
{
  ObCreateTableResolver &resolver;
  CreateTableCommandStmt &statement;
  uint64_t source_database_id = OB_INVALID_ID;

  CreateTableCompileAdapter(ObCreateTableResolver &resolver, CreateTableCommandStmt &statement)
      : resolver(resolver), statement(statement) {}

  CreationTargetFact target(TableNameInput input)
  {
    int ret = OB_SUCCESS;
    CreationTargetFact result{};
    ObString table;
    ObString database;
    bool explicitly_qualified = false;
    OZ(resolver.resolve_table_name(syntax_text(input.table), input.has_database,
        syntax_text(input.database), table, database, explicitly_qualified));
    if (OB_SUCC(ret)) {
      result.protected_database = database == OB_PUBLIC_SCHEMA_NAME
          || (database == OB_RECYCLEBIN_SCHEMA_NAME
              && resolver.session_info_->get_session_type() == ObSQLSessionInfo::USER_SESSION);
      for (const auto byte : sql_bytes(table)) {
        result.name.table.push_back(byte);
      }
      for (const auto byte : sql_bytes(database)) {
        result.name.database.push_back(byte);
      }
    }
    result.code = ret;
    return result;
  }

  int initialize(TableNameInput input)
  {
    int ret = OB_SUCCESS;
    uint64_t database_id = OB_INVALID_ID;
    const ObString table = syntax_text(input.table);
    const ObString database = syntax_text(input.database);
    OZ(resolver.set_table_name(table));
    if (OB_SUCC(ret) && OB_FAIL(resolver.schema_checker_->get_database_id(database, database_id))) {
      if (ret == OB_ERR_BAD_DATABASE) {
        LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database.length(), database.ptr());
      }
      LOG_WARN("get database id failed", K(ret));
    }
    OZ(resolver.set_database_name(database));
    OZ(ob_write_string(*resolver.allocator_, database, statement.get_non_const_db_name()));
    if (OB_SUCC(ret)) {
      source_database_id = database_id;
      if (!ObCharset::case_insensitive_equal(ObString(OB_SYS_DATABASE_NAME), database)) {
        database_id = resolver.generate_table_id();
      }
      statement.set_database_id(database_id);
    }
    return ret;
  }

  EncodingFact database_encoding() const
  {
    int ret = OB_SUCCESS;
    const ObDatabaseSchema *schema = nullptr;
    EncodingFact fact{};
    if (OB_FAIL(resolver.schema_checker_->get_database_schema(source_database_id, schema))) {
    } else if (OB_ISNULL(schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      fact.found = true;
      fact.charset = static_cast<uint16_t>(schema->get_charset_type());
      fact.collation = static_cast<uint16_t>(schema->get_collation_type());
    }
    fact.code = ret;
    return fact;
  }

  void apply_encoding(uint16_t charset, uint16_t collation)
  {
    resolver.charset_type_ = static_cast<ObCharsetType>(charset);
    resolver.collation_type_ = static_cast<ObCollationType>(collation);
  }

  bool has_physical_primary() const
  {
    return resolver.get_primary_key_size() > 0;
  }

  TableOptionFacts begin_options(uint16_t charset, uint16_t collation, const CreationKeyLayout &layout)
  {
    resolver.reset();
    apply_encoding(charset, collation);
    if (layout.tablet_sequence_mode) {
      resolver.table_mode_.table_organization_mode_ = layout.heap ? TOM_HEAP_ORGANIZED : TOM_INDEX_ORGANIZED;
      resolver.table_mode_.pk_exists_ = layout.has_physical_primary ? TOM_TABLE_WITH_PK : TOM_TABLE_WITHOUT_PK;
      resolver.table_mode_.pk_mode_ = TPKM_TABLET_SEQ_PK;
    }
    auto &schema = statement.get_create_table_arg().schema_;
    if (!schema.is_sys_table()) {
      resolver.pctfree_ = 0;
    }
    schema.set_micro_index_clustered(false);
    return {OB_SUCCESS, {true, false, false, schema.is_user_table(), OB_NOT_NULL(resolver.session_info_),
        OB_MAX_PCTFREE, OB_MAX_LOB_INROW_THRESHOLD}, {OB_MIN_LOB_CHUNK_SIZE, OB_MAX_LOB_CHUNK_SIZE}};
  }

  int scalar_option(const BoundScalarOption &bound)
  {
    return resolver.apply_bound_scalar_option(bound, false, false);
  }

  int json_storage(const BoundJsonStorage &bound)
  {
    int ret = resolver.validate_table_option_target();
    OZ(resolver.apply_json_storage(bound));
    return ret;
  }

  CreationStorageFacts storage_facts() const
  {
    CreationStorageFacts facts{};
    if (OB_ISNULL(resolver.session_info_)) {
      facts.code = OB_NOT_INIT;
      SQL_RESV_LOG_RET(WARN, facts.code, "session_info is null.");
    } else {
      facts.tablet_size = resolver.tablet_size_;
      facts.progressive_merge_num = resolver.progressive_merge_num_;
      facts.explicit_format = resolver.store_format_ != OB_STORE_FORMAT_INVALID;
      facts.explicit_compressor = !resolver.compress_method_.empty();
      facts.max_compressor_buffer = OB_MAX_HEADER_COMPRESSOR_NAME_LENGTH;
      facts.has_lob_threshold = resolver.is_set_lob_inrow_threshold_;
      facts.lob_threshold = resolver.lob_inrow_threshold_;
      if (!facts.has_lob_threshold) {
        facts.session_lob_threshold = resolver.session_info_->get_default_lob_inrow_threshold();
      }
      facts.min_lob_threshold = OB_MIN_LOB_INROW_THRESHOLD;
      facts.max_lob_threshold = OB_MAX_LOB_INROW_THRESHOLD;
      facts.auto_increment_cache = resolver.auto_increment_cache_size_;
      facts.semistruct_encoding = resolver.semistruct_encoding_type_.is_enable_semistruct_encoding();
    }
    return facts;
  }

  int apply_storage(const CreationStorageOptions &options)
  {
    int ret = OB_SUCCESS;
    auto &schema = statement.get_create_table_arg().schema_;
    schema.set_block_size(resolver.block_size_);
    schema.set_tablet_size(options.tablet_size);
    schema.set_pctfree(resolver.pctfree_);
    schema.set_collation_type(resolver.collation_type_);
    schema.set_charset_type(resolver.charset_type_);
    schema.set_auto_increment(resolver.auto_increment_);
    schema.set_read_only(resolver.read_only_);
    schema.set_enable_row_movement(resolver.enable_row_movement_);
    schema.set_table_mode_struct(resolver.table_mode_);
    schema.set_dop(resolver.table_dop_);
    schema.set_progressive_merge_num(options.progressive_merge_num);

    if (options.use_default_format) {
      if (OB_FAIL(ObStoreFormat::find_store_format_type(syntax_text(options.default_format), resolver.store_format_))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!ObStoreFormat::is_store_format_valid(resolver.store_format_)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    OZ(resolver.get_row_store_type(resolver.store_format_, resolver.row_store_type_));

    if (OB_SUCC(ret)) {
      switch (options.compression) {
        case CreationCompression::Explicit:
          break;
        case CreationCompression::Configured:
          resolver.compress_method_ = syntax_text(options.compressor_name);
          break;
        case CreationCompression::NameTooLong:
          ret = OB_BUF_NOT_ENOUGH;
          break;
        case CreationCompression::Unknown:
          ret = OB_ERR_UNEXPECTED;
          break;
      }
    }
    if (OB_SUCC(ret)) {
      schema.set_row_store_type(resolver.row_store_type_);
      schema.set_store_format(resolver.store_format_);
      schema.set_progressive_merge_round(1);
      if (OB_FAIL(schema.set_compress_func_name(resolver.compress_method_))
          || OB_FAIL(schema.set_comment(resolver.comment_))) {
        SQL_RESV_LOG(WARN, "set table options failed", K(ret));
      }
    }
    if (OB_SUCC(ret)) {
      resolver.lob_inrow_threshold_ = options.lob_threshold;
      if (!options.valid_lob_threshold) {
        ret = OB_INVALID_ARGUMENT;
        SQL_RESV_LOG(ERROR, "invalid inrow threshold", K(ret), K(options.lob_threshold));
        LOG_USER_ERROR(OB_INVALID_ARGUMENT, "invalid inrow threshold");
      } else {
        schema.set_lob_inrow_threshold(options.lob_threshold);
      }
    }
    if (OB_SUCC(ret) && options.set_auto_increment_cache) {
      schema.set_auto_increment_cache_size(options.auto_increment_cache);
    }
    if (OB_SUCC(ret)) {
      if (!options.semistruct_supported) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "semistruct encoding is not supported");
      } else {
        schema.set_semistruct_encoding_type(resolver.semistruct_encoding_type_);
      }
    }

    if (OB_SUCC(ret)) {
      const auto storage = validate_creation_storage(*this, schema.get_column_count(),
          schema.get_lob_inrow_threshold(), creation_storage_limits());
      using Status = CreationStorageStatus;
      switch (storage.status) {
        case Status::Valid:
          break;
        case Status::ReadError:
          ret = storage.code;
          break;
        case Status::ColumnLength: {
          const auto *column = schema.get_column_schema_by_idx(storage.slot);
          if (OB_ISNULL(column)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
            LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, column->get_column_name(),
                static_cast<int32_t>(storage.max_length));
          }
          break;
        }
        case Status::RowSize:
          ret = OB_ERR_TOO_BIG_ROWSIZE;
          SQL_RESV_LOG(WARN, "too big rowsize", KR(ret), K(storage.data_bytes), K(storage.key_bytes));
          break;
      }
    }
    if (OB_SUCC(ret)) {
      schema.set_collation_type(resolver.collation_type_);
      schema.set_charset_type(resolver.charset_type_);
    }
    return ret;
  }

  CreationStoredColumn storage_column(size_t slot) const
  {
    CreationStoredColumn facts{};
    const auto &schema = statement.get_create_table_arg().schema_;
    const auto *column = schema.get_column_schema_by_idx(slot);
    if (OB_ISNULL(column)) {
      facts.code = OB_ERR_UNEXPECTED;
    } else {
      facts.code = read_creation_column_width(*column, facts.width);
      facts.collection = column->is_collection();
      if (facts.collection) {
        facts.collection_default = ObAccuracy::DDL_DEFAULT_ACCURACY[ObCollectionSQLType].get_length();
      }
      facts.rowkey = column->is_rowkey_column();
      facts.string_lob = column->is_string_lob();
    }
    return facts;
  }

  ColumnBindingFacts column_facts() const
  {
    return resolver.column_binding_facts(false);
  }

  int elements(const CreationElementPlan &plan, const TableElementOrder &order,
               bool heap_organized, uint16_t charset, uint16_t collation, rust::Vec<size_t> &indexes)
  {
    apply_encoding(charset, collation);
    resolver.table_organization_ = heap_organized ? ObDDLResolver::OB_HEAP_ORGANIZATION : ObDDLResolver::OB_INDEX_ORGANIZATION;
    return resolver.apply_table_element_plan(plan, order, indexes);
  }

  int query(const peg::Node &node, bool specified_columns)
  {
    return resolver.bind_ctas_query(node, specified_columns);
  }

  int apply_partition_layout(const BoundPartition &definition)
  {
    if (resolver.stmt_ == nullptr || resolver.allocator_ == nullptr || resolver.session_info_ == nullptr) {
      return OB_NOT_INIT;
    }
    return definition.levels.empty()
        ? OB_SUCCESS : resolver.apply_partition(&statement, definition, statement.get_create_table_arg().schema_);
  }

  size_t primary_partition_key_count() const
  {
    return statement.get_create_table_arg().schema_.get_partition_key_info().get_size();
  }

  CreationGeneratedPartitionKey read_generated_partition_key(size_t slot) const
  {
    const auto &schema = statement.get_create_table_arg().schema_;
    const auto *key = schema.get_partition_key_info().get_column(slot);
    const auto *column = key == nullptr ? nullptr : schema.get_column_schema(key->column_id_);
    return column == nullptr ? CreationGeneratedPartitionKey{OB_ERR_UNEXPECTED, false, 0}
                             : CreationGeneratedPartitionKey{OB_SUCCESS, column->is_generated_column(), column->get_column_id()};
  }

  int rebind_generated_partition_key(uint64_t column_id)
  {
    int ret = OB_SUCCESS;
    const auto &schema = statement.get_create_table_arg().schema_;
    const auto *column = schema.get_column_schema(column_id);
    ObString text;
    ObRawExpr *expression = nullptr;
    if (OB_ISNULL(column) || OB_ISNULL(resolver.params_.expr_factory_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column->get_cur_default_value().get_string(text))) {
    } else if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(nullptr, text,
        *resolver.params_.expr_factory_, *resolver.session_info_, schema, expression,
        resolver.schema_checker_))) {
    }
    return ret;
  }

  int check_partition_coverage()
  {
    return statement.get_create_table_arg().schema_.check_primary_key_cover_partition_column();
  }

  int complete(bool if_not_exists, bool add_tablet_sequence)
  {
    int ret = OB_SUCCESS;
    auto &schema = statement.get_create_table_arg().schema_;
    if (add_tablet_sequence) {
      OZ(resolver.add_hidden_tablet_seq_col());
    }
    OZ(resolver.check_skip_index(schema));
    if (OB_SUCC(ret)) {
      schema.set_define_user_id(resolver.session_info_->get_priv_user_id());
      statement.set_if_not_exists(if_not_exists);
      OZ(schema.set_table_name(resolver.table_name_));
      if (OB_SUCC(ret)) {
        statement.set_database_id(OB_INVALID_ID);
      }
    }
    return ret;
  }

  DefinitionName new_check_name() const
  {
    return generate_check_name(resolver.params_, sql_bytes(resolver.table_name_));
  }

  int apply_check(const peg::Node &expression, const ObString &name, bool generated, bool enforced)
  {
    return resolver.apply_check_constraint(expression, name, generated, enforced,
        statement.get_create_table_arg().constraint_list_, nullptr);
  }

  size_t begin_indexes()
  {
    resolver.vec_index_col_ids_.reset();
    resolver.has_vec_index_ = false;
    resolver.has_fts_index_ = false;
    return OB_USER_MAX_ROWKEY_COLUMN_NUMBER;
  }

  int apply_index(const CreationIndex &index)
  {
    resolver.reset();
    resolver.index_attributes_set_ = OB_DEFAULT_INDEX_ATTRIBUTES_SET;
    return resolver.apply_index(index);
  }

  int finish_indexes(bool validate)
  {
    int ret = OB_SUCCESS;
    if (validate && (resolver.has_fts_index_ || resolver.has_multivalue_index_ || resolver.has_vec_index_)) {
      ret = resolver.check_building_domain_index_legal();
    }
    resolver.current_index_name_set_.reset();
    return ret;
  }

  int apply_foreign_key(const BoundForeignKey &key)
  {
    ObCreateForeignKeyArg arg;
    int ret = resolver.apply_foreign_key(key, arg, false);
    OZ(statement.get_foreign_key_arg_list().push_back(arg));
    return ret;
  }

  int retain_partitions()
  {
    return resolver.deep_copy_string_in_part_expr(&statement);
  }

  int parallel_hint(DdlParallelHint hint)
  {
    return resolver.apply_parallel_hint(hint, statement, statement.get_create_table_arg().schema_.get_dop());
  }
};

CreationTargetFact resolve_creation_target(CreateTableCompileAdapter &ctx, TableNameInput name) noexcept
{
  return ctx.target(name);
}

int32_t initialize_creation_schema(CreateTableCompileAdapter &ctx, TableNameInput name) noexcept
{
  return ctx.initialize(name);
}

EncodingFact read_creation_database_encoding(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.database_encoding();
}

bool creation_has_physical_primary(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.has_physical_primary();
}

TableOptionFacts begin_creation_options(CreateTableCompileAdapter &ctx, uint16_t charset, uint16_t collation,
    const CreationKeyLayout &layout) noexcept
{
  return ctx.begin_options(charset, collation, layout);
}

int32_t apply_creation_scalar_option(CreateTableCompileAdapter &ctx, const BoundScalarOption &bound) noexcept
{
  return ctx.scalar_option(bound);
}

int32_t apply_creation_json_storage(CreateTableCompileAdapter &ctx, const BoundJsonStorage &bound) noexcept
{
  return ctx.json_storage(bound);
}

CreationStorageFacts read_creation_storage_options(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.storage_facts();
}

int32_t apply_creation_storage_options(CreateTableCompileAdapter &ctx, const CreationStorageOptions &options) noexcept
{
  return ctx.apply_storage(options);
}

CreationStoredColumn creation_storage_column(const CreateTableCompileAdapter &ctx, size_t slot) noexcept
{
  return ctx.storage_column(slot);
}

ColumnBindingFacts read_creation_column_facts(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.column_facts();
}

CreationColumnNameLimits creation_column_name_limits() noexcept
{
  return {OB_USER_ROW_MAX_COLUMNS_COUNT, OB_MAX_COLUMN_NAME_LENGTH};
}

size_t creation_column_name_chars(rust::Slice<const uint8_t> name) noexcept
{
  const ObString text = syntax_text(name);
  return ObCharset::strlen_char(CS_TYPE_UTF8MB4_GENERAL_CI, text.ptr(), text.length());
}

uint64_t creation_column_name_hash(rust::Slice<const uint8_t> name) noexcept
{
  return ObColumnNameHashWrapper(syntax_text(name)).hash();
}

bool creation_column_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept
{
  return ObCharset::case_insensitive_equal(syntax_text(left), syntax_text(right));
}

int32_t apply_creation_elements(CreateTableCompileAdapter &ctx, const CreationElementPlan &plan, const TableElementOrder &order,
    bool heap_organized, uint16_t charset, uint16_t collation, rust::Vec<size_t> &indexes) noexcept
{
  return ctx.elements(plan, order, heap_organized, charset, collation, indexes);
}

int32_t bind_creation_query(CreateTableCompileAdapter &ctx, const peg::Node &query, bool specified_columns) noexcept
{
  return ctx.query(query, specified_columns);
}

int32_t apply_creation_partition_layout(CreateTableCompileAdapter &ctx, const BoundPartition &partition) noexcept
{
  return ctx.apply_partition_layout(partition);
}

size_t creation_primary_partition_key_count(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.primary_partition_key_count();
}

CreationGeneratedPartitionKey read_creation_generated_partition_key(const CreateTableCompileAdapter &ctx, size_t slot) noexcept
{
  return ctx.read_generated_partition_key(slot);
}

int32_t rebind_creation_generated_partition_key(CreateTableCompileAdapter &ctx, uint64_t column_id) noexcept
{
  return ctx.rebind_generated_partition_key(column_id);
}

int32_t check_creation_partition_coverage(CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.check_partition_coverage();
}

int32_t complete_creation_schema(CreateTableCompileAdapter &ctx, bool if_not_exists, bool add_tablet_sequence) noexcept
{
  return ctx.complete(if_not_exists, add_tablet_sequence);
}

size_t begin_creation_indexes(CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.begin_indexes();
}

int32_t apply_creation_index(CreateTableCompileAdapter &ctx, const CreationIndex &index) noexcept
{
  return ctx.apply_index(index);
}

int32_t finish_creation_indexes(CreateTableCompileAdapter &ctx, bool validate) noexcept
{
  return ctx.finish_indexes(validate);
}

int32_t apply_creation_foreign_key(CreateTableCompileAdapter &ctx, const BoundForeignKey &key) noexcept
{
  return ctx.apply_foreign_key(key);
}

rust::Vec<ExistingCheckName> existing_creation_checks(const CreateTableCompileAdapter &ctx) noexcept
{
  const auto &constraints = ctx.statement.get_create_table_arg().constraint_list_;
  rust::Vec<ExistingCheckName> names;
  names.reserve(constraints.count());
  for (int64_t i = 0; i < constraints.count(); ++i) {
    ExistingCheckName entry{};
    const auto text = sql_bytes(constraints.at(i).get_constraint_name_str());
    entry.text.reserve(text.size());
    for (const auto byte : text) {
      entry.text.push_back(byte);
    }
    names.push_back(std::move(entry));
  }
  return names;
}

DefinitionName generate_creation_check_name(const CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.new_check_name();
}

int32_t apply_creation_check(CreateTableCompileAdapter &ctx, const peg::Node &expression,
    rust::Slice<const uint8_t> name, bool generated, bool enforced) noexcept
{
  return ctx.apply_check(expression, syntax_text(name), generated, enforced);
}

int32_t retain_creation_partitions(CreateTableCompileAdapter &ctx) noexcept
{
  return ctx.retain_partitions();
}

int32_t apply_creation_parallel_hint(CreateTableCompileAdapter &ctx, DdlParallelHint hint) noexcept
{
  return ctx.parallel_hint(hint);
}
} // namespace command

static int report_creation_column_name_error(command::CreationColumnNameStatus status, const ObString &name)
{
  using Status = command::CreationColumnNameStatus;
  switch (status) {
    case Status::Valid:
      return OB_SUCCESS;
    case Status::TooMany:
      return OB_ERR_TOO_MANY_COLUMNS;
    case Status::Invalid:
      LOG_USER_ERROR(OB_WRONG_COLUMN_NAME, name.length(), name.ptr());
      return OB_WRONG_COLUMN_NAME;
    case Status::InvalidByte:
      return OB_WRONG_COLUMN_NAME;
    case Status::TooLong:
      LOG_USER_ERROR(OB_ERR_TOO_LONG_IDENT, name.length(), name.ptr());
      return OB_ERR_TOO_LONG_IDENT;
    case Status::Duplicate:
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, name.length(), name.ptr());
      return OB_ERR_COLUMN_DUPLICATE;
  }
  return OB_ERR_UNEXPECTED;
}

int ObCreateTableResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  if (node.kind() != peg::NodeKind::CreateTable) {
    ret = OB_INVALID_ARGUMENT;
  } else if (session_info_ == nullptr || allocator_ == nullptr) {
    ret = OB_NOT_INIT;
  } else {
    auto *statement = create_stmt<CreateTableCommandStmt>();
    if (OB_ISNULL(statement)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      statement->set_allocator(*allocator_);
      command::CreateTableCompileAdapter compiler(*this, *statement);
      auto request = command::bind_table_creation(node, compiler, table_option_compressors());
      current_foreign_key_name_set_.reset();
      using Status = command::TableCreationStatus;
      switch (request->creation_status()) {
        case Status::Bound:
          statement->set_creation_request(std::move(request));
          break;
        case Status::InvalidPartition:
          ret = OB_INVALID_ARGUMENT;
          break;
        case Status::InvalidIndexSource:
          ret = OB_ERR_UNEXPECTED;
          break;
        case Status::TooManyIndexColumns:
          ret = OB_ERR_TOO_MANY_ROWKEY_COLUMNS;
          LOG_USER_ERROR(OB_ERR_TOO_MANY_ROWKEY_COLUMNS, OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
          break;
        case Status::MultipleVectorColumns:
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "multi vector index column is");
          break;
        case Status::CompilerError:
          ret = request->creation_compiler_code();
          break;
        case Status::ColumnName:
          ret = report_creation_column_name_error(request->creation_column_name_status(),
              syntax_text(request->creation_diagnostic_name()));
          break;
        case Status::TemporaryPartitioned:
          ret = OB_ERR_TEMPORARY_TABLE_WITH_PARTITION;
          break;
        case Status::Temporary:
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "MySQL compatible temporary table");
          break;
        case Status::ProtectedDatabase:
          ret = OB_OP_NOT_ALLOW;
          break;
        case Status::UnknownCharset: {
          ret = OB_ERR_UNKNOWN_CHARSET;
          const ObString name(syntax_text(request->creation_diagnostic_name()));
          LOG_USER_ERROR(OB_ERR_UNKNOWN_CHARSET, name.length(), name.ptr());
          break;
        }
        case Status::UnknownCollation: {
          ret = OB_ERR_UNKNOWN_COLLATION;
          const ObString name(syntax_text(request->creation_diagnostic_name()));
          LOG_USER_ERROR(OB_ERR_UNKNOWN_COLLATION, name.length(), name.ptr());
          break;
        }
        case Status::CollationMismatch:
          ret = OB_ERR_COLLATION_MISMATCH;
          break;
        case Status::EmptyCheckName:
          ret = OB_ERR_ZERO_LENGTH_IDENTIFIER;
          break;
        case Status::LongCheckName:
          ret = OB_ERR_TOO_LONG_IDENT;
          break;
        case Status::DuplicateCheckName: {
          ret = OB_ERR_CONSTRAINT_NAME_DUPLICATE;
          const ObString name(syntax_text(request->creation_diagnostic_name()));
          LOG_USER_ERROR(OB_ERR_CONSTRAINT_NAME_DUPLICATE, name.length(), name.ptr());
          break;
        }
        case Status::MissingColumns:
          ret = OB_INVALID_ARGUMENT;
          break;
        default:
          ret = OB_ERR_UNEXPECTED;
          break;
      }
    }
  }
  return ret;
}

// Generate array of primary key column names
// Generate an array composed of the indices of uk in index_arg_list
// Check if the primary key and unique index are built on exactly the same (including order) columns or column families
// Check if the unique index and unique index are built on exactly the same (including order) columns or column families

int ObCreateTableResolver::apply_primary_key_options(const command::CreationPrimaryKey &key)
{
  auto *create_table_stmt = static_cast<ObCreateTableStmt *>(stmt_);
  create_table_stmt->set_index_using_type(key.hash
      ? share::schema::USING_HASH : share::schema::USING_BTREE);
  return key.has_comment ? create_table_stmt->get_create_table_arg().schema_.set_pk_comment(
      syntax_text(key.comment)) : OB_SUCCESS;
}

int ObCreateTableResolver::apply_table_primary_key(const command::CreationPrimaryKey &key,
                                                    ObArray<ObColumnResolveStat> &stats)
{
  int ret = OB_SUCCESS;
  int64_t pk_data_length = 0;
  for (const auto &column : key.columns) {
    if (OB_FAIL(ret)) {
      break;
    }
    OZ(add_primary_key_part(syntax_text(column.text), stats, pk_data_length));
  }
  OZ(apply_primary_key_options(key));
  return ret;
}

int ObCreateTableResolver::get_resolve_stats_from_table_schema(
    const ObTableSchema &table_schema,
    ObArray<ObColumnResolveStat> &stats)
{
  int ret = OB_SUCCESS;
  ObColumnResolveStat stat;
  ObTableSchema::const_column_iterator it_begin = table_schema.column_begin();
  ObTableSchema::const_column_iterator it_end = table_schema.column_end();
  for(; OB_SUCC(ret) && it_begin != it_end; it_begin++) {
    if (OB_ISNULL(it_begin)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(*it_begin)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const ObColumnSchemaV2 &column_schema = **it_begin;
      stat.reset();
      stat.column_id_ = column_schema.get_column_id();
      if (OB_FAIL(stats.push_back(stat))) {
      }
    }
  }
  return ret;
}

static int apply_implicit_timestamp_default(const ObSQLSessionInfo &session,
    const ObColumnResolveStat &stat, bool first, ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  bool explicit_defaults = false;
  if (OB_FAIL(session.get_explicit_defaults_for_timestamp(explicit_defaults))) {
  } else {
    auto &value = column.get_cur_default_value();
    const command::TimestampDefaultFacts facts{explicit_defaults, column.is_generated_column(), first,
        stat.is_set_null_, stat.is_set_default_value_, value.is_null(),
        column.is_on_update_current_timestamp(), is_no_zero_date(session.get_sql_mode())};
    using Default = command::ImplicitTimestampDefault;
    switch (command::implicit_timestamp_default(facts)) {
      case Default::Keep:
        break;
      case Default::Required:
        column.set_nullable(false);
        break;
      case Default::Nullable:
        column.set_nullable(true);
        break;
      case Default::CurrentTimestamp:
        column.set_nullable(false);
        value.set_ext(ObActionFlag::OP_DEFAULT_NOW_FLAG);
        column.set_on_update_current_timestamp(true);
        break;
      case Default::Zero:
        column.set_nullable(false);
        value.set_timestamp(ObTimeConverter::ZERO_DATETIME);
        break;
      case Default::Null:
        column.set_nullable(true);
        value.set_null();
        break;
      case Default::InvalidDefault: {
        ret = OB_INVALID_DEFAULT;
        const ObString name = column.get_column_name_str();
        LOG_USER_ERROR(OB_INVALID_DEFAULT, name.length(), name.ptr());
        break;
      }
    }
  }
  return ret;
}

namespace command
{
struct CreateTableElementWriter
{
  ObCreateTableResolver &resolver;
  const CreationElementPlan &plan;
  ObTableSchema &schema;
  ObSEArray<ObString, 4> generated_exprs;
  ObArray<ObColumnResolveStat> stats;
  ObColumnResolveStat current_stat;
  ObSEArray<ObColumnSchemaV2, SEARRAY_INIT_NUM> columns;

  CreateTableElementWriter(ObCreateTableResolver &resolver, const CreationElementPlan &plan, ObTableSchema &schema)
      : resolver(resolver), plan(plan), schema(schema) {}

  int declare_columns()
  {
    int ret = OB_SUCCESS;
    if (plan.query_columns) {
      OZ(resolver.get_resolve_stats_from_table_schema(schema, stats));
    }
    // Declare names before resolving any generated expression.
    for (const auto &definition : plan.columns) {
      if (OB_FAIL(ret)) {
        break;
      }
      ObColumnSchemaV2 column;
      column.set_column_id(resolver.gen_column_id());
      OZ(resolver.apply_column_name(column, definition.name));
      OZ(columns.push_back(column));
    }
    return ret;
  }

  CreationColumnFacts prepare_column(size_t slot)
  {
    int ret = OB_SUCCESS;
    CreationColumnFacts facts{};
    CK(slot < plan.columns.size());
    if (OB_SUCC(ret)) {
      auto &column = columns.at(slot);
      current_stat.reset();
      OZ(resolver.apply_column_definition(column, plan.columns[slot], plan.column_session_status, current_stat));
      OZ(resolver.check_default_value(column.get_cur_default_value(),
          resolver.session_info_->get_tz_info_wrap(), nullptr, *resolver.allocator_, schema, columns,
          column, generated_exprs, resolver.session_info_->get_sql_mode(), resolver.session_info_,
          resolver.schema_checker_, resolver.params_.srs_provider_, resolver.params_.lob_read_service_, false));
    }
    if (OB_SUCC(ret)) {
      const auto &column = columns.at(slot);
      const auto type = column.get_data_type();
      OZ(read_creation_column_width(column, facts.width));
      facts.id = column.get_column_id();
      facts.string_key = facts.width.varchar && !column.is_string_lob();
      facts.inline_primary = current_stat.is_primary_key_;
      facts.explicit_null = current_stat.is_set_null_;
      facts.unique = current_stat.is_unique_key_;
      facts.auto_increment = current_stat.is_autoincrement_;
      facts.timestamp = ObTimestampType == type;
      facts.visible = !column.is_invisible_column();
    }
    facts.code = ret;
    return facts;
  }

  int preserve_generated_default(size_t slot)
  {
    auto &column = columns.at(slot);
    return column.is_generated_column() ? column.set_orig_default_value(column.get_cur_default_value()) : OB_SUCCESS;
  }

  CreationKeyLength column_key_length(size_t slot) const
  {
    CreationKeyLength length{};
    length.code = columns.at(slot).get_byte_length(length.bytes, false);
    return length;
  }

  int apply_column_key(size_t slot, CreationColumnKey key)
  {
    int ret = OB_SUCCESS;
    auto &column = columns.at(slot);
    current_stat.column_id_ = column.get_column_id();
    switch (key) {
      case CreationColumnKey::None:
        column.set_rowkey_position(0);
        break;
      case CreationColumnKey::Primary:
        OZ(resolver.primary_keys_.push_back(column.get_column_id()));
        OX(column.set_rowkey_position(resolver.get_primary_key_size()));
        break;
      case CreationColumnKey::HeapPrimary:
        column.add_column_flag(HEAP_TABLE_PRIMARY_KEY_FLAG);
        column.set_rowkey_position(0);
        break;
    }
    OZ(resolver.cols_with_nullable_specified_.push_back(column.get_column_name_str()));
    return ret;
  }

  int publish_column(size_t slot, CreationTimestampPosition timestamp)
  {
    int ret = OB_SUCCESS;
    auto &column = columns.at(slot);
    if (timestamp != CreationTimestampPosition::None) {
      OZ(apply_implicit_timestamp_default(*resolver.session_info_, current_stat,
          timestamp == CreationTimestampPosition::First, column));
    }
    OZ(schema.add_column(column));
    ObColumnSchemaV2 *stored = nullptr;
    if (OB_SUCC(ret) && OB_ISNULL(stored = schema.get_column_schema(column.get_column_id()))) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("get column schema failed", K(column));
    }
    if (OB_SUCC(ret)) {
      OZ(resolver.column_name_set_.set_refactored(ObColumnNameHashWrapper(stored->get_column_name_str())));
      OZ(stats.push_back(current_stat));
    }
    return ret;
  }

  int publish_hidden_columns()
  {
    int ret = OB_SUCCESS;
    for (int64_t i = static_cast<int64_t>(plan.columns.size()); OB_SUCC(ret) && i < columns.count(); ++i) {
      const auto &column = columns.at(i);
      OZ(schema.add_column(column));
      OZ(resolver.column_name_set_.set_refactored(ObColumnNameHashWrapper(column.get_column_name_str())));
    }
    return ret;
  }

  CreationUserColumn user_column() const
  {
    int ret = OB_SUCCESS;
    bool present = false;
    for (int64_t i = 0; OB_SUCC(ret) && !present && i < schema.get_column_count(); ++i) {
      const auto *column = schema.get_column_schema_by_idx(i);
      CK(OB_NOT_NULL(column));
      if (OB_SUCC(ret)) {
        present = !column->is_hidden();
      }
    }
    return {ret, present};
  }

  int apply_table_primary(size_t slot, bool heap)
  {
    if (slot >= plan.primary_keys.size()) {
      return OB_ERR_UNEXPECTED;
    }
    return heap ? resolver.apply_heap_primary_key(plan.primary_keys[slot], stats)
                : resolver.apply_table_primary_key(plan.primary_keys[slot], stats);
  }

  void finalize_columns(bool has_auto_increment, uint64_t auto_increment)
  {
    schema.set_max_used_column_id(resolver.cur_column_id_);
    if (has_auto_increment) {
      schema.set_autoinc_column_id(auto_increment);
    }
  }

  int report(const CreationElementResult &result) const
  {
    using Status = CreationElementStatus;
    switch (result.status) {
      case Status::Applied:
        return OB_SUCCESS;
      case Status::Service:
        return result.code;
      case Status::ColumnLength:
        LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, columns.at(result.slot).get_column_name(),
            static_cast<int32_t>(result.max_length));
        return OB_ERR_TOO_LONG_COLUMN_LENGTH;
      case Status::RowSize:
        return OB_ERR_TOO_BIG_ROWSIZE;
      case Status::DuplicatePrimary:
        SQL_RESV_LOG_RET(WARN, OB_ERR_PRIMARY_KEY_DUPLICATE, "multiple primary key defined");
        return OB_ERR_PRIMARY_KEY_DUPLICATE;
      case Status::MultipleInlinePrimary:
        SQL_RESV_LOG_RET(WARN, OB_ERR_MULTIPLE_PRI_KEY, "Multiple primary key defined");
        return OB_ERR_MULTIPLE_PRI_KEY;
      case Status::PrimaryNullable:
        return OB_ERR_PRIMARY_CANT_HAVE_NULL;
      case Status::KeyLength:
        LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_VARCHAR_LENGTH_KEY);
        return OB_ERR_TOO_LONG_KEY_LENGTH;
      case Status::InvalidKeyColumn: {
        const ObString name = columns.at(result.slot).get_column_name_str();
        LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, name.length(), name.ptr());
        return OB_ERR_WRONG_KEY_COLUMN;
      }
      case Status::TooManyKeys:
        LOG_USER_ERROR(OB_ERR_TOO_MANY_KEYS, OB_MAX_INDEX_PER_TABLE);
        return OB_ERR_TOO_MANY_KEYS;
      case Status::DuplicateAutoIncrement:
        LOG_USER_ERROR(OB_ERR_WRONG_AUTO_KEY);
        SQL_RESV_LOG_RET(WARN, OB_ERR_WRONG_AUTO_KEY, "only one auto-increment column permitted");
        return OB_ERR_WRONG_AUTO_KEY;
      case Status::InvisibleColumns:
        SQL_RESV_LOG_RET(WARN, OB_ERR_ONLY_HAVE_INVISIBLE_COL_IN_TABLE,
            "table must have at least one column that is not invisible");
        return OB_ERR_ONLY_HAVE_INVISIBLE_COL_IN_TABLE;
      case Status::NoUserColumns:
        SQL_RESV_LOG_RET(WARN, OB_ERR_AT_LEAST_ONE_COLUMN_NOT_VIRTUAL,
            "table must have at least one column that is not hidden");
        return OB_ERR_AT_LEAST_ONE_COLUMN_NOT_VIRTUAL;
      case Status::InvalidElement:
        SQL_RESV_LOG_RET(WARN, OB_ERR_UNEXPECTED, "unexpected table element");
        return OB_ERR_UNEXPECTED;
    }
    return OB_ERR_UNEXPECTED;
  }
};

CreationColumnFacts prepare_creation_column(CreateTableElementWriter &writer, size_t slot) noexcept
{
  return writer.prepare_column(slot);
}

int32_t preserve_creation_generated_default(CreateTableElementWriter &writer, size_t slot) noexcept
{
  return writer.preserve_generated_default(slot);
}

CreationKeyLength creation_column_key_length(const CreateTableElementWriter &writer, size_t slot) noexcept
{
  return writer.column_key_length(slot);
}

int32_t apply_creation_column_key(CreateTableElementWriter &writer, size_t slot, CreationColumnKey key) noexcept
{
  return writer.apply_column_key(slot, key);
}

int32_t publish_creation_column(CreateTableElementWriter &writer, size_t slot, CreationTimestampPosition timestamp) noexcept
{
  return writer.publish_column(slot, timestamp);
}

int32_t publish_creation_hidden_columns(CreateTableElementWriter &writer) noexcept
{
  return writer.publish_hidden_columns();
}

CreationUserColumn creation_user_column(const CreateTableElementWriter &writer) noexcept
{
  return writer.user_column();
}

int32_t apply_creation_table_primary(CreateTableElementWriter &writer, size_t slot, bool heap) noexcept
{
  return writer.apply_table_primary(slot, heap);
}

void finalize_creation_column_ids(CreateTableElementWriter &writer, bool has_auto_increment, uint64_t auto_increment) noexcept
{
  writer.finalize_columns(has_auto_increment, auto_increment);
}
} // namespace command

int ObCreateTableResolver::apply_table_element_plan(
    const command::CreationElementPlan &plan, const command::TableElementOrder &order, rust::Vec<size_t> &indexes)
{
  int ret = OB_SUCCESS;
  if (plan.has_declarations) {
    if (OB_ISNULL(stmt_) || OB_ISNULL(session_info_)) {
      ret = OB_NOT_INIT;
    } else {
      auto &schema = static_cast<ObCreateTableStmt *>(stmt_)->get_create_table_arg().schema_;
      command::CreateTableElementWriter writer(*this, plan, schema);
      const command::CreationElementLimits limits{OB_MAX_INDEX_PER_TABLE, command::creation_storage_limits()};
      OZ(writer.declare_columns());
      if (OB_SUCC(ret)) {
        const auto result = command::apply_creation_element_order(writer, order,
            is_organization_set_to_heap(), plan.query_columns, get_primary_key_size() > 0, limits, indexes);
        ret = writer.report(result);
      }
    }
  }
  return ret;
}

static const ObString &creation_projection_name(const SelectItem &item)
{
  return item.alias_name_.empty() ? item.expr_name_ : item.alias_name_;
}

static int validate_creation_projection_names(const ObIArray<SelectItem> &items)
{
  int ret = OB_SUCCESS;
  ObSEArray<command::CreationProjectionName, 16> names;
  for (int64_t i = 0; OB_SUCC(ret) && i < items.count(); ++i) {
    OZ(names.push_back({sql_bytes(creation_projection_name(items.at(i)))}));
  }
  if (OB_SUCC(ret)) {
    const auto check = command::validate_creation_projection_names(
        {names.get_data(), static_cast<size_t>(names.count())}, OB_MAX_COLUMN_NAME_LENGTH);
    if (check.status != command::CreationColumnNameStatus::Valid) {
      ret = report_creation_column_name_error(check.status, creation_projection_name(items.at(check.index)));
    }
  }
  return ret;
}

namespace command
{
struct CreateTableProjectionWriter
{
  ObCreateTableResolver &resolver_;
  ObSelectStmt &query_;
  ObTableSchema &table_;
  ObColumnSchemaV2 column_;
  ObColumnSchemaV2 replacement_;
  const ObTableSchema *base_schema_ = nullptr;
  const SelectItem *item_ = nullptr;
  const TableItem *source_ = nullptr;
  const ObColumnSchemaV2 *source_column_ = nullptr;
  ObColumnSchemaV2 *existing_ = nullptr;

  CreateTableProjectionWriter(ObCreateTableResolver &resolver, ObSelectStmt &query, ObTableSchema &table)
      : resolver_(resolver), query_(query), table_(table)
  {
  }

  ProjectionFact read(size_t slot)
  {
    ProjectionFact fact{};
    item_ = &query_.get_select_items().at(slot);
    const ObRawExpr *expr = item_->expr_;
    source_ = nullptr;
    source_column_ = nullptr;
    if (OB_ISNULL(expr)) {
      fact.code = OB_ERR_UNEXPECTED;
    } else {
      column_.reset();
      fact.code = column_.set_column_name(creation_projection_name(*item_));
      if (expr->is_column_ref_expr()) {
        const auto *ref = static_cast<const ObColumnRefRawExpr *>(expr);
        source_ = query_.get_table_item_by_id(ref->get_table_id());
      }
      fact.source = source_ == nullptr ? ProjectionSource::None
          : source_->is_basic_table() ? ProjectionSource::BaseTable : ProjectionSource::OtherTable;
      fact.static_scalar = expr->get_expr_class() == ObRawExpr::EXPR_CONST
          || (expr->get_expr_class() == ObRawExpr::EXPR_OPERATOR && expr->is_static_const_expr());
      fact.null_type = expr->get_result_type().is_null();
      const ObObjType type = expr->get_result_type().get_obj_meta().get_type();
      fact.zero_eligible = !fact.null_type && (ob_is_numeric_type(type) || ob_is_string_tc(type) || ob_is_time_tc(type));
      fact.restore_sequence = ObResolverUtils::is_restore_user(*resolver_.session_info_)
          && ObCharset::case_insensitive_equal(column_.get_column_name_str(), OB_HIDDEN_PK_INCREMENT_COLUMN_NAME);
      fact.accuracy = {ob_is_number_or_decimal_int_tc(type), expr->get_accuracy().get_precision(),
          expr->get_accuracy().get_scale()};
      if (expr->is_win_func_expr()) {
        switch (static_cast<const ObWinFunRawExpr *>(expr)->get_func_type()) {
          case T_WIN_FUN_RANK:
          case T_WIN_FUN_DENSE_RANK:
          case T_WIN_FUN_ROW_NUMBER:
            fact.window = ProjectionWindow::Rank;
            break;
          case T_WIN_FUN_CUME_DIST:
          case T_WIN_FUN_PERCENT_RANK:
            fact.window = ProjectionWindow::Distribution;
            break;
          default:
            break;
        }
      }
    }
    return fact;
  }

  ProjectionSourceDefault read_source_default()
  {
    int ret = OB_SUCCESS;
    if (base_schema_ == nullptr) {
      OZ(resolver_.schema_checker_->get_table_schema(source_->ref_id_, base_schema_));
    }
    if (OB_SUCC(ret) && OB_ISNULL(base_schema_)) {
      ret = OB_ERR_UNEXPECTED;
    }
    if (OB_SUCC(ret)) {
      source_column_ = base_schema_->get_column_schema(item_->expr_name_);
    }
    return {ret, source_column_ != nullptr,
        source_column_ != nullptr && source_column_->is_generated_column(),
        source_column_ != nullptr && !source_column_->get_cur_default_value().is_null()};
  }

  int apply_default(ObColumnSchemaV2 &column, ProjectionDefault value) const
  {
    ObObj zero;
    switch (value) {
      case ProjectionDefault::Source:
        column.set_cur_default_value(source_column_->get_cur_default_value(),
            source_column_->is_default_expr_v2_column());
        break;
      case ProjectionDefault::SignedZero:
        zero.set_int(0);
        return column.set_cur_default_value(zero, false);
      case ProjectionDefault::UnsignedZero:
        zero.set_uint64(0);
        column.set_cur_default_value(zero, false);
        break;
      case ProjectionDefault::DoubleZero:
        zero.set_double(0);
        column.set_cur_default_value(zero, false);
        break;
      case ProjectionDefault::Preserve:
        break;
    }
    return OB_SUCCESS;
  }

  int apply_type(bool null_as_binary, const ProjectionAccuracy &accuracy)
  {
    int ret = OB_SUCCESS;
    const ObRawExpr &expr = *item_->expr_;
    if (null_as_binary) {
      ObObjMeta meta;
      meta.set_binary();
      column_.set_meta_type(meta);
      column_.set_accuracy(ObAccuracy(0));
    } else {
      column_.set_meta_type(expr.get_result_type().get_obj_meta());
      column_.set_charset_type(table_.get_charset_type());
      column_.set_collation_type(expr.get_collation_type());
      column_.set_accuracy(expr.get_accuracy());
      column_.set_zero_fill(expr.get_result_flag() & ZEROFILL_FLAG);
      if (accuracy.decimal) {
        column_.set_data_scale(accuracy.scale);
        column_.set_data_precision(accuracy.precision);
      }
      if (column_.is_enum_or_set() || column_.is_collection()) {
        OZ(resolver_.fill_column_with_subschema(expr, *resolver_.session_info_, column_));
      }
      if (OB_SUCC(ret) && ob_is_geometry(expr.get_result_type().get_type())) {
        column_.set_geo_type(static_cast<uint64_t>(expr.get_geo_expr_result_type()));
      }
    }
    return ret;
  }

  ProjectionTarget read_target()
  {
    int ret = OB_SUCCESS;
    bool explicit_nullability = false;
    column_.set_column_id(resolver_.gen_column_id());
    existing_ = table_.get_column_schema(column_.get_column_name());
    if (existing_ != nullptr) {
      explicit_nullability = ObOptimizerUtil::find_item(
          resolver_.cols_with_nullable_specified_, existing_->get_column_name_str());
      replacement_.reset();
      OZ(replacement_.assign(*existing_));
      if (OB_SUCC(ret)) {
        replacement_.set_column_id(resolver_.gen_column_id());
        replacement_.set_prev_column_id(UINT64_MAX);
        replacement_.set_next_column_id(UINT64_MAX);
      }
    }
    const ObObjMeta &meta = column_.get_meta_type();
    return {ret, existing_ != nullptr, static_cast<size_t>(table_.get_column_count()), explicit_nullability,
        column_.is_string_type() || column_.is_json() || column_.is_geometry(),
        meta.is_lob() || meta.is_json() || meta.is_geometry(),
        column_.is_geometry() && item_->expr_->get_expr_type() == T_REF_COLUMN,
        column_.get_data_type() == ObHexStringType};
  }

  ProjectionNullability read_nullability(bool top_scope) const
  {
    int ret = OB_SUCCESS;
    bool not_null = false;
    ObNotNullContext ctx(nullptr, nullptr, &query_);
    OZ(ctx.generate_stmt_context(top_scope ? NULLABLE_SCOPE::NS_TOP : NULLABLE_SCOPE::NS_FROM));
    OZ(ObTransformUtils::is_expr_not_null(ctx, item_->expr_, not_null, nullptr));
    return {ret, not_null};
  }

  int publish(const ProjectionEdit &edit)
  {
    int ret = OB_SUCCESS;
    ObColumnSchemaV2 &target = edit.placement == ProjectionPlacement::Append ? column_
        : edit.placement == ProjectionPlacement::KeepPosition ? *existing_ : replacement_;
    if (edit.set_nullability) {
      OZ(apply_default(target, edit.default_value));
      target.set_nullable(edit.nullable);
    }
    if (edit.storage == ProjectionStorage::CopySrs) {
      target.set_srs_id(static_cast<const ObColumnRefRawExpr *>(item_->expr_)->get_srs_id());
    } else if (edit.storage == ProjectionStorage::HexAsVarchar) {
      target.set_data_type(ObVarcharType);
    }
    if (edit.width == ProjectionWidth::Text) {
      OZ(resolver_.check_text_column_length_and_promote(target, OB_INVALID_ID, true));
    } else if (edit.width == ProjectionWidth::String) {
      OZ(resolver_.check_string_column_length(target, resolver_.params_.is_prepare_stage_));
    }
    if (edit.placement == ProjectionPlacement::MoveToEnd) {
      OZ(table_.delete_column(existing_->get_column_name_str()));
      OZ(table_.add_column(target));
    } else if (edit.placement == ProjectionPlacement::Append) {
      OZ(table_.add_column(target));
      ObColumnNameHashWrapper name(target.get_column_name_str());
      OZ(resolver_.column_name_set_.set_refactored(name));
    }
    return ret;
  }
};

ProjectionFact read_projection(CreateTableProjectionWriter &writer, size_t slot) noexcept
{
  return writer.read(slot);
}

ProjectionSourceDefault read_projection_source_default(CreateTableProjectionWriter &writer) noexcept
{
  return writer.read_source_default();
}

int32_t apply_projection_default(CreateTableProjectionWriter &writer, ProjectionDefault value) noexcept
{
  return writer.apply_default(writer.column_, value);
}

int32_t apply_projection_type(CreateTableProjectionWriter &writer, bool null_as_binary,
    const ProjectionAccuracy &accuracy) noexcept
{
  return writer.apply_type(null_as_binary, accuracy);
}

ProjectionTarget read_projection_target(CreateTableProjectionWriter &writer) noexcept
{
  return writer.read_target();
}

ProjectionNullability read_projection_nullability(const CreateTableProjectionWriter &writer, bool top_scope) noexcept
{
  return writer.read_nullability(top_scope);
}

int32_t publish_projection(CreateTableProjectionWriter &writer, const ProjectionEdit &edit) noexcept
{
  return writer.publish(edit);
}
} // namespace command

int ObCreateTableResolver::bind_ctas_query(const peg::Node &query, bool specified_columns)
{
  int ret = OB_SUCCESS;
  ObSelectResolver select_resolver(params_);
  select_resolver.params_.is_from_create_table_ = true;
  select_resolver.params_.is_specified_col_name_ = specified_columns;
  select_resolver.set_parent_namespace_resolver(nullptr);
  if (OB_NOT_NULL(params_.query_ctx_) && params_.query_ctx_->question_marks_count_ != 0
      && !params_.is_prepare_protocol_) {
    ret = OB_ERR_PARSER_SYNTAX;
  } else if (OB_ISNULL(session_info_) || OB_ISNULL(allocator_) || OB_ISNULL(params_.param_list_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "ObCreateTableResolver is not init", K(params_.param_list_), K(allocator_),
        K(session_info_), K(ret));
  } else if (OB_FAIL(set_table_name(table_name_))) {
  } else if (OB_FAIL(select_resolver.resolve(query))) {
  } else {
    ObSelectStmt *select_stmt = select_resolver.get_select_stmt();
    if (OB_ISNULL(select_stmt)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("invalid select stmt", K(select_stmt));
    } else if (OB_FAIL(params_.query_ctx_->query_hint_.init_query_hint(allocator_, session_info_, select_stmt))) {
    } else {
      auto *create_stmt = static_cast<ObCreateTableStmt *>(stmt_);
      const auto &items = select_stmt->get_select_items();
      create_stmt->set_sub_select(select_stmt);
      if (OB_FAIL(validate_creation_projection_names(items))) {
      } else {
        command::CreateTableProjectionWriter writer(*this, *select_stmt, create_stmt->get_create_table_arg().schema_);
        ret = command::apply_creation_projections(writer, items.count());
      }
    }
  }
  return ret;
}

int ObCreateTableResolver::add_sort_column(const ObColumnSortItem &sort_column)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt_) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "variables are not inited", K(ret), KP(stmt_));
  } else {
    ObColumnSchemaV2 *column_schema = NULL;
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    ObTableSchema &tbl_schema = create_table_stmt->get_create_table_arg().schema_;
    share::schema::ObColumnNameWrapper column_key(sort_column.column_name_, sort_column.prefix_len_);
    bool check_prefix_len = false;
    if (NULL == (column_schema = tbl_schema.get_column_schema(sort_column.column_name_))) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR,
          sort_column.column_name_.length(), sort_column.column_name_.ptr(),
          table_name_.length(), table_name_.ptr());
    } else if (is_column_exists(sort_column_array_, column_key, check_prefix_len)) {
      ret = OB_ERR_COLUMN_DUPLICATE;
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, sort_column.column_name_.length(), sort_column.column_name_.ptr());
    } else if (OB_FAIL(check_prefix_key(sort_column.prefix_len_, *column_schema))) {
    } else if (OB_FAIL(sort_column_array_.push_back(column_key))) {
    } else if (OB_FAIL(index_arg_.index_columns_.push_back(sort_column))) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(WARN, "add sort column to index arg failed", K(ret));
    } else {
      // do nothing
    }
  }
  return ret;
}

int ObCreateTableResolver::get_table_schema_for_check(const ObTableSchema *&table_schema)
{
  int ret = OB_SUCCESS;
  ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
  table_schema = &(create_table_stmt->get_create_table_arg().schema_);
  return ret;
}

int ObCreateTableResolver::generate_index_arg(const command::CreationIndex &index,
                                              bool process_heap_table_primary_key)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(stmt_) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "variables are not inited.", K(ret), KP(stmt_));
  } else if (OB_FAIL(set_index_name())) {
  } else if (OB_FAIL(set_index_option_to_arg())) {
  } else if(OB_FAIL(set_storing_column())) {
  } else {
    using Form = command::IndexForm;
    using Status = command::GlobalIndexStatus;
    ObIndexType type = INDEX_TYPE_IS_NOT;
    Form form = Form::Normal;
    global_ = index.global;
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    ObTableSchema &table_schema = create_table_stmt->get_create_table_arg().schema_;
    switch (index_keyname_) {
      case UNIQUE_KEY:
        form = Form::Unique;
        type = process_heap_table_primary_key ? INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
            : (global_ ? INDEX_TYPE_UNIQUE_GLOBAL : INDEX_TYPE_UNIQUE_LOCAL);
        break;
      case NORMAL_KEY:
        type = global_ ? INDEX_TYPE_NORMAL_GLOBAL : INDEX_TYPE_NORMAL_LOCAL;
        break;
      case SPATIAL_KEY:
        form = Form::Spatial;
        type = global_ ? INDEX_TYPE_SPATIAL_GLOBAL : INDEX_TYPE_SPATIAL_LOCAL;
        break;
      case VEC_KEY:
        form = Form::Vector;
        type = INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL;
        break;
      case FTS_KEY:
        form = Form::Fulltext;
        type = INDEX_TYPE_FTS_INDEX_LOCAL;
        break;
      case MULTI_KEY:
        form = Form::Multivalue;
        type = INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL;
        break;
      case MULTI_UNIQUE_KEY:
        form = Form::UniqueMultivalue;
        type = INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL;
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
    if (OB_SUCC(ret) && global_) {
      switch (command::validate_global_index(form, table_schema.is_partitioned_table())) {
        case Status::Allowed:
          break;
        case Status::Fulltext:
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "global fulltext index is");
          break;
        case Status::SpatialOnPartitionedTable:
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "spatial global index");
          break;
        case Status::Multivalue:
        case Status::Vector:
          ret = OB_NOT_SUPPORTED;
          break;
        case Status::InvalidForm:
          ret = OB_ERR_UNEXPECTED;
          break;
      }
    }
    if (OB_SUCC(ret)) {
      index_arg_.index_type_ = type;
      index_arg_.index_option_.index_status_ = INDEX_STATUS_AVAILABLE;
      index_arg_.index_option_.index_attributes_set_ = index_attributes_set_;
      index_arg_.sql_mode_ = session_info_->get_sql_mode();
      index_arg_.is_index_scope_specified_ = index.scope_specified;
    }
    if (OB_FAIL(ret)) {
      // skip
    } else if (INDEX_TYPE_UNIQUE_GLOBAL == type
               || INDEX_TYPE_NORMAL_GLOBAL == type) {
      ObArray<ObColumnSchemaV2 *> gen_columns;
      ObTableSchema &index_schema = index_arg_.index_schema_;
      index_schema.set_table_type(USER_INDEX);
      index_schema.set_index_type(index_arg_.index_type_);
      
      bool check_data_schema = false;
      if (OB_FAIL(share::ObIndexBuilderUtil::adjust_expr_index_args(
              index_arg_, table_schema, *allocator_, gen_columns))) {
      } else if (OB_FAIL(share::ObIndexBuilderUtil::set_index_table_columns(
              index_arg_, table_schema, index_schema, check_data_schema))) {
      }
    }
  }
  return ret;
}

int ObCreateTableResolver::set_index_name()
{
  int ret = OB_SUCCESS;
  ObIndexNameHashWrapper key(index_name_);
  if (OB_ISNULL(allocator_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "allocator is null.", K(ret));
  } else if (OB_FAIL(current_index_name_set_.set_refactored(key))) {
  } else if (OB_FAIL(ob_write_string(*allocator_, index_name_, index_arg_.index_name_))) {
  } else {
    index_arg_.index_schema_.set_name_generated_type(name_generated_type_);
  }

  return ret;
}

int ObCreateTableResolver::set_index_option_to_arg()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "allocator is null.", K(ret));
  } else {
    index_arg_.index_option_.block_size_ = block_size_;
    if (OB_FAIL(ob_write_string(*allocator_, compress_method_,
                                index_arg_.index_option_.compress_method_))) {
    } else if (OB_FAIL(ob_write_string(*allocator_, comment_,
                                       index_arg_.index_option_.comment_))) {
    } else {
      index_arg_.index_option_.parser_name_ = parser_name_;
      index_arg_.index_option_.parser_properties_ = parser_properties_;
      index_arg_.index_option_.row_store_type_  = row_store_type_;
      index_arg_.index_option_.store_format_ = store_format_;
      index_arg_.with_rowid_ = with_rowid_;
    }
  }

  return ret;
}

int ObCreateTableResolver::set_storing_column()
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < store_column_names_.count(); ++i) {
    ret = index_arg_.store_columns_.push_back(store_column_names_.at(i));
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < hidden_store_column_names_.count(); ++i) {
    ret = index_arg_.hidden_store_columns_.push_back(hidden_store_column_names_.at(i));
  }
  return ret;
}

int ObCreateTableResolver::apply_index(const command::CreationIndex &index)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt_) || OB_ISNULL(session_info_) || OB_ISNULL(schema_checker_)){
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "stmt or session_info or schema_checker is null.",
                 K(ret), KP(session_info_), KP(stmt_), K_(schema_checker));
  } else {
    index_arg_.reset();
    ObColumnSortItem sort_item;
    ObString first_column_name;
    ObColumnSchemaV2 *column_schema = NULL;
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    ObTableSchema &tbl_schema = create_table_stmt->get_create_table_arg().schema_;
    int64_t vec_index_col_id = 0;
    bool process_heap_table_primary_key = false;
    if (index.declared) {
      const auto &columns = index.columns;
      int64_t index_data_length = 0;
      INDEX_KEYNAME declared_kind = NORMAL_KEY;
      switch (index.form) {
        case command::IndexForm::Normal: declared_kind = NORMAL_KEY; break;
        case command::IndexForm::Unique: declared_kind = UNIQUE_KEY; break;
        case command::IndexForm::Spatial: declared_kind = SPATIAL_KEY; break;
        case command::IndexForm::Fulltext: declared_kind = FTS_KEY; break;
        case command::IndexForm::Vector: declared_kind = VEC_KEY; break;
        default: ret = OB_ERR_UNEXPECTED; break;
      }
      index_keyname_ = declared_kind;
      bool cnt_func_index_mysql = false;
      bool is_multi_value_index = false;
      const bool is_vec_index = declared_kind == VEC_KEY;
      for (int32_t i = 0; OB_SUCC(ret) && i < columns.size(); ++i) {
        const auto &index_column = columns[i];
        const auto &expression = index_column.expression;
        ObString &column_name = sort_item.column_name_;
        sort_item.is_func_index_ = index_column.functional;
        cnt_func_index_mysql |= sort_item.is_func_index_;
        const ObString spelling = sort_item.is_func_index_
            ? params_.syntax_->source(expression)
            : syntax_text(index_column.name);
        if (OB_FAIL(ob_write_string(*allocator_, spelling, column_name))) {
        } else if (OB_FAIL(ObMulValueIndexBuilderUtil::adjust_index_type(column_name,
                             is_multi_value_index, reinterpret_cast<int *>(&index_keyname_)))) {
        } else if (is_multi_value_index && index_column.explicit_direction) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "ASC/DESC for multivalue index is");
        } else if (index_column.zero_prefix) {
          ret = OB_KEY_PART_0;
          LOG_USER_ERROR(OB_KEY_PART_0, column_name.length(), column_name.ptr());
        } else {
          sort_item.prefix_len_ = index_column.prefix;
        }
        if (OB_SUCC(ret)) {
          if (sort_item.is_func_index_) {
            ObRawExpr *expr = NULL;
            if (is_multi_value_index) {
              ObColumnSchemaV2 *budy_column_schema = NULL;
              bool force_rebuild = true;
              if (OB_FAIL(ObMulValueIndexBuilderUtil::build_and_generate_multivalue_column(
                                                                                *allocator_,
                                                                                sort_item,
                                                                                expression,
                                                                                params_.syntax_->source(),
                                                                                *params_.expr_factory_,
                                                                                *session_info_,
                                                                                tbl_schema,
                                                                                schema_checker_,
                                                                                force_rebuild,
                                                                                column_schema,
                                                                                budy_column_schema))) {
              } else if (OB_ISNULL(column_schema) || OB_ISNULL(budy_column_schema)) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                ObColumnNameHashWrapper column_name_key(column_schema->get_column_name_str());
                if (OB_FAIL(column_name_set_.set_refactored(column_name_key))) {
                } else {
                  ObColumnSortItem budy_sort_item;
                  budy_sort_item.is_func_index_ = true;
                  budy_sort_item.column_name_ = budy_column_schema->get_column_name_str();

                  ObColumnNameHashWrapper budy_column_name_key(budy_column_schema->get_column_name_str());
                  if (OB_FAIL(column_name_set_.set_refactored(budy_column_name_key))) {
                  } else if (OB_FAIL(add_sort_column(budy_sort_item))) {
                  }
                }
              }
            } else if (OB_FAIL(ObRawExprUtils::build_generated_column_expr(NULL,
                                                                    expression,
                                                                    params_.syntax_->source(),
                                                                    *params_.expr_factory_,
                                                                    *session_info_,
                                                                    tbl_schema,
                                                                    expr,
                                                                    schema_checker_,
                                                                    ObResolverUtils::CHECK_FOR_FUNCTION_INDEX))) {
            } else if (!expr->is_column_ref_expr()) {
              //real index expr, so generate hidden generated column in data table schema
              if (ob_is_geometry(expr->get_data_type()) || static_cast<int64_t>(INDEX_KEYNAME::SPATIAL_KEY) == declared_kind) {
                ret = OB_ERR_SPATIAL_FUNCTIONAL_INDEX;
              } else if (ob_is_collection_sql_type(expr->get_data_type()) || static_cast<int64_t>(INDEX_KEYNAME::VEC_KEY) == declared_kind) {
                ret = OB_ERR_FUNCTIONAL_INDEX_ON_FIELD;
              } else if (OB_FAIL(ObIndexBuilderUtil::generate_ordinary_generated_column(*expr,
                                                                                 *session_info_,
                                                                                 tbl_schema,
                                                                                 column_schema,
                                                                                 schema_checker_->get_schema_guard()))) {
              } else {
                ObColumnNameHashWrapper column_name_key(column_schema->get_column_name_str());
                sort_item.column_name_ = column_schema->get_column_name_str();
                sort_item.is_func_index_ = false;
                if (OB_FAIL(column_name_set_.set_refactored(column_name_key))) {
                }
              }
            } else {
              ret = OB_ERR_FUNCTIONAL_INDEX_ON_FIELD;
            }
          } else {
            if (NULL == (column_schema = tbl_schema.get_column_schema(column_name))) {
              ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
              LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, column_name.length(), column_name.ptr());
            }
          }
          if (OB_FAIL(ret)) {
          } else if (is_vec_index) {
            vec_index_col_id = column_schema->get_column_id();
            if (ObVectorIndexUtil::has_multi_index_on_same_column(vec_index_col_ids_, vec_index_col_id)) {
              ret = OB_NOT_SUPPORTED;
              LOG_USER_ERROR(OB_NOT_SUPPORTED, "more than one vector index on same column is");
            } else if (OB_FAIL(set_vec_column_name(column_schema->get_column_name()))) {
            }
          }
          if (OB_SUCC(ret)) {
            if (OB_ISNULL(session_info_)) {
              ret = OB_NOT_INIT;
            }  else if (sort_item.prefix_len_ > column_schema->get_data_length()) {
              ret = OB_WRONG_SUB_KEY;
              SQL_RESV_LOG(WARN, "prefix length is longer than column length", K(sort_item), K(column_schema->get_data_length()), K(ret));
            } else if (ob_is_collection_sql_type(column_schema->get_data_type())
                && static_cast<int64_t>(INDEX_KEYNAME::VEC_KEY) != declared_kind) {
              ret = OB_NOT_SUPPORTED;
              LOG_USER_ERROR(OB_NOT_SUPPORTED, "vector column index but not vector index is");
            } else if (column_schema->is_key_forbid_lob() && static_cast<int64_t>(INDEX_KEYNAME::FTS_KEY) != declared_kind && static_cast<int64_t>(INDEX_KEYNAME::VEC_KEY) != declared_kind) {
              if (column_schema->is_hidden()) {
                //functional index in mysql mode
                ret = OB_ERR_FUNCTIONAL_INDEX_ON_LOB;
              } else if(sort_item.prefix_len_ <= 0) {
                ret = OB_ERR_WRONG_KEY_COLUMN;
                LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, column_name.length(), column_name.ptr());
              }
            } else if (OB_FAIL(resolve_spatial_index_constraint(*column_schema,
                columns.size(), declared_kind, false/*false*/,
                index_column.explicit_direction))) {
            } else if (OB_FAIL(resolve_vec_index_constraint(*column_schema,
                                                            declared_kind,
                                                            index.options.has_vector_parameters))) {
            } else if (OB_FAIL(resolve_fts_index_constraint(*column_schema,
                                                            declared_kind))) {
            } else if (OB_FAIL(resolve_multivalue_index_constraint(*column_schema, index_keyname_))) {
            }

            if (OB_SUCC(ret) && ob_is_string_type(column_schema->get_data_type()) && !column_schema->is_string_lob()) {
              int64_t length = 0;
              if (OB_FAIL(column_schema->get_byte_length(length, false))) {
              } else if (sort_item.prefix_len_ > 0) {
                length = length * sort_item.prefix_len_ / column_schema->get_data_length();
              } else { /*do nothing*/ }

              if (OB_SUCC(ret)) {
                if ((index_data_length += length) > OB_MAX_USER_ROW_KEY_LENGTH
                    && static_cast<int64_t>(INDEX_KEYNAME::FTS_KEY) != declared_kind
                    && static_cast<int64_t>(INDEX_KEYNAME::VEC_KEY) != declared_kind) {
                  // text or varchar column is bigger than 16k will be blocked
                  ret = OB_ERR_TOO_LONG_KEY_LENGTH;
                  LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
                } else if (length <= 0) {
                  ret = OB_ERR_WRONG_KEY_COLUMN;
                  LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, column_name.length(), column_name.ptr());
                } else {
                  // do nothing
                }
              }
            }
          }
          if (OB_SUCC(ret)) {
            //column_order
            {
              // Compatible with mysql5.7, descending index does not take effect and does not report an error
              sort_item.order_type_ = common::ObOrderType::ASC;
            }
            ObColumnNameHashWrapper column_key(column_name);
            if (OB_HASH_NOT_EXIST == column_name_set_.exist_refactored(column_key)) {
              ret = OB_ERR_BAD_FIELD_ERROR;
              LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, column_name.length(), column_name.ptr(),
                             table_name_.length(), table_name_.ptr());
            } else {
              if (0 == i) {
                first_column_name = column_name;
              }
            }
          }

          if (OB_SUCC(ret)) {
            if (OB_FAIL(add_sort_column(sort_item))) {
            } else { /*do nothing*/ }
          }
        }
        if (OB_SUCC(ret)) {
          index_arg_.index_using_type_ = index.hash_method
              ? USING_HASH : USING_BTREE;
        }
      }

      if (OB_SUCC(ret) && cnt_func_index_mysql) {
        first_column_name = ObString::make_string("functional_index");
      }
    } else {
      process_heap_table_primary_key = index.table_primary;
      if (is_organization_set_to_heap() && index.column_primary) {
        const auto &args = create_table_stmt->get_index_arg_list();
        bool has_primary = false;
        for (int64_t i = 0; i < args.count(); ++i) {
          has_primary |= INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == args.at(i).index_type_;
        }
        process_heap_table_primary_key = !has_primary;
      }
      OZ(apply_implicit_index_columns(index.implicit_columns, tbl_schema, first_column_name));
    }

    if (OB_SUCC(ret)) {
      has_index_using_type_ = false;
      const ObString user_name = syntax_text(index.name);
      if (OB_FAIL(resolve_index_name(index.has_name ? &user_name : nullptr, first_column_name))) {
      } else if (index.declared && OB_FAIL(apply_index_options(index.options))) {
        SQL_RESV_LOG(WARN, "resolve index options failed", K(ret));
      } else if (index.local_with_partition) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "specify partition option of local index");
      } else if (OB_FAIL(generate_index_arg(index, process_heap_table_primary_key))) {
      } else {
        if (has_index_using_type_) {
          index_arg_.index_using_type_ = index_using_type_;
        }
      }
    }
    if (OB_SUCC(ret)) {
      HEAP_VARS_2((ObCreateIndexStmt, create_index_stmt), (ObPartitionResolveResult, resolve_result))  {
        ObCreateIndexArg &create_index_arg = create_index_stmt.get_create_index_arg();
        ObSArray<ObPartitionResolveResult> &resolve_results = create_table_stmt->get_index_partition_resolve_results();
        ObSArray<obcall::ObCreateIndexArg> &index_arg_list = create_table_stmt->get_index_arg_list();
        index_arg_.index_key_ = static_cast<int64_t>(index_keyname_);
        if (OB_FAIL(create_index_arg.assign(index_arg_))) {
        } else if (index.has_partition) {
          if (OB_FAIL(apply_index_partition(index.partition, &create_index_stmt))) {
          } else {
            resolve_result.get_part_fun_exprs() = create_index_stmt.get_part_fun_exprs();
            resolve_result.get_part_values_exprs() = create_index_stmt.get_part_values_exprs();
            resolve_result.get_subpart_fun_exprs() = create_index_stmt.get_subpart_fun_exprs();
            resolve_result.get_template_subpart_values_exprs() = create_index_stmt.get_template_subpart_values_exprs();
            resolve_result.get_individual_subpart_values_exprs() = create_index_stmt.get_individual_subpart_values_exprs();
          }
        }
        if (OB_SUCC(ret)) {
          if (is_vec_index(index_arg_.index_type_)) {
            // refresh vector index type
            if (!is_vec_index(vec_index_type_)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (FALSE_IT(create_index_arg.index_type_ = vec_index_type_)) {
            } else if (FALSE_IT(create_index_arg.index_schema_.set_index_params(index_params_))) {
            } else if (ObVectorIndexUtil::should_set_max_lob_inrow_threshold_for_async_index(
                           tbl_schema, vec_index_type_, index_params_)
                       && FALSE_IT(tbl_schema.set_lob_inrow_threshold(OB_MAX_LOB_INROW_THRESHOLD_FOR_VEC_ASYNC_INDEX))) {
            } else if (OB_FAIL(ObVecIndexBuilderUtil::append_vec_args(tbl_schema,
                                                                      resolve_result,
                                                                      create_index_arg,
                                                                      have_generate_vec_arg_,
                                                                      have_generate_fts_arg_,
                                                                      resolve_results,
                                                                      index_arg_list,
                                                                      allocator_,
                                                                      session_info_))) {
            } else if (OB_FAIL(vec_index_col_ids_.push_back(vec_index_col_id))) {
            } else {
              has_vec_index_ = true;
            }
          } else if (is_fts_index(index_arg_.index_type_)) {
            if (OB_FAIL(ObDDLResolver::append_fts_args(tbl_schema,
                                                       resolve_result,
                                                       create_index_arg,
                                                       have_generate_fts_arg_,
                                                       resolve_results,
                                                       index_arg_list,
                                                       allocator_))) {
            } else {
              has_fts_index_ = true;
            }
          } else if (is_multivalue_index(index_arg_.index_type_)) {
            if (OB_FAIL(ObDDLResolver::append_multivalue_args(tbl_schema,
                                                              resolve_result,
                                                              create_index_arg,
                                                              have_generate_fts_arg_,
                                                              resolve_results,
                                                              index_arg_list,
                                                              allocator_))) {
            } else {
              has_multivalue_index_ = true;
            }
          } else {
            if (OB_FAIL(resolve_results.push_back(resolve_result))) {
            } else if (OB_FAIL(index_arg_list.push_back(create_index_arg))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObCreateTableResolver::resolve_index_name(
    const ObString *name,
    const ObString &first_column_name)
{
  int ret =OB_SUCCESS;
  name_generated_type_ = GENERATED_TYPE_USER;
  if (nullptr == name) {
    if (OB_FAIL(generate_index_name(index_name_, current_index_name_set_, first_column_name))) {
    } else {
      name_generated_type_ = GENERATED_TYPE_SYSTEM;
    }
  } else if (OB_FAIL(ob_write_string(*allocator_, *name, index_name_))) {
  } else {
    //check duplicate for index_name
    ObIndexNameHashWrapper index_key(index_name_);
    if (OB_HASH_EXIST == (ret = current_index_name_set_.exist_refactored(index_key))) {
      SQL_RESV_LOG(WARN, "duplicate index name", K(ret), K(index_name_));
      ret = OB_ERR_KEY_NAME_DUPLICATE;
      LOG_USER_ERROR(OB_ERR_KEY_NAME_DUPLICATE,
                     index_name_.length(),
                     index_name_.ptr());
    } else if (0 == ObString::make_string("primary").case_compare(index_name_)) {
    //index name can not be 'primary'
      ret = OB_WRONG_NAME_FOR_INDEX;
      LOG_USER_ERROR(OB_WRONG_NAME_FOR_INDEX, index_name_.length(), index_name_.ptr());
    } else if (index_name_.empty()) {
      ret = OB_WRONG_NAME_FOR_INDEX;
      SQL_RESV_LOG(WARN, "index name is empty", K(ret), K(index_name_));
      LOG_USER_ERROR(OB_WRONG_NAME_FOR_INDEX, index_name_.length(), index_name_.ptr());
    } else {
      ret = OB_SUCCESS;
    }
  }

  if (OB_SUCC(ret)) {
    ObCollationType cs_type = CS_TYPE_INVALID;
    if (OB_UNLIKELY(NULL == session_info_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(session_info_->get_collation_connection(cs_type))) {
    } else if (OB_FAIL(ObSQLUtils::check_index_name(cs_type, index_name_))) {
    }
  }

  return ret;
}

int ObCreateTableResolver::check_building_domain_index_legal()
{
  int ret = OB_SUCCESS;
  if (!index_aux_name_set_.created() &&
      OB_FAIL(index_aux_name_set_.create(common::OB_MAX_COLUMN_NUMBER))) {
  } else {
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    const ObSArray<obcall::ObCreateIndexArg> &index_arg_list = create_table_stmt->get_index_arg_list();
    for (int64_t i = 0; OB_SUCC(ret) && i < index_arg_list.count(); ++i) {
      const obcall::ObCreateIndexArg &index_arg = index_arg_list.at(i);
      ObIndexNameHashWrapper index_name_key(index_arg.index_name_);
      if (OB_FAIL(index_aux_name_set_.exist_refactored(index_name_key))) {
        if (OB_HASH_EXIST == ret) {
          ret = OB_ERR_KEY_NAME_DUPLICATE;
          LOG_USER_ERROR(OB_ERR_KEY_NAME_DUPLICATE,
              index_arg.index_name_.length(), index_arg.index_name_.ptr());
        } else if (OB_HASH_NOT_EXIST == ret) {
          ret = OB_SUCCESS;
        } else {
        }
        if (OB_SUCC(ret)) {
          if (OB_FAIL(index_aux_name_set_.set_refactored(index_name_key))) {
          }
        }
      }
    }
  }
  return ret;
}

int ObCreateTableResolver::apply_heap_primary_key(const command::CreationPrimaryKey &key,
                                                                  ObArray<ObColumnResolveStat> &stats)
{
  int ret = OB_SUCCESS;
  const auto &columns = key.columns;
  for (const auto &column : columns) {
    if (OB_FAIL(ret)) {
      break;
    }
    const ObString column_name(syntax_text(column.text));
    ObColumnSchemaV2 *col = NULL;
    ObCreateTableStmt *create_table_stmt = static_cast<ObCreateTableStmt*>(stmt_);
    ObTableSchema &table_schema = create_table_stmt->get_create_table_arg().schema_;
    int64_t length = 0;
    int64_t index_data_length = 0;

    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(create_table_stmt)) {
      ret = OB_NOT_INIT;
      SQL_RESV_LOG(WARN, "stmt is null", KP(create_table_stmt), K(ret));
    } else if (OB_ISNULL(session_info_)) {
      ret = OB_NOT_INIT;
      SQL_RESV_LOG(WARN, "session is null", KP(session_info_), K(ret));
    } else if (OB_ISNULL(col = table_schema.get_column_schema(column_name))) {
      ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
      LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, column_name.length(), column_name.ptr());
      SQL_RESV_LOG(WARN, "column does not exists", K(ret), K(column_name));
    } else if (OB_FAIL(check_add_column_as_pk_allowed(*col))) {
    } else if (ob_is_collection_sql_type(col->get_data_type())) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "create primary key on vector column is");
    } else if (columns.size() > OB_USER_MAX_ROWKEY_COLUMN_NUMBER) {
      ret = OB_ERR_TOO_MANY_ROWKEY_COLUMNS;
      LOG_USER_ERROR(OB_ERR_TOO_MANY_ROWKEY_COLUMNS, OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
    } else if (OB_FALSE_IT(col->add_column_flag(HEAP_TABLE_PRIMARY_KEY_FLAG))
            || OB_FALSE_IT(col->set_nullable(false))
            || OB_FALSE_IT(col->set_rowkey_position(0))){
    } else if (col->is_string_lob() || !col->is_string_type()) {
      /* do nothing */
    } else if (OB_FAIL(col->get_byte_length(length, false))) {
    } else if ((index_data_length += length) > OB_MAX_USER_ROW_KEY_LENGTH) {
      ret = OB_ERR_TOO_LONG_KEY_LENGTH;
      LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
    } else if (index_data_length <= 0) {
      ret = OB_ERR_WRONG_KEY_COLUMN;
      LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, column_name.length(), column_name.ptr());
    }
    ObColumnResolveStat *stat = NULL;
    for (int64_t i = 0; NULL == stat && OB_SUCC(ret) && i < stats.count(); ++i) {
      if (stats.at(i).column_id_ == col->get_column_id()) {
        stat = &stats.at(i);
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(stat)) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(WARN, "fail to find column stat", K(ret), K(column_name));
    } else if (stat->is_set_null_ || (stat->is_set_default_value_ && col->get_cur_default_value().is_null())) {
      ret = OB_ERR_PRIMARY_CANT_HAVE_NULL;
    }
  }
  OZ(apply_primary_key_options(key));
  return ret;
}

int ObCreateTableResolver::apply_implicit_index_columns(
    const rust::Vec<command::IndexColumnName> &columns, ObTableSchema &tbl_schema,
    ObString &first_column_name)
{
  int ret = OB_SUCCESS;
  index_keyname_ = UNIQUE_KEY;
  ObColumnSchemaV2 *column_schema = nullptr;
  for (size_t i = 0; OB_SUCC(ret) && i < columns.size(); ++i) {
    ObColumnSortItem sort_item;
    ObString &column_name = sort_item.column_name_;
    if (OB_FAIL(ob_write_string(*allocator_, syntax_text(columns[i].text), column_name))) {
      break;
    }
    if (NULL == (column_schema = tbl_schema.get_column_schema(column_name))) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, column_name.length(), column_name.ptr(),
          table_name_.length(), table_name_.ptr());
    } else if (ob_is_string_tc(column_schema->get_data_type()) && !column_schema->is_string_lob()) {
      int64_t length = 0;
      if (OB_FAIL(column_schema->get_byte_length(length, false))) {
      } else if (length > OB_MAX_USER_ROW_KEY_LENGTH) {
        ret = OB_ERR_TOO_LONG_KEY_LENGTH;
        LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
      } else if (length <= 0) {
        ret = OB_ERR_WRONG_KEY_COLUMN;
        LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, column_name.length(), column_name.ptr());
      } else {
        // do nothing
      }
    }

    if (OB_SUCC(ret)) {
      if (0 == i) {
        first_column_name = sort_item.column_name_;
      }

      sort_item.order_type_ = common::ObOrderType::ASC;
      if (OB_FAIL(add_sort_column(sort_item))) {
      }
    }
  }
  return ret;
}

}//end namespace sql
}//end namespace oceanbase

/*
 * Copyright (c) 2026 OceanBase.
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
#include "sql/resolver/expr/schema_partition_expr.h"
#include "sql/resolver/expr/schema_scalar_forms.h"

#include "rust/sql_binding.h"
#include "sql/resolver/dml/ob_delete_stmt.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "share/schema/ob_table_schema.h"
#include "sql/parser_stack.h"
#include "sql/parse_diagnostic.h"
#include "sql/ob_sql_utils.h"
#include "sql/resolver/expr/literal_value.h"
#include "sql/resolver/expr/ob_raw_expr.h"
#include "sql/resolver/expr/temporal_literal_value.h"
#include "sql/session/ob_sql_session_info.h"
#include "sql/engine/expr/ob_expr_operator_factory.h"

namespace oceanbase::sql {
using namespace common;

namespace {
using Op = binding::PartitionOp;
using Step = binding::PartitionStep;

ObItemType operation_type(Op operation)
{
  switch (operation) {
    case Op::Divide: return T_OP_DIV;
    case Op::BitOr: return T_OP_BIT_OR;
    case Op::BitAnd: return T_OP_BIT_AND;
    case Op::BitXor: return T_OP_BIT_XOR;
    case Op::ShiftLeft: return T_OP_BIT_LEFT_SHIFT;
    case Op::ShiftRight: return T_OP_BIT_RIGHT_SHIFT;
    case Op::Concat: return T_OP_CNN;
    case Op::Equal: return T_OP_EQ;
    case Op::NullSafeEqual: return T_OP_NSEQ;
    case Op::NotEqual: return T_OP_NE;
    case Op::Less: return T_OP_LT;
    case Op::LessEqual: return T_OP_LE;
    case Op::Greater: return T_OP_GT;
    case Op::GreaterEqual: return T_OP_GE;
    case Op::LogicalAnd: return T_OP_AND;
    case Op::LogicalOr: return T_OP_OR;
    case Op::LogicalXor: return T_OP_XOR;
    case Op::LogicalNot: return T_OP_NOT;
    case Op::BitwiseNot: return T_OP_BIT_NEG;
    case Op::Add: return T_OP_ADD;
    case Op::Subtract: return T_OP_MINUS;
    case Op::Multiply: return T_OP_MUL;
    case Op::IntegerDivide: return T_OP_INT_DIV;
    case Op::Modulo: return T_OP_MOD;
    case Op::Negative: return T_OP_NEG;
    case Op::Tuple: return T_OP_ROW;
    case Op::Call: return T_FUN_SYS;
    default: return T_INVALID;
  }
}

int build_literal(const Step &step, ObRawExprFactory &factory, ObSQLSessionInfo &session,
                  const ObString &text, ObRawExpr *&out)
{
  int ret = OB_SUCCESS;
  ObObjParam value;
  ObItemType type = T_INVALID;
  ObString prefix;
  switch (step.operation) {
    case Op::DateUnit:
    case Op::Integer:
    case Op::Unsigned:
    case Op::Decimal:
    case Op::Double: {
      NumericKind kind = NumericKind::Integer;
      type = T_INT;
      if (step.operation == Op::Unsigned) { type = T_UINT64; kind = NumericKind::Unsigned; }
      if (step.operation == Op::Decimal) { type = T_NUMBER; kind = NumericKind::Decimal; }
      if (step.operation == Op::Double) { type = T_DOUBLE; kind = NumericKind::Double; }
      bool decimal = false;
      OZ(ObSQLUtils::check_enable_decimalint(&session, decimal));
      NumericLiteralOptions options{session.get_stmt_type(), decimal, false, false, session.get_min_const_integer_precision()};
      OZ(resolve_numeric_literal({kind, step.integer, text}, options, factory.get_allocator(), value, prefix));
      break;
    }
    case Op::String:
    case Op::NationalString:
    case Op::Binary: {
      ObCollationType collation = CS_TYPE_INVALID;
      OZ(session.get_collation_connection(collation));
      ObString charset(step.charset.size(), step.charset.data());
      if (step.operation == Op::Binary && charset.empty()) {
        type = T_HEX_STRING;
        value.set_hex_string(text);
        value.set_collation_level(CS_LEVEL_COERCIBLE);
        value.set_scale(0);
        value.set_length(text.length());
        value.set_param_meta(value.get_meta());
      } else {
        type = T_VARCHAR;
        OZ(resolve_string_literal(text, ObVarcharType, collation, charset.empty() ? nullptr : &charset,
                                 step.operation == Op::Binary, factory.get_allocator(), value));
      }
      break;
    }
    case Op::Boolean:
      type = T_BOOL;
      value.set_is_boolean(true);
      value.set_bool(step.integer != 0);
      value.set_scale(0);
      value.set_precision(1);
      value.set_param_meta(value.get_meta());
      break;
    case Op::Null:
      type = T_NULL;
      value.set_null();
      value.set_param_meta(value.get_meta());
      break;
    case Op::Date:
    case Op::Time:
    case Op::Timestamp: {
      bool mysql_dates = false;
      OZ(ObSQLUtils::check_enable_mysql_compatible_dates(&session, false, mysql_dates));
      const ObObjType target = step.operation == Op::Time ? ObTimeType
          : step.operation == Op::Date ? (mysql_dates ? ObMySQLDateType : ObDateType)
          : (mysql_dates ? ObMySQLDateTimeType : ObDateTimeType);
      type = step.operation == Op::Time ? T_TIME : step.operation == Op::Date ? T_DATE : T_TIMESTAMP;
      int64_t decoded = 0;
      int16_t scale = 0;
      OZ(decode_temporal_value(target, text, session.get_sql_mode(), decoded, scale));
      if (OB_SUCC(ret)) {
        set_temporal_value(value, target, decoded);
        value.set_scale(scale);
        value.set_param_meta(value.get_meta());
      }
      break;
    }
    default: ret = OB_ERR_UNEXPECTED; break;
  }
  ObConstRawExpr *literal = nullptr;
  OZ(factory.create_raw_expr(type, literal));
  if (OB_SUCC(ret)) {
    literal->set_value(value);
    literal->set_expr_obj_meta(value.get_param_meta());
    literal->set_accuracy(value.get_accuracy());
    literal->set_result_flag(value.get_result_flag());
    literal->set_literal_prefix(prefix);
    if (step.operation == Op::DateUnit) literal->set_is_date_unit();
    if (step.operation == Op::Boolean) literal->set_is_literal_bool(true);
    out = literal;
  }
  return ret;
}

} // namespace

int materialize_schema_expr(const binding::PartitionProgram &program, ObRawExprFactory &factory,
                ObSQLSessionInfo &session, ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr *, 16> values;
  for (const Step &item : program.steps) {
    if (OB_FAIL(ret)) break;
    if (item.arity > static_cast<size_t>(values.count())) return OB_ERR_UNEXPECTED;
    const int64_t begin = values.count() - item.arity;
    ObString text;
    const ObString source(item.value.size(), reinterpret_cast<const char *>(item.value.data()));
    OZ(ob_write_string(factory.get_allocator(), source, text));
    ObRawExpr *result = nullptr;
    if (OB_FAIL(ret)) {
    } else if (is_schema_scalar_form(item.operation)) {
      OZ(schema_scalar_form(item, factory, session, values, begin, result));
    } else if (item.operation == Op::Column) {
      ObQualifiedName name;
      ObColumnRefRawExpr *column = nullptr;
      OZ(factory.create_raw_expr(T_REF_COLUMN, column));
      if (OB_SUCC(ret)) {
        name.col_name_ = text;
        name.ref_expr_ = column;
        OZ(columns.push_back(name));
        result = column;
      }
    } else if (item.operation == Op::Positive) {
      result = values.at(begin);
    } else if (operation_type(item.operation) != T_INVALID) {
      if (item.operation == Op::Call) {
        ObSysFunRawExpr *call = nullptr;
        OZ(factory.create_raw_expr(T_FUN_SYS, call));
        if (OB_SUCC(ret)) {
          call->set_func_name(text);
          result = call;
        }
      } else {
        ObOpRawExpr *op = nullptr;
        OZ(factory.create_raw_expr(operation_type(item.operation), op));
        result = op;
      }
      for (int64_t i = begin; OB_SUCC(ret) && i < values.count(); ++i) {
        OZ(static_cast<ObOpRawExpr *>(result)->add_param_expr(values.at(i)));
      }
      if (OB_SUCC(ret) && item.operation == Op::Call) {
        OZ(static_cast<ObSysFunRawExpr *>(result)->check_param_num());
      }
    } else {
      OZ(build_literal(item, factory, session, text, result));
    }
    if (OB_SUCC(ret)) {
      while (values.count() > begin) values.pop_back();
      OZ(values.push_back(result));
    }
  }
  if (OB_SUCC(ret)) {
    if (values.count() != 1) return OB_ERR_UNEXPECTED;
    expr = values.at(0);
  }
  return ret;
}

int build_schema_column_expr(ObRawExprFactory &factory, ObSQLSessionInfo &session, const ObString &source,
                             SchemaColumnUse use, ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns)
{
  using namespace binding;
  return run_parser<SchemaExpressionStackBounds>([&](SchemaExpressionStackBounds bounds, bool &stack_limit) -> int {
    const auto program = compile_schema_column(
        {reinterpret_cast<const uint8_t *>(source.ptr()), static_cast<size_t>(source.length())},
        read_parser_mode<SchemaExpressionSqlMode>(session.get_sql_mode()), bounds);
    switch (program.status) {
      case PartitionProgramStatus::Ok: return materialize_schema_expr(program, factory, session, expr, columns);
      case PartitionProgramStatus::OutOfMemory: return OB_ALLOCATE_MEMORY_FAILED;
      case PartitionProgramStatus::StackLimit: stack_limit = true; return OB_SIZE_OVERFLOW;
      case PartitionProgramStatus::Syntax: return OB_ERR_PARSE_SQL;
      default: return use == SchemaColumnUse::Generated ? OB_ERR_INVALID_COLUMN_EXPRESSION : OB_INVALID_DEFAULT;
    }
  });
}

int build_schema_partition_expr(ObRawExprFactory &factory, ObSQLSessionInfo &session, const ObString &source,
                                bool explicit_key, ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns)
{
  using namespace binding;
  return run_parser<SchemaExpressionStackBounds>([&](SchemaExpressionStackBounds bounds, bool &stack_limit) -> int {
    const auto program = compile_stored_partition(
        {reinterpret_cast<const uint8_t *>(source.ptr()), static_cast<size_t>(source.length())},
        explicit_key, read_parser_mode<SchemaExpressionSqlMode>(session.get_sql_mode()), bounds);
    switch (program.status) {
      case PartitionProgramStatus::Ok: return materialize_schema_expr(program, factory, session, expr, columns);
      case PartitionProgramStatus::OutOfMemory: return OB_ALLOCATE_MEMORY_FAILED;
      case PartitionProgramStatus::StackLimit: stack_limit = true; return OB_SIZE_OVERFLOW;
      case PartitionProgramStatus::Syntax: return OB_ERR_PARSE_SQL;
      default: return OB_ERR_PARTITION_FUNCTION_IS_NOT_ALLOWED;
    }
  });
}

int init_schema_partition_stmt(ObStmtFactory &factory, ObSQLSessionInfo &session,
                               TableItem &table, ObDeleteStmt *&stmt)
{
  int ret = OB_SUCCESS;
  ObQueryCtx *ctx = factory.get_query_ctx();
  CK(OB_NOT_NULL(ctx));
  OZ(factory.create_stmt(stmt));
  if (OB_SUCC(ret)) {
    stmt->set_query_ctx(ctx);
    ctx->set_timezone_info(get_timezone_info(&session));
    ctx->set_sql_stmt_coll_type(get_obj_print_params(&session).cs_type_);
    OZ(stmt->set_stmt_id());
  }
  OZ(stmt->get_table_items().push_back(&table));
  OZ(stmt->set_table_bit_index(table.table_id_));
  return ret;
}

namespace {
using namespace share::schema;

int implicit_partition_key(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                           const ObTableSchema &schema, ObRawExpr *&expr, ObIArray<ObQualifiedName> &refs)
{
  int ret = OB_SUCCESS;
  ObSysFunRawExpr *key = nullptr;
  OZ(factory.create_raw_expr(T_FUN_SYS_PART_KEY, key));
  if (OB_SUCC(ret)) {
    key->set_func_name(ObString("partition_key"));
    OZ(key->add_flag(IS_FUNC));
    OZ(key->add_flag(CNT_COLUMN));
    OZ(key->add_flag(CNT_FUNC));
    OZ(key->init_param_exprs(schema.get_column_count()));
  }
  ObSEArray<const ObColumnSchemaV2 *, 4> columns;
  OZ(ObResolverUtils::bind_implicit_partition_key_columns(schema, false, columns));
  for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
    ObColumnRefRawExpr *reference = nullptr;
    OZ(ObRawExprUtils::build_column_expr(factory, *columns.at(i), &session, reference));
    OZ(key->add_param_expr(reference));
    if (OB_SUCC(ret)) {
      ObQualifiedName name;
      name.col_name_ = columns.at(i)->get_column_name_str();
      name.ref_expr_ = reference;
      OZ(refs.push_back(name));
    }
  }
  if (OB_SUCC(ret)) expr = key;
  return ret;
}

class PartitionColumns {
public:
  PartitionColumns(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                   const ObTableSchema &schema, const TableItem &table, ObDMLStmt &stmt)
    : factory_(factory), session_(session), schema_(schema), table_(table), stmt_(stmt) {}
  int replace(ObRawExpr *&expr, const ObIArray<ObQualifiedName> &refs)
  {
    int ret = OB_SUCCESS;
    for (int64_t i = 0; OB_SUCC(ret) && i < refs.count(); ++i) {
      ObColumnRefRawExpr *column = nullptr;
      OZ(resolve(refs.at(i).col_name_, column));
      OZ(ObRawExprUtils::replace_ref_column(expr, refs.at(i).ref_expr_, column));
    }
    return ret;
  }
private:
  int resolve(const ObString &name, ObColumnRefRawExpr *&column)
  {
    int ret = OB_SUCCESS;
    const ObColumnSchemaV2 *schema = schema_.get_column_schema(name);
    const ColumnItem *existing = stmt_.get_column_item(table_.table_id_, name);
    if (existing != nullptr) {
      column = existing->expr_;
    } else if (schema == nullptr) {
      ret = OB_ERR_BAD_FIELD_ERROR;
    } else {
      ColumnItem item;
      OZ(ObRawExprUtils::build_column_expr(factory_, *schema, &session_, column));
      if (OB_SUCC(ret)) {
        column->set_column_attr(table_.get_table_name(), schema->get_column_name_str());
        column->set_ref_id(table_.table_id_, schema->get_column_id());
        item.expr_ = column;
        item.table_id_ = table_.table_id_;
        item.column_id_ = schema->get_column_id();
        item.column_name_ = schema->get_column_name_str();
        item.base_tid_ = table_.ref_id_;
        item.base_cid_ = item.column_id_;
        item.is_geo_ = schema->is_geometry();
        item.set_default_value(session_.get_ddl_info().is_ddl()
            ? schema->get_orig_default_value() : schema->get_cur_default_value());
      }
      if (OB_SUCC(ret) && schema->is_generated_column()) {
        ObString definition;
        ObRawExpr *value = nullptr;
        ObArray<ObQualifiedName> refs;
        ObIAllocator &alloc = factory_.get_allocator();
        OZ(schema->get_cur_default_value().get_string(definition));
        OZ(ObSQLUtils::convert_sql_text_from_schema_for_resolve(alloc, session_.get_dtc_params(), definition));
        OZ(build_schema_column_expr(factory_, session_, definition, SchemaColumnUse::Generated, value, refs));
        OZ(replace(value, refs));
        OZ(ObRawExprUtils::build_pad_expr_recursively(factory_, session_, schema_, *schema, value));
        if (OB_SUCC(ret) && ObObjMeta::is_binary(schema->get_data_type(), schema->get_collation_type())) {
          OZ(ObRawExprUtils::build_pad_expr(factory_, false, schema, value, &session_));
        } else if (OB_SUCC(ret) && schema->get_data_type() == ObCharType) {
          if (is_pad_char_to_full_length(session_.get_sql_mode())) {
            OZ(ObRawExprUtils::build_pad_expr(factory_, true, schema, value, &session_));
          } else {
            OZ(ObRawExprUtils::build_trim_expr(schema, factory_, &session_, value));
          }
        }
        OZ(value->formalize(&session_));
        if (OB_SUCC(ret) && ObRawExprUtils::need_column_conv(column->get_result_type(), *value, true)) {
          OZ(ObRawExprUtils::build_column_conv_expr(factory_, alloc, *column, value, &session_, true));
        }
        if (OB_SUCC(ret)) {
          column->set_dependant_expr(value);
          item.set_default_value(ObObj());
        }
      }
      OZ(stmt_.add_column_item(item));
      OZ(column->pull_relation_id());
    }
    return ret;
  }
  ObRawExprFactory &factory_;
  ObSQLSessionInfo &session_;
  const ObTableSchema &schema_;
  const TableItem &table_;
  ObDMLStmt &stmt_;
};
}

int bind_schema_partition(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                          const share::schema::ObTableSchema &schema, bool subpartition,
                          const TableItem &table, ObDMLStmt &stmt, ObRawExpr *&expr)
{
  using namespace share::schema;
  int ret = OB_SUCCESS;
  const auto &option = subpartition ? schema.get_sub_part_option() : schema.get_part_option();
  ObArray<ObQualifiedName> refs;
  if (option.get_part_func_type() == PARTITION_FUNC_TYPE_KEY_IMPLICIT) {
    OZ(implicit_partition_key(factory, session, schema, expr, refs));
  } else {
    OZ(build_schema_partition_expr(factory, session, option.get_part_func_expr_str(),
                                   option.get_part_func_type() == PARTITION_FUNC_TYPE_KEY, expr, refs));
  }
  PartitionColumns columns(factory, session, schema, table, stmt);
  OZ(columns.replace(expr, refs));
  OZ(expr->formalize(&session));
  return ret;
}

int bind_schema_partitions(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                           const share::schema::ObTableSchema &schema, const TableItem &table, ObDMLStmt &stmt)
{
  using namespace share::schema;
  int ret = OB_SUCCESS;
  if (schema.get_part_level() != PARTITION_LEVEL_ZERO) {
    ObRawExpr *partition = nullptr;
    ObRawExpr *subpartition = nullptr;
    OZ(bind_schema_partition(factory, session, schema, false, table, stmt, partition));
    if (schema.get_part_level() == PARTITION_LEVEL_TWO) {
      OZ(bind_schema_partition(factory, session, schema, true, table, stmt, subpartition));
    }
    OZ(stmt.set_part_expr(table.table_id_, table.ref_id_, partition, subpartition));
  }
  return ret;
}
} // namespace oceanbase::sql

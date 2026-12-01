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

#define USING_LOG_PREFIX PL

#include "pl_native_program.h"

#include "ob_pl_stmt.h"
#include "parser/parse_stmt_item_type.h"
#include "share/object/ob_obj_cast.h"
#include "sql/engine/expr/ob_expr_column_conv.h"
#include "sql/resolver/expr/ob_raw_expr.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"

#include <algorithm>

namespace oceanbase::pl
{
using namespace common;
using namespace sql;

namespace
{
using runtime::ExpressionOp;
using runtime::StatementOp;

bool supported_value(const ObObjMeta &type)
{
  return type.is_null() || type.is_integer_type() || type.is_bit() || is_native_binary(type) || is_native_text(type)
      || type.is_enum_or_set() || type.is_enumset_inner_type()
      || is_native_document(type)
      || is_native_decimal(type) || ob_is_real_type(type.get_type()) || is_native_temporal(type.get_type());
}

bool has_fixed_scale(ObScale scale)
{
  return scale >= 0 && scale < OB_NOT_FIXED_SCALE;
}

bool bounded_decimal_accuracy(ObPrecision precision, ObScale scale)
{
  return precision > 0 && precision <= OB_MAX_DECIMAL_PRECISION
      && scale >= 0 && scale <= OB_MAX_DECIMAL_SCALE && scale <= precision;
}

bool bounded_decimal_type(const ObExprResType &type)
{
  return is_native_decimal(type.get_obj_meta()) && bounded_decimal_accuracy(type.get_precision(), type.get_scale());
}

bool same_string_type(const ObObjMeta &left, const ObObjMeta &right)
{
  return (is_native_binary(left) && is_native_binary(right))
      || (is_native_text(left) && is_native_text(right)
          && left.get_collation_type() == right.get_collation_type());
}

runtime::ScalarKind string_kind(const ObObjMeta &meta)
{
  if (is_native_binary(meta)) {
    return runtime::ScalarKind::Binary;
  }
  return native_text_kind(meta.get_collation_type());
}

bool same_value_type(const ObObjMeta &left, const ObObjMeta &right)
{
  return left.get_type() == right.get_type()
      && (!(is_native_text(left) || is_native_binary(left)) || same_string_type(left, right));
}

bool supported_slot_type(const ObPLDataType &type, bool require_bounded_decimal = true)
{
  if (!type.is_obj_type() || type.is_pl_integer_type() || type.get_not_null() || type.get_data_type() == nullptr) {
    return false;
  }
  const auto &data = *type.get_data_type();
  if (data.get_meta_type().is_enum_or_set() && !is_native_text_collation(data.get_collation_type())) {
    return false;
  }
  return supported_value(data.get_meta_type()) && (!require_bounded_decimal || !is_native_decimal(data.get_meta_type())
      || bounded_decimal_accuracy(data.get_precision(), data.get_scale()));
}

uint8_t integer_width(ObObjType type)
{
  switch (type) {
    case ObTinyIntType: case ObUTinyIntType: return 8;
    case ObSmallIntType: case ObUSmallIntType: return 16;
    case ObMediumIntType: case ObUMediumIntType: return 24;
    case ObInt32Type: case ObUInt32Type: return 32;
    case ObIntType: case ObUInt64Type: return 64;
    default: return 0;
  }
}

ObLength integer_text_length(const ObObjMeta &type)
{
  switch (type.get_type()) {
    case ObTinyIntType: return 4;
    case ObSmallIntType: return 6;
    case ObMediumIntType: return 9;
    case ObInt32Type: return 11;
    case ObUTinyIntType: return 3;
    case ObUSmallIntType: return 5;
    case ObUMediumIntType: return 8;
    case ObUInt32Type: return 10;
    default: return 20;
  }
}

class NativeLowering
{
public:
  NativeLowering(const ObPLFunction &function, const ObSQLSessionInfo &session)
    : function_(function), session_(session), trigger_body_(is_native_trigger_body(function))
  {}

  NativeRoutine *prepare(ObIAllocator &allocator, ObPLStmtBlock *body)
  {
    const auto &variables = function_.get_variables();
    const auto type = function_.get_proc_type();
    const bool package_routine = !trigger_body_ && (type == PACKAGE_PROCEDURE || type == PACKAGE_FUNCTION);
    const bool interface_body = package_routine && body != nullptr && body->get_stmts().count() == 1
        && body->get_stmts().at(0) != nullptr && body->get_stmts().at(0)->get_type() == PL_INTERFACE;
    if ((type == STANDALONE_FUNCTION || type == PACKAGE_FUNCTION)
        && !supported_slot_type(function_.get_ret_type(), !interface_body)) {
      return nullptr;
    }
    for (int64_t slot = 0; slot < variables.count(); ++slot) {
      if (!supported_slot_type(variables.at(slot), !interface_body)
          && !(is_host_record_argument(function_, slot)
               && (trigger_body_ || !function_.get_out_args().has_member(slot)))
          && !(slot >= function_.get_arg_count() && variables.at(slot).is_cursor_type())) {
        LOG_TRACE("PL slot needs legacy type handling", K(slot), "type", variables.at(slot));
        return nullptr;
      }
    }
    if (!block(body, 0) || !compile_handlers()) {
      return nullptr;
    }
    // A handler around a compound statement must observe that statement's
    // warning boundary, which can be later than the condition's SQL reply.
    if (unsupported_warning_order_ && !handlers_.empty()) {
      return nullptr;
    }
    rust::Vec<size_t> outputs;
    for (int64_t slot = 0; slot < variables.count(); ++slot) {
      if (function_.get_out_args().has_member(slot) && !is_host_record_argument(function_, slot)) {
        outputs.push_back(static_cast<size_t>(slot));
      }
    }
    for (size_t index = 0; index < row_fields_.size(); ++index) {
      if (row_fields_[index].written_) {
        outputs.push_back(row_start() + index);
      }
    }

    const size_t temporaries = trigger_body_ ? 0
        : (uses_signal_inputs_ || session_read_slots_ > 0) ? 2 : static_cast<size_t>(uses_sql_control_);
    auto program = runtime::prepare(
        {expressions_.data(), expressions_.size()}, {statements_.data(), statements_.size()},
        {outputs.data(), outputs.size()},
        row_start() + row_fields_.size() + temporaries + session_read_slots_,
        {handlers_.data(), handlers_.size()}, {signals_.data(), signals_.size()},
        {raised_conditions_.data(), raised_conditions_.size()});
    if (!program->is_valid()) {
      return nullptr;
    }
    const bool uses_sql_expressions = std::any_of(commands_.begin(), commands_.end(), [](const NativeCommand &command) {
      const auto *call = std::get_if<NativeCall>(&command.operation_);
      const auto *assignment = std::get_if<NativeSessionAssignment>(&command.operation_);
      const auto *trigger_assignment = std::get_if<NativeTriggerAssignment>(&command.operation_);
      const auto *cursor = std::get_if<NativeCursor>(&command.operation_);
      return std::holds_alternative<NativeSqlScalar>(command.operation_)
          || std::holds_alternative<NativeDynamicSql>(command.operation_)
          || std::holds_alternative<NativeSignalInputs>(command.operation_)
          || (call != nullptr && !call->sql_arguments_.empty())
          || (assignment != nullptr && assignment->sql_value_.has_value())
          || (trigger_assignment != nullptr && trigger_assignment->sql_value_.has_value())
          || (cursor != nullptr && !cursor->package_sql_parameters_.empty());
    });
    return OB_NEWx(NativeRoutine, (&allocator), std::move(program), std::move(outputs), std::move(commands_),
        std::move(row_fields_), !handlers_.empty(), uses_sql_expressions, cursor_slots_);
  }

private:
  static constexpr int MAX_DEPTH = 64;

  size_t row_start() const
  {
    // A SQL-backed trigger condition uses the temporary between locals and row fields.
    return static_cast<size_t>(function_.get_variables().count()) + (trigger_body_ ? TRIGGER_TEMPORARIES : 0);
  }

  using HandlerDesc = ObPLDeclareHandlerStmt::DeclareHandler::HandlerDesc;
  struct HandlerBody
  {
    const HandlerDesc *description_;
    size_t entry_;
    size_t end_;
    size_t exit_;
  };

  struct ProtectedBlock
  {
    size_t body_;
    size_t begin_;
    size_t end_;
    size_t depth_;
  };

  size_t handler_index(const HandlerDesc *description)
  {
    for (size_t index = 0; index < handler_bodies_.size(); ++index) {
      if (handler_bodies_[index].description_ == description) {
        return index;
      }
    }
    handler_bodies_.push_back({description, 0, 0, SIZE_MAX});
    return handler_bodies_.size() - 1;
  }

  bool protect(const ObPLDeclareHandlerStmt &statement, size_t begin, size_t end, int64_t depth)
  {
    for (int64_t i = 0; i < statement.get_handlers().count(); ++i) {
      const auto &attached = statement.get_handler(i);
      const HandlerDesc *desc = attached.get_desc();
      if (desc == nullptr) {
        return false;
      }
      const size_t index = handler_index(desc);
      if (attached.is_original()) {
        handler_bodies_[index].exit_ = end;
      }
      if (begin < end) {
        const int64_t level = attached.is_original() ? depth : attached.get_level();
        protections_.push_back({index, begin, end, static_cast<size_t>(MAX(level, 0))});
      }
    }
    return true;
  }

  static bool prepare_filter(const ObPLConditionValue &condition, runtime::HandlerFilter &filter)
  {
    using Filter = runtime::FilterKind;
    switch (condition.type_) {
      case ERROR_CODE:
        filter.kind = Filter::ErrorNumber;
        filter.number = static_cast<uint32_t>(condition.error_code_);
        return true;
      case SQL_STATE:
        if (condition.sql_state_ == nullptr || condition.str_len_ != 5) {
          return false;
        }
        filter.kind = Filter::SqlState;
        MEMCPY(filter.state.data(), condition.sql_state_, filter.state.size());
        return true;
      case SQL_EXCEPTION: filter.kind = Filter::Exception; return true;
      case SQL_WARNING: filter.kind = Filter::Warning; return true;
      case NOT_FOUND: filter.kind = Filter::NotFound; return true;
      case OTHERS: filter.kind = Filter::Others; return true;
      default: return false;
    }
  }

  bool compile_handlers()
  {
    if (handler_bodies_.empty()) {
      return true;
    }
    const size_t skip = emit(StatementOp::Jump);
    for (size_t i = 0; i < handler_bodies_.size(); ++i) {
      const HandlerDesc *desc = handler_bodies_[i].description_;
      handler_bodies_[i].entry_ = statements_.size();
      if (!block(desc->get_body(), 0)) {
        return false;
      }
      emit(StatementOp::EndHandler);
      handler_bodies_[i].end_ = statements_.size();
    }
    statements_[skip].destination = statements_.size();

    for (const auto &protection : protections_) {
      const HandlerBody &body = handler_bodies_[protection.body_];
      runtime::HandlerSpec spec{};
      spec.start = protection.begin_;
      spec.end = protection.end_;
      spec.depth = protection.depth_;
      spec.entry = body.entry_;
      spec.body_end = body.end_;
      spec.resume = body.description_->is_continue() ? protection.end_ : body.exit_;
      if (spec.resume == SIZE_MAX) {
        return false;
      }
      for (int64_t i = 0; i < body.description_->get_conditions().count(); ++i) {
        runtime::HandlerFilter filter{};
        if (!prepare_filter(body.description_->get_condition(i), filter)) {
          return false;
        }
        spec.filters.push_back(filter);
      }
      handlers_.push_back(std::move(spec));
    }
    return true;
  }

  struct Scope
  {
    const ObPLStmt *statement_;
    bool loop_;
    std::vector<size_t> leaves_;
    std::vector<size_t> iterations_;
  };

  static bool has_label(const ObPLStmt &statement, const ObString &name)
  {
    const ObPLLabelTable *labels = statement.get_label_table();
    if (labels != nullptr) {
      for (int64_t i = 0; i < statement.get_label_cnt(); ++i) {
        const ObString *label = labels->get_label(statement.get_label_idx(i));
        if (label != nullptr && label->case_compare_equal(name)) {
          return true;
        }
      }
    }
    return false;
  }

  void end_scope(size_t iterate_at = 0)
  {
    for (size_t address : scopes_.back().leaves_) {
      statements_[address].destination = statements_.size();
    }
    for (size_t address : scopes_.back().iterations_) {
      statements_[address].destination = iterate_at;
    }
    scopes_.pop_back();
  }

  bool loop_control(const ObPLLoopControl &statement)
  {
    const bool iterate = statement.get_type() == PL_ITERATE;
    const ObString &label = statement.get_next_label();
    for (auto scope = scopes_.rbegin(); scope != scopes_.rend(); ++scope) {
      if ((iterate && !scope->loop_)
          || (label.empty() ? !scope->loop_ : !has_label(*scope->statement_, label))) {
        continue;
      }
      size_t condition = 0;
      const bool conditional = statement.get_cond() != OB_INVALID_INDEX;
      if (conditional) {
        size_t value = 0;
        if (!control_expression(statement.get_cond_expr(), statement.get_cond(), value)) {
          return false;
        }
        condition = emit(StatementOp::Branch, value);
      }
      const size_t jump = emit(StatementOp::Jump);
      (iterate ? scope->iterations_ : scope->leaves_).push_back(jump);
      if (conditional) {
        statements_[condition].destination = statements_.size();
      }
      return true;
    }
    return false;
  }

  bool loop(const ObPLLoop &statement, int depth)
  {
    const ObPLStmtType type = statement.get_type();
    const size_t entry = statements_.size();
    std::vector<size_t> warning_requests;
    size_t while_branch = 0;
    if (type == PL_WHILE) {
      const auto &while_stmt = static_cast<const ObPLWhileStmt &>(statement);
      size_t condition = 0;
      if (!control_expression(while_stmt.get_cond_expr(), while_stmt.get_cond(), condition, &warning_requests)) {
        return false;
      }
      while_branch = emit(StatementOp::Branch, condition);
    }
    scopes_.push_back({&statement, true, {}, {}});
    if (!block(statement.get_body(), depth)) {
      return false;
    }
    size_t iterate_at = entry;
    if (type == PL_REPEAT) {
      const auto &repeat_stmt = static_cast<const ObPLRepeatStmt &>(statement);
      iterate_at = statements_.size();
      size_t condition = 0;
      if (!control_expression(repeat_stmt.get_cond_expr(), repeat_stmt.get_cond(), condition, &warning_requests)) {
        return false;
      }
      emit(StatementOp::Branch, condition, entry);
    } else {
      emit(StatementOp::Jump, 0, entry);
    }
    if (type == PL_WHILE) {
      statements_[while_branch].destination = statements_.size();
    }
    end_scope(iterate_at);
    finish_compound_warnings(entry, warning_requests);
    return true;
  }

  bool lower_case(const ObPLCaseStmt &statement, int depth)
  {
    const size_t begin = statements_.size();
    std::vector<size_t> warning_requests;
    if (statement.get_case_expr() != OB_INVALID_INDEX && statement.get_case_var() != OB_INVALID_INDEX) {
      size_t value = 0;
      if (!control_expression(statement.get_expr(statement.get_case_expr()), statement.get_case_expr(),
                              value, &warning_requests)) {
        return false;
      }
      emit(StatementOp::Assign, value, static_cast<size_t>(statement.get_case_var()));
    }

    std::vector<size_t> completed;
    const auto &branches = statement.get_when_clauses();
    for (int64_t i = 0; i < branches.count(); ++i) {
      const auto &branch = branches.at(i);
      size_t value = 0;
      if (!control_expression(statement.get_expr(branch.expr_), branch.expr_, value, &warning_requests)) {
        return false;
      }
      const size_t condition = emit(StatementOp::Branch, value);
      if (!block(branch.body_, depth)) {
        return false;
      }
      completed.push_back(emit(StatementOp::Jump));
      statements_[condition].destination = statements_.size();
    }

    if (!block(statement.get_else_clause(), depth)) {
      return false;
    }
    for (size_t address : completed) {
      statements_[address].destination = statements_.size();
    }
    finish_compound_warnings(begin, warning_requests);
    return true;
  }

  bool local_slot(const ObRawExpr *expr, size_t &slot) const
  {
    if (expr == nullptr || !expr->is_const_raw_expr()) {
      return false;
    }
    const ObObj &value = static_cast<const ObConstRawExpr *>(expr)->get_value();
    if (!value.is_unknown()
        || value.get_unknown() < 0
        || value.get_unknown() >= function_.get_variables().count()) {
      return false;
    }
    slot = static_cast<size_t>(value.get_unknown());
    return supported_slot_type(function_.get_variables().at(slot));
  }

  const ObEnumSetMeta *enum_definition(const ObRawExprResType &type) const
  {
    const ObEnumSetMeta *definition = nullptr;
    if (OB_SUCCESS != ObRawExprUtils::extract_enum_set_meta(type, &session_, definition)
        || definition == nullptr || !definition->is_valid()
        || !is_native_text_collation(definition->get_collation_type())) {
      return nullptr;
    }
    return definition;
  }

  void enum_spec(const ObEnumSetMeta &definition, runtime::ExpressionSpec &spec) const
  {
    spec.enum_kind = definition.get_type() == ObEnumType ? runtime::ScalarKind::Enum : runtime::ScalarKind::Set;
    spec.enum_collation = native_text_kind(definition.get_collation_type());
    const auto &labels = *definition.get_str_values();
    spec.enum_labels.reserve(labels.count());
    for (int64_t index = 0; index < labels.count(); ++index) {
      const auto &label = labels.at(index);
      runtime::EnumSetLabel entry;
      entry.bytes.reserve(label.length());
      for (int64_t offset = 0; offset < label.length(); ++offset) {
        entry.bytes.push_back(static_cast<uint8_t>(label.ptr()[offset]));
      }
      spec.enum_labels.push_back(std::move(entry));
    }
  }

  bool enum_representation(const ObRawExpr &source, const ObObjMeta &target, size_t &root, int depth)
  {
    const auto *definition = enum_definition(source.get_result_type());
    const bool inner = target.is_enumset_inner_type();
    size_t input = 0;
    if (definition == nullptr
        || !(inner ? is_native_text_collation(target.get_collation_type()) : is_native_text(target))
        || !expression(&source, input, depth)) {
      return false;
    }
    runtime::ExpressionSpec spec{};
    spec.op = inner ? ExpressionOp::EnumSetToInner : ExpressionOp::EnumSetToText;
    spec.operands.push_back(input);
    if (!inner) {
      spec.text_kind = string_kind(target);
      spec.text_coercibility = static_cast<uint8_t>(target.get_collation_level());
    }
    enum_spec(*definition, spec);
    root = expressions_.size();
    expressions_.push_back(std::move(spec));
    return true;
  }

  bool cast_enum_set(const ObRawExpr &expr, const ObRawExpr &child, size_t &root, int depth)
  {
    const auto &source = child.get_result_type();
    const auto &target = expr.get_result_type();
    const auto *definition = enum_definition(target);
    if (definition == nullptr) {
      return false;
    }
    if (source.is_null() || (source.get_type() == target.get_type()
        && source.is_enum_set_with_subschema() && source.get_subschema_id() == target.get_subschema_id())) {
      return expression(&child, root, depth);
    }
    size_t input = 0;
    if (source.is_enum_or_set()) {
      ObObjMeta text;
      text.set_varchar();
      text.set_collation(definition->get_obj_meta());
      if (!enum_representation(child, text, input, depth)) {
        return false;
      }
    } else if ((!is_native_text(source.get_obj_meta()) && !source.is_integer_type())
               || !expression(&child, input, depth)) {
      return false;
    }
    runtime::ExpressionSpec spec{};
    spec.op = ExpressionOp::CastEnumSet;
    spec.operands.push_back(input);
    spec.strict = is_strict_mode(function_.get_exec_env().get_sql_mode());
    enum_spec(*definition, spec);
    root = expressions_.size();
    expressions_.push_back(std::move(spec));
    return true;
  }

  bool case_expression(const ObCaseOpRawExpr &expr, runtime::ExpressionSpec &spec, int depth)
  {
    const auto *selector = expr.get_arg_param_expr();
    const auto &result = expr.get_result_type().get_obj_meta();
    if (expr.is_decode_func() || (!supported_value(result) && !result.is_null())) {
      return false;
    }
    if (is_native_text(result)) {
      spec.text_kind = string_kind(result);
      spec.text_coercibility = static_cast<uint8_t>(result.get_collation_level());
    }
    spec.op = selector == nullptr ? ExpressionOp::SearchedCase : ExpressionOp::SimpleCase;
    const ObObjMeta *selector_type = nullptr;
    if (selector != nullptr) {
      selector_type = &selector->get_result_type().get_obj_meta();
      if (is_native_text(*selector_type) && !selector_type->is_lob()) {
        const auto collation = expr.get_extra_calc_meta().get_collation_type();
        if (!is_native_text_collation(collation)) {
          return false;
        }
        spec.case_collation = native_text_kind(collation);
      } else if (!selector_type->is_integer_type() && !selector_type->is_null()) {
        return false;
      }
      size_t input = 0;
      if (!expression(selector, input, depth + 1)) {
        return false;
      }
      spec.operands.push_back(input);
    }

    const auto add_arm_value = [&](const ObRawExpr *branch) {
      const auto &type = branch->get_result_type().get_obj_meta();
      size_t value = 0;
      if (!(type.is_null() || same_value_type(type, result)
            || (type.is_signed_integer() && result.is_signed_integer())
            || (type.is_unsigned_integer() && result.is_unsigned_integer()))
          || !expression(branch, value, depth + 1)) {
        return false;
      }
      spec.operands.push_back(value);
      return true;
    };
    for (int64_t i = 0; i < expr.get_when_expr_size(); ++i) {
      const auto *when = expr.get_when_param_expr(i);
      const auto *then = expr.get_then_param_expr(i);
      if (when == nullptr || then == nullptr) {
        return false;
      }
      const auto &type = when->get_result_type().get_obj_meta();
      if (!type.is_null() && (selector_type == nullptr || !selector_type->is_null())) {
        if (selector_type == nullptr || selector_type->is_integer_type()) {
          if (!type.is_integer_type()) {
            return false;
          }
        } else if (!is_native_text(type) || type.is_lob()) {
          return false;
        }
      }
      size_t condition = 0;
      if (!expression(when, condition, depth + 1)) {
        return false;
      }
      spec.operands.push_back(condition);
      if (!add_arm_value(then)) {
        return false;
      }
    }
    const auto *otherwise = expr.get_default_param_expr();
    return otherwise == nullptr || add_arm_value(otherwise);
  }

  bool compound_predicate(const ObRawExpr &expr, runtime::ExpressionSpec &spec, int depth)
  {
    const auto kind = expr.get_expr_type();
    const bool range = kind == T_OP_BTW || kind == T_OP_NOT_BTW;
    if (expr.get_param_count() != (range ? 3 : 2)) {
      return false;
    }
    const auto *input = expr.get_param_expr(0);
    const auto *operands = range ? &expr : expr.get_param_expr(1);
    if (input == nullptr || operands == nullptr
        || (!range && (operands->get_expr_type() != T_OP_ROW || operands->get_param_count() == 0))) {
      return false;
    }
    const auto comparable = [](const ObObjMeta &type) {
      return !type.is_lob() && (type.is_null() || type.is_integer_type() || is_native_decimal(type)
          || is_native_binary(type) || is_native_text(type));
    };
    const auto &input_type = input->get_result_type().get_obj_meta();
    size_t value = 0;
    if (!comparable(input_type) || !expression(input, value, depth + 1)) {
      return false;
    }
    spec.operands.push_back(value);
    if (is_native_text(input_type)) {
      spec.text_kind = string_kind(input_type);
    }
    for (int64_t index = range ? 1 : 0; index < operands->get_param_count(); ++index) {
      const auto *member = operands->get_param_expr(index);
      if (member == nullptr) {
        return false;
      }
      const auto &type = member->get_result_type().get_obj_meta();
      if (!comparable(type)
          || !(input_type.is_null() || type.is_null()
              || (input_type.is_integer_type() && type.is_integer_type())
              || (is_native_decimal(input_type) && is_native_decimal(type))
              || same_string_type(input_type, type))
          || !expression(member, value, depth + 1)) {
        return false;
      }
      spec.operands.push_back(value);
    }
    spec.op = range ? (kind == T_OP_BTW ? ExpressionOp::Between : ExpressionOp::NotBetween)
                    : (kind == T_OP_IN ? ExpressionOp::In : ExpressionOp::NotIn);
    return true;
  }

  bool expression(const ObRawExpr *expr, size_t &root, int depth = 0)
  {
    if (expr == nullptr || depth >= MAX_DEPTH) {
      return false;
    }
    runtime::ExpressionSpec spec{};
    if (trigger_body_ && expr->get_expr_type() == T_OBJ_ACCESS_REF) {
      spec.op = ExpressionOp::Input;
      if (!trigger_field(static_cast<const ObObjAccessRawExpr &>(*expr), false, spec.input)) {
        return false;
      }
    } else if (expr->is_const_raw_expr()) {
      const auto &value = static_cast<const ObConstRawExpr *>(expr)->get_value();
      if (value.is_unknown()) {
        spec.op = ExpressionOp::Input;
        if (!local_slot(expr, spec.input)) {
          return false;
        }
      } else if (read_native_scalar(value, spec.value)) {
        spec.op = ExpressionOp::Constant;
      } else {
        return false;
      }
    } else if (expr->get_expr_type() == T_FUN_ENUM_TO_STR || expr->get_expr_type() == T_FUN_SET_TO_STR
               || expr->get_expr_type() == T_FUN_ENUM_TO_INNER_TYPE || expr->get_expr_type() == T_FUN_SET_TO_INNER_TYPE) {
      const auto *child = expr->get_param_count() == 2 ? expr->get_param_expr(1) : nullptr;
      return child != nullptr && enum_representation(*child, expr->get_result_type().get_obj_meta(), root, depth + 1);
    } else if (expr->get_expr_class() == ObRawExpr::EXPR_CASE_OPERATOR) {
      if (!case_expression(static_cast<const ObCaseOpRawExpr &>(*expr), spec, depth)) {
        return false;
      }
    } else if (expr->get_expr_type() == T_OP_BTW || expr->get_expr_type() == T_OP_NOT_BTW
               || expr->get_expr_type() == T_OP_IN || expr->get_expr_type() == T_OP_NOT_IN) {
      if (!compound_predicate(*expr, spec, depth)) {
        return false;
      }
    } else if (T_FUN_COLUMN_CONV == expr->get_expr_type()
               || T_FUN_SYS_CAST == expr->get_expr_type()) {
      const bool column_conversion = T_FUN_COLUMN_CONV == expr->get_expr_type();
      const int64_t input = column_conversion
          ? static_cast<int64_t>(ObExprColumnConv::VALUE_EXPR) : 0;
      const uint8_t width = integer_width(expr->get_data_type());
      const auto &target = expr->get_result_type();
      const auto &target_meta = target.get_obj_meta();
      if (target_meta.is_enum_or_set()) {
        const auto *child = expr->get_param_count() > input ? expr->get_param_expr(input) : nullptr;
        return child != nullptr && cast_enum_set(*expr, *child, root, depth + 1);
      }
      const bool string = is_native_binary(target_meta) || is_native_text(target_meta);
      const bool document = is_native_document(target_meta);
      const bool decimal = bounded_decimal_type(target);
      const bool floating = ob_is_real_type(target.get_type()) && !has_fixed_scale(target.get_scale());
      const bool temporal = is_native_temporal(target.get_type());
      const bool bit = target.get_obj_meta().is_bit();
      if (floating && target.get_type() == ObDoubleType && expr->get_param_count() > input) {
        const auto *child = expr->get_param_expr(input);
        if (child != nullptr && (child->get_result_type().is_integer_type()
            || ob_is_real_type(child->get_data_type()) || child->get_result_type().is_null())) {
          size_t operand = 0;
          if (!expression(child, operand, depth + 1)) {
            return false;
          }
          spec.op = ExpressionOp::ToDouble;
          spec.operands.push_back(operand);
          root = expressions_.size();
          expressions_.push_back(std::move(spec));
          return true;
        }
      }
      if (!column_conversion && target_meta.is_varchar() && is_native_text(target_meta)
          && (expr->has_flag(IS_OP_OPERAND_IMPLICIT_CAST) || CM_IS_IMPLICIT_CAST(expr->get_cast_mode()))) {
        const auto *child = expr->get_param_count() > 0 ? expr->get_param_expr(0) : nullptr;
        if (child == nullptr) {
          return false;
        }
        const auto &source = child->get_result_type();
        const auto &source_meta = source.get_obj_meta();
        if (source_meta.is_enum_or_set()) {
          return enum_representation(*child, target_meta, root, depth + 1);
        }
        ObLength source_bytes = -1;
        if (child->is_const_raw_expr()) {
          const auto &literal = static_cast<const ObConstRawExpr *>(child)->get_value();
          if (literal.is_varchar()) {
            source_bytes = literal.get_string_len();
          }
        }
        if (source_bytes < 0 && OB_SUCCESS != source.get_length_for_meta_in_bytes(source_bytes)) {
          source_bytes = -1;
        }
        const bool fits = (source_meta.is_integer_type() && target.get_length() >= integer_text_length(source_meta))
            || (source_meta.is_varchar() && is_native_text(source_meta)
                && (target.get_length_semantics() == LS_CHAR
                    ? source.get_length() >= 0 && source.get_length() <= target.get_length()
                    : source_bytes >= 0 && source_bytes <= target.get_length()));
        size_t operand = 0;
        if (!(fits || source_meta.is_null()) || !expression(child, operand, depth + 1)) {
          LOG_TRACE("PL implicit text cast needs legacy evaluation", K(source), K(target), K(fits));
          return false;
        }
        spec.op = ExpressionOp::ToUtf8Text;
        spec.text_kind = string_kind(target_meta);
        spec.text_coercibility = static_cast<uint8_t>(target_meta.get_collation_level());
        spec.operands.push_back(operand);
        root = expressions_.size();
        expressions_.push_back(std::move(spec));
        return true;
      }
      if (expr->get_param_count() <= input
          || (string || document || floating || temporal || bit ? !column_conversion
                                             : !decimal && (width == 0 || (!column_conversion && width != 64)))) {
        return false;
      }
      const ObRawExpr *child = expr->get_param_expr(input);
      if (column_conversion && child != nullptr && child->get_expr_type() == T_FUN_SYS_CAST
          && child->has_flag(IS_OP_OPERAND_IMPLICIT_CAST) && child->get_param_count() > 0
          && child->get_data_type() == expr->get_data_type()) {
        child = child->get_param_expr(0);
      }
      if (string) {
        if (child == nullptr) {
          return false;
        }
        const auto &source = child->get_result_type();
        const auto &source_meta = source.get_obj_meta();
        if (source_meta.is_enum_or_set() && target_meta.is_varchar() && is_native_text(target_meta)) {
          const auto *definition = enum_definition(source);
          if (definition != nullptr && source.get_length_semantics() == target.get_length_semantics()
              && source.get_length() >= 0 && source.get_length() <= target.get_length()) {
            return enum_representation(*child, target_meta, root, depth + 1);
          }
        }
        const bool fixed = target_meta.get_type() == ObCharType;
        if (!(source_meta.is_null()
              || (same_string_type(source_meta, target_meta)
                  && source_meta.get_type() == target_meta.get_type()
                  && (is_native_binary(target_meta)
                      || source.get_length_semantics() == target.get_length_semantics())
                  && source.get_length() >= 0
                  && (fixed ? source.get_length() == target.get_length()
                            : source.get_length() <= target.get_length())))) {
          return false;
        }
        return expression(child, root, depth + 1);
      }
      if (document) {
        if (child == nullptr || (target_meta.is_geometry() && !CM_IS_GEOMETRY_GEOMETRY(expr->get_cast_mode()))) {
          return false;
        }
        const auto &source = child->get_result_type();
        return (source.is_null() || (source.get_type() == target.get_type()
            && source.get_accuracy() == target.get_accuracy()))
            && expression(child, root, depth + 1);
      }
      if (decimal) {
        if (child == nullptr) {
          return false;
        }
        const auto &source = child->get_result_type();
        if (source.is_null()) {
          return expression(child, root, depth + 1);
        }
        if (!bounded_decimal_type(source)) {
          return false;
        }
        if (source.get_scale() <= target.get_scale()
            && source.get_precision() - source.get_scale() <= target.get_precision() - target.get_scale()) {
          return expression(child, root, depth + 1);
        }
        size_t operand = 0;
        if (!column_conversion || !expression(child, operand, depth + 1)) {
          return false;
        }
        spec.op = ExpressionOp::CastDecimal;
        spec.precision = static_cast<uint8_t>(target.get_precision());
        spec.scale = static_cast<uint8_t>(target.get_scale());
        spec.strict = is_strict_mode(function_.get_exec_env().get_sql_mode());
        spec.operands.push_back(operand);
        root = expressions_.size();
        expressions_.push_back(std::move(spec));
        return true;
      }
      if (floating || temporal || bit) {
        if (child == nullptr) {
          return false;
        }
        const auto &source = child->get_result_type();
        if (floating && target.get_type() == ObFloatType && ob_is_double_type(source.get_type())) {
          size_t operand = 0;
          if (!expression(child, operand, depth + 1)) {
            return false;
          }
          spec.op = ExpressionOp::ToFloat;
          spec.strict = is_strict_mode(function_.get_exec_env().get_sql_mode());
          spec.operands.push_back(operand);
          root = expressions_.size();
          expressions_.push_back(std::move(spec));
          return true;
        }
        return (source.is_null() || (source.get_type() == target.get_type()
            && (floating ? !has_fixed_scale(source.get_scale()) : source.get_scale() == target.get_scale())
            && source.get_precision() == target.get_precision()))
            && expression(child, root, depth + 1);
      }
      size_t operand = 0;
      const bool is_unsigned = target.get_obj_meta().is_unsigned_integer();
      if (column_conversion && is_unsigned && width > 0 && literal(child)
          && child->get_result_type().is_signed_integer()) {
        const auto value = static_cast<const ObConstRawExpr *>(child)->get_value().get_int();
        const auto maximum = UINT64_MAX >> (64 - width);
        if (value >= 0 && static_cast<uint64_t>(value) <= maximum) {
          spec.op = ExpressionOp::Constant;
          spec.value.kind = runtime::ScalarKind::Unsigned;
          spec.value.unsigned_value = static_cast<uint64_t>(value);
          root = expressions_.size();
          expressions_.push_back(std::move(spec));
          return true;
        }
      }
      if (!column_conversion && width == 64 && child != nullptr
          && child->get_result_type().is_integer_type()
          && child->get_result_type().is_signed_integer() == is_unsigned
          && (CM_IS_EXPLICIT_CAST(expr->get_cast_mode()) || CM_SKIP_RANGE_CHECK(expr->get_cast_mode()))) {
        if (!expression(child, operand, depth + 1)) {
          return false;
        }
        spec.op = is_unsigned ? ExpressionOp::ReinterpretUnsigned : ExpressionOp::ReinterpretSigned;
        spec.operands.push_back(operand);
        root = expressions_.size();
        expressions_.push_back(std::move(spec));
        return true;
      }
      if (child == nullptr
          || (child->get_data_type() != ObNullType
              && !(is_unsigned ? ob_is_uint_tc(child->get_data_type()) : ob_is_int_tc(child->get_data_type())))
          || !expression(child, operand, depth + 1)) {
        LOG_TRACE("PL cast needs legacy evaluation", "target_type", expr->get_data_type());
        return false;
      }
      if (width == 64) {
        root = operand;
        return true;
      }
      spec.op = is_unsigned ? ExpressionOp::CastUnsigned : ExpressionOp::CastSigned;
      spec.operands.push_back(operand);
      spec.integer_width = width;
      spec.strict = is_strict_mode(function_.get_exec_env().get_sql_mode());
    } else {
      if (!expression_op(*expr, spec.op)) {
        LOG_TRACE("PL operator needs legacy evaluation", "item_type", expr->get_expr_type(),
            "result_type", expr->get_data_type());
        return false;
      }
      const bool comparison = spec.op == ExpressionOp::Eq || spec.op == ExpressionOp::Ne
          || spec.op == ExpressionOp::Lt || spec.op == ExpressionOp::Le
          || spec.op == ExpressionOp::Gt || spec.op == ExpressionOp::Ge
          || spec.op == ExpressionOp::NullSafeEq;
      const bool decimal = spec.op == ExpressionOp::AddDecimal || spec.op == ExpressionOp::SubDecimal
          || spec.op == ExpressionOp::MulDecimal;
      const bool floating = spec.op == ExpressionOp::AddFloating || spec.op == ExpressionOp::SubFloating
          || spec.op == ExpressionOp::MulFloating || spec.op == ExpressionOp::DivFloating;
      const bool mixed_unsigned_arithmetic = spec.op == ExpressionOp::AddUnsigned
          || spec.op == ExpressionOp::SubUnsigned || spec.op == ExpressionOp::MulUnsigned;
      const bool unsigned_division = spec.op == ExpressionOp::DivUnsigned || spec.op == ExpressionOp::ModUnsigned;
      if (unsigned_division || spec.op == ExpressionOp::DivSigned || spec.op == ExpressionOp::ModSigned
          || spec.op == ExpressionOp::DivFloating) {
        const auto mode = session_.get_sql_mode();
        const auto statement = session_.get_stmt_type();
        spec.strict = is_error_for_division_by_zero(mode) && is_strict_mode(mode) && !session_.is_ignore_stmt()
            && (statement == stmt::T_INSERT || statement == stmt::T_REPLACE || statement == stmt::T_UPDATE);
      }
      const bool integer_bits = spec.op == ExpressionOp::BitAnd || spec.op == ExpressionOp::BitOr
          || spec.op == ExpressionOp::BitXor || spec.op == ExpressionOp::BitLeftShift
          || spec.op == ExpressionOp::BitRightShift || spec.op == ExpressionOp::InvertBits
          || spec.op == ExpressionOp::NegateInteger;
      const bool null_test = spec.op == ExpressionOp::IsNull || spec.op == ExpressionOp::IsNotNull;
      const bool truth_test = spec.op == ExpressionOp::IsTrue || spec.op == ExpressionOp::IsFalse
          || spec.op == ExpressionOp::IsNotTrue || spec.op == ExpressionOp::IsNotFalse;
      const bool logical = spec.op == ExpressionOp::And || spec.op == ExpressionOp::Or
          || spec.op == ExpressionOp::Xor || spec.op == ExpressionOp::Not || spec.op == ExpressionOp::Truth
          || truth_test;
      const bool concatenate = spec.op == ExpressionOp::Concat;
      const bool byte_length = spec.op == ExpressionOp::ByteLength;
      const bool character_length = spec.op == ExpressionOp::CharacterLength;
      const bool sqrt = spec.op == ExpressionOp::Sqrt;
      const bool substring = spec.op == ExpressionOp::Substring;
      const bool first_value = spec.op == ExpressionOp::FirstNonNull;
      const auto &result_meta = expr->get_result_type().get_obj_meta();
      if (concatenate || substring || (first_value && is_native_text(result_meta))) {
        spec.text_kind = string_kind(result_meta);
        spec.text_coercibility = static_cast<uint8_t>(result_meta.get_collation_level());
        spec.max_bytes = OB_MAX_VARCHAR_LENGTH;
      }
      if (decimal && !decimal_arithmetic_type(*expr, spec)) {
        return false;
      }
      const ObObjMeta *comparison_type = nullptr;
      ObScale comparison_scale = -1;
      ObCollationType comparison_collation = CS_TYPE_INVALID;
      size_t concat_bound = 0;
      const int64_t operands = null_test || truth_test ? 1 : expr->get_param_count();
      for (int64_t index = 0; index < operands; ++index) {
        const ObRawExpr *operand = expr->get_param_expr(index);
        if (operand == nullptr) {
          return false;
        }
        const auto &type = operand->get_result_type().get_obj_meta();
        if (comparison && !type.is_null()) {
          if (type.is_lob() || is_native_document(type) || type.is_enum_or_set() || type.is_enumset_inner_type()) {
            return false;
          }
          const bool text_comparison = is_native_text(type)
              && (comparison_type == nullptr || is_native_text(*comparison_type));
          if (text_comparison) {
            if (comparison_type == nullptr) {
              comparison_collation = type.get_collation_type();
            } else if (type.get_collation_type() != comparison_collation) {
              ObCollationLevel level = CS_LEVEL_INVALID;
              if (OB_SUCCESS != ObCharset::aggregate_collation_new(
                      comparison_type->get_collation_level(), comparison_type->get_collation_type(),
                      type.get_collation_level(), type.get_collation_type(),
                      level, comparison_collation, OB_COLL_CMP_CONV)
                  || !is_native_text_collation(comparison_collation)) {
                return false;
              }
            }
          }
          const ObScale scale = operand->get_result_type().get_scale();
          const bool float_comparison = comparison_type != nullptr
              && ((ob_is_float_type(type.get_type()) && ob_is_float_type(comparison_type->get_type()))
                  || (ob_is_double_type(type.get_type()) && ob_is_double_type(comparison_type->get_type())
                      && !(has_fixed_scale(scale) && has_fixed_scale(comparison_scale))));
          if (comparison_type != nullptr
              && !(type.is_integer_type() && comparison_type->is_integer_type())
              && !(is_native_decimal(type) && is_native_decimal(*comparison_type))
              && !(is_native_temporal(type.get_type()) && type.get_type() == comparison_type->get_type())
              && !(type.is_bit() && comparison_type->is_bit())
              && !float_comparison
              && !(is_native_binary(type) && is_native_binary(*comparison_type))
              && !text_comparison) {
            return false;
          }
          comparison_type = &type;
          comparison_scale = scale;
        }
        size_t child = 0;
        bool allowed = type.is_signed_integer();
        if (mixed_unsigned_arithmetic) {
          allowed = type.is_integer_type();
        } else if (unsigned_division) {
          allowed = type.is_unsigned_integer();
        } else if (integer_bits) {
          allowed = type.is_integer_type() || type.is_bit();
        } else if (comparison || null_test) {
          allowed = supported_value(type);
        } else if (decimal) {
          allowed = is_native_decimal(type);
        } else if (floating) {
          allowed = ob_is_float_type(result_meta.get_type()) ? ob_is_float_type(type.get_type())
                                                            : ob_is_double_type(type.get_type());
        } else if (logical) {
          allowed = type.is_integer_type() || type.is_bit() || ob_is_real_type(type.get_type())
              || is_native_decimal(type);
        } else if (concatenate) {
          allowed = spec.text_kind == runtime::ScalarKind::Binary ? is_native_binary(type) : is_native_text(type);
          if (allowed) {
            const auto &argument = operand->get_result_type();
            const size_t bytes_per_unit = is_native_text(type) && argument.get_length_semantics() == LS_CHAR ? 4 : 1;
            if (argument.get_length() < 0
                || static_cast<size_t>(argument.get_length()) > (spec.max_bytes - concat_bound) / bytes_per_unit) {
              return false;
            }
            concat_bound += static_cast<size_t>(argument.get_length()) * bytes_per_unit;
          }
        } else if (byte_length) {
          allowed = is_native_text(type) || is_native_binary(type);
        } else if (character_length) {
          allowed = (is_native_text(type) && !type.is_char()) || is_native_binary(type);
        } else if (sqrt) {
          allowed = ob_is_double_type(type.get_type());
        } else if (substring && index == 0) {
          allowed = spec.text_kind == runtime::ScalarKind::Binary ? is_native_binary(type) : is_native_text(type);
        } else if (first_value) {
          allowed = same_value_type(type, result_meta);
        }
        if ((!allowed && !type.is_null()) || !expression(operand, child, depth + 1)) {
          return false;
        }
        spec.operands.push_back(child);
      }
      if (comparison_type != nullptr && is_native_text(*comparison_type)) {
        spec.text_kind = native_text_kind(comparison_collation);
      }
    }
    root = expressions_.size();
    expressions_.push_back(std::move(spec));
    return true;
  }

  bool trigger_field(const ObObjAccessRawExpr &expr, bool write, size_t &slot)
  {
    const auto &access = expr.get_orig_access_idxs();
    if (expr.for_write() != write || access.count() != 2 || !access.at(0).is_local() || !access.at(1).is_const()) {
      return false;
    }
    const auto &type = access.at(1).elem_type_;
    if (!type.is_obj_type() || type.get_data_type() == nullptr) {
      return false;
    }
    const auto &meta = type.get_data_type()->get_meta_type();
    if (!supported_value(meta)) {
      return false;
    }
    const int64_t parameter = access.at(0).var_index_;
    const int64_t member = access.at(1).var_index_;
    if (!is_host_record_argument(function_, parameter) || member < 0) {
      return false;
    }
    size_t index = 0;
    while (index < row_fields_.size()
        && (row_fields_[index].parameter_ != parameter || row_fields_[index].member_ != member)) {
      ++index;
    }
    if (index == row_fields_.size()) {
      row_fields_.push_back({parameter, member, *type.get_data_type(), write});
    } else if (write) {
      row_fields_[index].written_ = true;
    }
    slot = row_start() + index;
    return true;
  }

  bool assignment_slot(const ObRawExpr *target, const ObRawExpr *source, size_t &slot)
  {
    if (local_slot(target, slot)) {
      return true;
    }
    if (!trigger_body_ || target == nullptr || target->get_expr_type() != T_OBJ_ACCESS_REF || source == nullptr) {
      return false;
    }
    const auto &field = static_cast<const ObObjAccessRawExpr &>(*target);
    if (!trigger_field(field, true, slot)) {
      return false;
    }
    const auto &field_type = field.get_orig_access_idxs().at(1).elem_type_;
    const auto &destination = *field_type.get_data_type();
    const auto &result = source->get_result_type();
    const auto &destination_meta = destination.get_meta_type();
    const auto &source_meta = result.get_obj_meta();
    if (field_type.get_not_null() || destination_meta.is_lob() || destination_meta.is_lob_storage()) {
      return false;
    }
    return source_meta.is_null()
        || (destination_meta.get_type() == ObIntType && source_meta.is_signed_integer())
        || (same_value_type(source_meta, destination_meta) && result.get_accuracy() == destination.get_accuracy());
  }

  static bool expression_op(const ObRawExpr &expr, ExpressionOp &op)
  {
    const bool signed_result = expr.get_data_type() == ObIntType && expr.get_param_count() == 2;
    const bool unsigned_result = expr.get_data_type() == ObUInt64Type && expr.get_param_count() == 2;
    const bool decimal_result = bounded_decimal_type(expr.get_result_type()) && expr.get_param_count() == 2;
    const bool floating_result = ob_is_real_type(expr.get_data_type()) && expr.get_param_count() == 2
        && !has_fixed_scale(expr.get_result_type().get_scale());
    switch (expr.get_expr_type()) {
      case T_OP_ADD:
        op = decimal_result ? ExpressionOp::AddDecimal
            : floating_result ? ExpressionOp::AddFloating
            : unsigned_result ? ExpressionOp::AddUnsigned : ExpressionOp::AddSigned;
        return signed_result || unsigned_result || decimal_result || floating_result;
      case T_OP_MINUS:
        op = decimal_result ? ExpressionOp::SubDecimal
            : floating_result ? ExpressionOp::SubFloating
            : unsigned_result ? ExpressionOp::SubUnsigned : ExpressionOp::SubSigned;
        return signed_result || unsigned_result || decimal_result || floating_result;
      case T_OP_MUL:
        op = decimal_result ? ExpressionOp::MulDecimal
            : floating_result ? ExpressionOp::MulFloating
            : unsigned_result ? ExpressionOp::MulUnsigned : ExpressionOp::MulSigned;
        return signed_result || unsigned_result || decimal_result || floating_result;
      case T_OP_DIV:
        op = ExpressionOp::DivFloating;
        return floating_result;
      case T_OP_INT_DIV:
        op = unsigned_result ? ExpressionOp::DivUnsigned : ExpressionOp::DivSigned;
        return signed_result || unsigned_result;
      case T_OP_MOD:
        op = unsigned_result ? ExpressionOp::ModUnsigned : ExpressionOp::ModSigned;
        return signed_result || unsigned_result;
      case T_OP_NEG:
        op = ExpressionOp::NegateInteger;
        return ob_is_int_tc(expr.get_data_type()) || expr.get_data_type() == ObNullType;
      case T_OP_BIT_AND: op = ExpressionOp::BitAnd; return unsigned_result;
      case T_OP_BIT_OR: op = ExpressionOp::BitOr; return unsigned_result;
      case T_OP_BIT_XOR: op = ExpressionOp::BitXor; return unsigned_result;
      case T_OP_BIT_LEFT_SHIFT: op = ExpressionOp::BitLeftShift; return unsigned_result;
      case T_OP_BIT_RIGHT_SHIFT: op = ExpressionOp::BitRightShift; return unsigned_result;
      case T_OP_BIT_NEG: op = ExpressionOp::InvertBits; return expr.get_data_type() == ObUInt64Type;
      case T_OP_EQ: op = ExpressionOp::Eq; return true;
      case T_OP_NE: op = ExpressionOp::Ne; return true;
      case T_OP_LT: op = ExpressionOp::Lt; return true;
      case T_OP_LE: op = ExpressionOp::Le; return true;
      case T_OP_GT: op = ExpressionOp::Gt; return true;
      case T_OP_GE: op = ExpressionOp::Ge; return true;
      case T_OP_NSEQ: op = ExpressionOp::NullSafeEq; return true;
      case T_OP_IS:
      case T_OP_IS_NOT: {
        const auto *right = expr.get_param_count() == 2 ? expr.get_param_expr(1) : nullptr;
        if (right == nullptr || !right->is_const_raw_expr()) {
          return false;
        }
        const bool negated = expr.get_expr_type() == T_OP_IS_NOT;
        if (right->get_expr_type() == T_NULL) {
          op = negated ? ExpressionOp::IsNotNull : ExpressionOp::IsNull;
        } else if (right->get_expr_type() == T_BOOL) {
          const auto &value = static_cast<const ObConstRawExpr *>(right)->get_value();
          op = value.is_true() ? (negated ? ExpressionOp::IsNotTrue : ExpressionOp::IsTrue)
                               : (negated ? ExpressionOp::IsNotFalse : ExpressionOp::IsFalse);
        } else {
          return false;
        }
        return true;
      }
      case T_OP_AND: op = ExpressionOp::And; return true;
      case T_OP_OR: op = ExpressionOp::Or; return true;
      case T_OP_XOR: op = ExpressionOp::Xor; return true;
      case T_OP_NOT: op = ExpressionOp::Not; return true;
      case T_OP_BOOL: op = ExpressionOp::Truth; return true;
      case T_FUN_SYS_COALESCE:
      case T_FUN_SYS_IFNULL:
        op = ExpressionOp::FirstNonNull;
        return expr.get_param_count() > 0 && supported_value(expr.get_result_type().get_obj_meta());
      case T_FUN_SYS_LENGTH:
        op = ExpressionOp::ByteLength;
        return expr.get_param_count() == 1 && expr.get_data_type() == ObIntType;
      case T_FUN_SYS_CHAR_LENGTH:
        op = ExpressionOp::CharacterLength;
        return expr.get_param_count() == 1 && expr.get_data_type() == ObIntType;
      case T_FUN_SYS_SQRT:
        op = ExpressionOp::Sqrt;
        return expr.get_param_count() == 1 && expr.get_data_type() == ObDoubleType;
      case T_FUN_SYS_SUBSTR: {
        const auto &meta = expr.get_result_type().get_obj_meta();
        op = ExpressionOp::Substring;
        return (expr.get_param_count() == 2 || expr.get_param_count() == 3)
            && (is_native_binary(meta) || is_native_text(meta));
      }
      case T_OP_CNN: {
        const auto &meta = expr.get_result_type().get_obj_meta();
        op = ExpressionOp::Concat;
        return expr.get_param_count() > 0 && (meta.is_varbinary() || (meta.is_varchar() && is_native_text(meta)));
      }
      default: return false;
    }
  }

  static bool decimal_arithmetic_type(const ObRawExpr &expr, runtime::ExpressionSpec &spec)
  {
    const auto *left = expr.get_param_expr(0);
    const auto *right = expr.get_param_expr(1);
    if (left == nullptr || right == nullptr || !bounded_decimal_type(left->get_result_type())
        || !bounded_decimal_type(right->get_result_type())) {
      return false;
    }
    const auto &l = left->get_result_type();
    const auto &r = right->get_result_type();
    const auto &result = expr.get_result_type();
    const bool product = spec.op == ExpressionOp::MulDecimal;
    const int scale = product ? l.get_scale() + r.get_scale() : MAX(l.get_scale(), r.get_scale());
    const int l_digits = l.get_precision() - l.get_scale();
    const int r_digits = r.get_precision() - r.get_scale();
    const int digits = product ? l_digits + r_digits : MAX(l_digits, r_digits) + 1;
    if (scale > result.get_scale() || digits > result.get_precision() - result.get_scale()) {
      return false;
    }
    spec.precision = static_cast<uint8_t>(result.get_precision());
    spec.scale = static_cast<uint8_t>(result.get_scale());
    return true;
  }

  size_t emit(StatementOp op, size_t value = 0, size_t destination = 0)
  {
    runtime::StatementSpec spec{};
    spec.op = op;
    spec.expression = value;
    spec.destination = destination;
    const size_t address = statements_.size();
    statements_.push_back(std::move(spec));
    return address;
  }

  bool block(const ObPLStmtBlock *body, int depth)
  {
    if (body == nullptr) {
      return true;
    }
    if (depth >= MAX_DEPTH) {
      return false;
    }
    const size_t begin = statements_.size();
    const bool labeled = body->get_label_cnt() > 0;
    if (labeled) {
      scopes_.push_back({body, false, {}, {}});
    }
    const auto &statements = body->get_stmts();
    for (int64_t index = 0; index < statements.count(); ++index) {
      const ObPLStmt *statement = statements.at(index);
      if (statement == nullptr) {
        return false;
      }
      if (!lower(*statement, depth + 1)) {
        LOG_TRACE("PL statement needs legacy evaluation", "statement_type", statement->get_type());
        return false;
      }
    }
    if (labeled) {
      end_scope();
    }
    const auto *handler = static_cast<const ObPLDeclareHandlerStmt *>(
        const_cast<ObPLStmtBlock *>(body)->get_eh());
    return handler == nullptr || protect(*handler, begin, statements_.size(), body->get_level());
  }

  bool lower_sql(const ObPLSqlStmt &statement)
  {
    const auto kind = statement.get_stmt_type();
    const bool diagnostics = kind == stmt::T_DIAGNOSTICS;
    if (statement.is_type_record() || commands_.size() >= UINT32_MAX) {
      return false;
    }
    NativeCommand command{NativeSql{
        statement.get_sql(), statement.get_ps_sql(), kind, statement.is_for_update(), {}, {}, {},
        diagnostics && statement.uses_stacked_diagnostics()}, {}};
    auto &sql = std::get<NativeSql>(command.operation_);
    runtime::StatementSpec spec{};
    for (int64_t index = 0; index < statement.get_params().count(); ++index) {
      const auto *expr = statement.get_expr(statement.get_params().at(index));
      if (!bind(expr, command, spec)) {
        return false;
      }
      if (diagnostics) {
        size_t slot = 0;
        const auto &type = expr->get_result_type().get_obj_meta();
        const bool numeric = type.is_integer_type() || ob_is_real_type(type.get_type()) || is_native_decimal(type);
        if ((!numeric && !is_native_text(type)) || !local_slot(expr, slot)) {
          return false;
        }
        sql.diagnostic_slots_.push_back(slot);
        spec.outputs.push_back(slot);
      }
    }
    if (!bind_outputs(statement, sql.outputs_, spec, &sql.session_outputs_)) {
      return false;
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  template <typename Statement>
  bool bind_outputs(const Statement &statement, NativeOutputs &outputs, runtime::StatementSpec &spec,
                    std::vector<ObSPIService::BoundSessionOutput> *session_outputs = nullptr)
  {
    if (statement.get_into().count() != statement.get_data_type().count()) {
      return false;
    }
    for (int64_t index = 0; index < statement.get_into().count(); ++index) {
      size_t slot = 0;
      const auto &type = statement.get_data_type(index);
      const int64_t expression = statement.get_into(index);
      const auto *target = statement.get_expr(expression);
      ObIArray<ObString> *labels = nullptr;
      if (session_outputs != nullptr && target != nullptr && is_session_assignment(target->get_expr_type())) {
        if (statement.get_not_null_flags().count() <= index || statement.get_pl_integer_ranges().count() <= index) {
          return false;
        }
        if (session_outputs->empty()) {
          session_outputs->resize(statement.get_into().count());
        }
        session_outputs->at(index) = {expression, statement.get_not_null_flags().at(index),
                                    statement.get_pl_integer_ranges().at(index)};
        outputs.types_.push_back(type);
        outputs.enum_labels_.push_back(nullptr);
        continue;
      }
      if (!supported_value(type.get_meta_type())
          || (is_native_decimal(type.get_meta_type()) && !bounded_decimal_accuracy(type.get_precision(), type.get_scale()))
          || !local_slot(target, slot)) {
        return false;
      }
      if (type.get_meta_type().is_enum_or_set()
          && (OB_SUCCESS != function_.get_variables().at(slot).get_type_info(labels) || labels == nullptr)) {
        return false;
      }
      spec.outputs.push_back(slot);
      outputs.types_.push_back(type);
      outputs.enum_labels_.push_back(labels);
    }
    return true;
  }

  bool cursor_slot(int64_t index, uint64_t package_id, uint64_t routine_id) const
  {
    return index >= function_.get_arg_count()
        && index < function_.get_variables().count()
        && function_.get_variables().at(index).is_cursor_type()
        && (package_id == OB_INVALID_ID
            || (package_id == function_.get_package_id() && routine_id == function_.get_routine_id()))
        && (routine_id == OB_INVALID_ID || routine_id == function_.get_routine_id());
  }

  static bool is_package_cursor(uint64_t package_id, uint64_t routine_id)
  {
    return package_id != OB_INVALID_ID && routine_id == OB_INVALID_ID;
  }

  bool lower_open(const ObPLOpenStmt &statement)
  {
    const ObPLCursor *cursor = statement.get_cursor();
    const bool package = is_package_cursor(statement.get_package_id(), statement.get_routine_id());
    if (cursor == nullptr || !statement.get_params().empty() || !cursor->get_formal_params().empty()
        || cursor->get_stmt_type() != stmt::T_SELECT || commands_.size() >= UINT32_MAX
        || (!package && !cursor_slot(statement.get_index(), statement.get_package_id(), statement.get_routine_id()))) {
      return false;
    }
    const size_t slot = static_cast<size_t>(statement.get_index());
    NativeCommand command{NativeCursor{slot, StatementOp::CursorOpen, cursor->get_sql(), cursor->get_ps_sql(),
        cursor->is_for_update(), cursor->has_hidden_rowid(), {}}, {}};
    runtime::StatementSpec spec{};
    if (package) {
      auto &operation = std::get<NativeCursor>(command.operation_);
      operation.package_id_ = statement.get_package_id();
      const auto &parameters = cursor->get_sql_params();
      for (int64_t index = 0; index < parameters.count(); ++index) {
        operation.package_sql_parameters_.push_back(parameters.at(index));
      }
      emit_command(std::move(command), std::move(spec));
      return true;
    }
    spec.cursor = slot;
    for (int64_t index = 0; index < cursor->get_sql_params().count(); ++index) {
      if (!bind(statement.get_expr(cursor->get_sql_params().at(index)), command, spec)) {
        return false;
      }
    }
    cursor_slots_ = MAX(cursor_slots_, slot + 1);
    emit_command(std::move(command), std::move(spec), StatementOp::CursorOpen);
    return true;
  }

  bool lower_fetch(const ObPLFetchStmt &statement)
  {
    const bool package = is_package_cursor(statement.get_package_id(), statement.get_routine_id());
    if (statement.get_into().empty() || statement.is_type_record() || commands_.size() >= UINT32_MAX
        || (!package && !cursor_slot(statement.get_index(), statement.get_package_id(), statement.get_routine_id()))) {
      return false;
    }
    const size_t slot = static_cast<size_t>(statement.get_index());
    NativeCommand command{NativeCursor{slot, StatementOp::CursorFetch, {}, {}, false, false, {}}, {}};
    auto &cursor = std::get<NativeCursor>(command.operation_);
    runtime::StatementSpec spec{};
    spec.cursor = slot;
    if (!bind_outputs(statement, cursor.outputs_, spec, &cursor.session_outputs_)) {
      return false;
    }
    if (package) {
      cursor.package_id_ = statement.get_package_id();
      emit_command(std::move(command), std::move(spec));
      return true;
    }
    cursor_slots_ = MAX(cursor_slots_, slot + 1);
    emit_command(std::move(command), std::move(spec), StatementOp::CursorFetch);
    return true;
  }

  bool lower_close(const ObPLCloseStmt &statement)
  {
    const bool package = is_package_cursor(statement.get_package_id(), statement.get_routine_id());
    if (commands_.size() >= UINT32_MAX
        || (!package && !cursor_slot(statement.get_index(), statement.get_package_id(), statement.get_routine_id()))) {
      return false;
    }
    const size_t slot = static_cast<size_t>(statement.get_index());
    runtime::StatementSpec spec{};
    NativeCursor cursor{slot, StatementOp::CursorClose, {}, {}, false, false, {}};
    if (package) {
      cursor.package_id_ = statement.get_package_id();
      emit_command(NativeCommand{std::move(cursor), {}}, std::move(spec));
      return true;
    }
    spec.cursor = slot;
    cursor_slots_ = MAX(cursor_slots_, slot + 1);
    emit_command(NativeCommand{std::move(cursor), {}}, std::move(spec), StatementOp::CursorClose);
    return true;
  }

  bool lower_signal(const ObPLSignalStmt &signal)
  {
    if (signal.get_cond_type() == ERROR_CODE) {
      const int code = signal.get_ob_error_code() == OB_SUCCESS ? OB_ERROR : signal.get_ob_error_code();
      runtime::ConditionSpec condition{};
      condition.error_code = code;
      condition.mysql_errno = static_cast<uint32_t>(MAX(0, ob_mysql_errno(code)));
      condition.severity = runtime::ConditionSeverity::Error;
      MEMCPY(condition.sqlstate.data(), ob_sqlstate(code), condition.sqlstate.size());
      for (const char *byte = ob_strerror(code); *byte != '\0'; ++byte) {
        condition.message.push_back(static_cast<uint8_t>(*byte));
      }
      emit(StatementOp::Raise, raised_conditions_.size());
      raised_conditions_.push_back(std::move(condition));
      return true;
    }
    const bool resignal = signal.is_resignal_stmt();
    const bool has_sqlstate = signal.get_cond_type() == SQL_STATE
        && signal.get_sql_state() != nullptr && signal.get_str_len() == 5;
    if (!resignal && !has_sqlstate) {
      return false;
    }
    const int64_t *errno_index = signal.get_expr_idx(static_cast<int64_t>(SignalCondInfoItem::DIAG_MYSQL_ERRNO));
    const int64_t *message_index = signal.get_expr_idx(static_cast<int64_t>(SignalCondInfoItem::DIAG_MESSAGE_TEXT));
    runtime::SignalSpec spec{};
    spec.has_sqlstate = has_sqlstate;
    spec.errno_expression = SIZE_MAX;
    spec.message_expression = SIZE_MAX;
    spec.invalid_item_code = OB_ERR_WRONG_VALUE_FOR_VAR;
    if (has_sqlstate) {
      MEMCPY(spec.sqlstate.data(), signal.get_sql_state(), spec.sqlstate.size());
    }
    const auto *errno_expr = errno_index == nullptr ? nullptr : signal.get_expr(*errno_index);
    const auto *message_expr = message_index == nullptr ? nullptr : signal.get_expr(*message_index);
    const bool native_errno = errno_index == nullptr
        || (errno_expr != nullptr && native_signal_errno(*errno_expr) && expression(errno_expr, spec.errno_expression));
    const bool native_message = message_index == nullptr
        || (message_expr != nullptr && !message_expr->get_result_type().get_obj_meta().is_lob()
            && (is_native_text(message_expr->get_result_type().get_obj_meta()) || message_expr->get_data_type() == ObNullType)
            && expression(message_expr, spec.message_expression));
    const size_t begin = statements_.size();
    if (!native_errno || !native_message) {
      NativeCommand command{NativeSignalInputs{errno_index == nullptr ? OB_INVALID_INDEX : *errno_index,
          message_index == nullptr ? OB_INVALID_INDEX : *message_index, {}}, {}};
      auto &request = std::get<NativeSignalInputs>(command.operation_);
      runtime::StatementSpec statement{};
      const size_t temporary = static_cast<size_t>(function_.get_variables().count());
      if (commands_.size() >= UINT32_MAX) {
        return false;
      }
      if (errno_index != nullptr) {
        if (!bind_sql_scalar(errno_expr, command, statement, request.input_slots_)) {
          return false;
        }
        statement.outputs.push_back(temporary);
        spec.errno_expression = slot_expression(temporary);
      }
      if (message_index != nullptr) {
        if (!bind_sql_scalar(message_expr, command, statement, request.input_slots_)) {
          return false;
        }
        statement.outputs.push_back(temporary + 1);
        spec.message_expression = slot_expression(temporary + 1);
      }
      emit_command(std::move(command), std::move(statement));
      uses_signal_inputs_ = true;
    }
    emit(resignal ? StatementOp::Resignal : StatementOp::Signal, signals_.size());
    signals_.push_back(std::move(spec));
    if (!native_errno || !native_message) {
      finish_warning_boundary(begin, begin + 1);
    }
    return true;
  }

  static bool native_signal_errno(const ObRawExpr &expr)
  {
    const auto &type = expr.get_result_type().get_obj_meta();
    if (type.is_null()) {
      return true;
    }
    if (!type.is_signed_integer()) {
      return false;
    }
    if (integer_width(type.get_type()) <= 32) {
      return true;
    }
    if (!literal(&expr)) {
      return false;
    }
    const int64_t number = static_cast<const ObConstRawExpr &>(expr).get_value().get_int();
    return number >= INT32_MIN && number <= INT32_MAX;
  }

  static bool literal(const ObRawExpr *expr)
  {
    return expr != nullptr && expr->is_const_raw_expr()
        && !static_cast<const ObConstRawExpr *>(expr)->get_value().is_unknown();
  }

  bool lower_call(const ObPLCallStmt &statement)
  {
    if (!statement.get_subprogram_path().empty() || statement.get_is_object_udf() || commands_.size() >= UINT32_MAX) {
      return false;
    }
    NativeCommand command{
        NativeCall{statement.get_package_id(), static_cast<uint64_t>(statement.get_proc_id()), {}, {}, {}}, {}};
    auto &call = std::get<NativeCall>(command.operation_);
    runtime::StatementSpec spec{};
    bool native_arguments = true;
    bool reset_before_binding = false;
    for (int64_t index = 0; index < statement.get_params().count(); ++index) {
      const auto *expr = statement.get_param_expr(index);
      size_t row_slot = SIZE_MAX;
      bool external_argument = false;
      if (statement.is_out(index)) {
        const int64_t slot = statement.get_out_index(index);
        if (slot >= 0 && slot < function_.get_variables().count()) {
          spec.outputs.push_back(static_cast<size_t>(slot));
          call.outputs_.push_back({index, NativeCall::LocalOutput{slot}});
        } else if (expr != nullptr && expr->get_expr_type() == T_OP_GET_USER_VAR) {
          external_argument = true;
          call.outputs_.push_back({index, NativeCall::SessionOutput{statement.get_param(index)}});
        } else if (expr != nullptr && expr->get_expr_type() == T_OP_GET_PACKAGE_VAR) {
          // CALL evaluates this argument but only session variables and row fields
          // are writable external targets in the existing SQL interface.
          external_argument = true;
        } else if (trigger_body_ && expr != nullptr && expr->is_obj_access_expr()) {
          const auto &field = static_cast<const ObObjAccessRawExpr &>(*expr);
          if (!trigger_field(field, true, row_slot)) {
            return false;
          }
          const auto &type = field.get_orig_access_idxs().at(1).elem_type_;
          spec.outputs.push_back(row_slot);
          call.outputs_.push_back({index, NativeCall::RowOutput{*type.get_data_type(),
              type.get_type_info_id(), !statement.is_pure_out(index)}});
        } else {
          return false;
        }
      }
      const bool empty_argument = statement.is_pure_out(index) && !external_argument;
      call.sql_arguments_.push_back({
          empty_argument || row_slot != SIZE_MAX ? OB_INVALID_INDEX : statement.get_param(index),
          empty_argument ? SIZE_MAX : row_slot});
      if (empty_argument) {
        runtime::ExpressionSpec empty{};
        empty.op = ExpressionOp::Constant;
        empty.value.kind = runtime::ScalarKind::Null;
        spec.bindings.push_back(expressions_.size());
        expressions_.push_back(std::move(empty));
        command.bind_types_.emplace_back();
      } else if (row_slot != SIZE_MAX) {
        bind_row_slot(row_slot, command, spec);
      } else {
        reset_before_binding |= !safe_call_input(expr);
        native_arguments &= bind(expr, command, spec);
      }
    }
    if (!native_arguments) {
      spec.bindings.clear();
      command.bind_types_.clear();
      for (int64_t index = 0; index < statement.get_params().count(); ++index) {
        const auto &argument = call.sql_arguments_[index];
        if (argument.row_slot_ != SIZE_MAX) {
          auto &slots = call.sql_input_slots_;
          if (std::find(slots.begin(), slots.end(), argument.row_slot_) == slots.end()) {
            slots.push_back(argument.row_slot_);
            bind_row_slot(argument.row_slot_, command, spec);
          }
        } else if (argument.expression_ != OB_INVALID_INDEX) {
          const auto *expr = statement.get_param_expr(index);
          if (!is_record_call_input(expr)
              && !bind_sql_scalar(expr, command, spec, call.sql_input_slots_)) {
            return false;
          }
        }
      }
    } else {
      call.sql_arguments_.clear();
      if (reset_before_binding) {
        emit(StatementOp::ClearDiagnostics);
      }
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  void bind_row_slot(size_t slot, NativeCommand &command, runtime::StatementSpec &spec)
  {
    const auto &type = row_fields_[slot - row_start()].type_;
    spec.bindings.push_back(slot_expression(slot));
    command.bind_types_.push_back({type.get_meta_type(), type.get_accuracy()});
  }

  bool is_record_call_input(const ObRawExpr *expr) const
  {
    if (expr == nullptr || !expr->is_obj_access_expr()) {
      return false;
    }
    const auto &access = static_cast<const ObObjAccessRawExpr &>(*expr);
    const auto &steps = access.get_orig_access_idxs();
    return !access.for_write() && steps.count() == 1 && steps.at(0).is_local()
        && is_host_record_argument(function_, steps.at(0).var_index_);
  }

  bool lower_interface(const ObPLInterfaceStmt &statement)
  {
    const auto &variables = function_.get_variables();
    const auto type = function_.get_proc_type();
    if ((type != PACKAGE_PROCEDURE && type != PACKAGE_FUNCTION)
        || variables.count() != function_.get_arg_count() || statement.get_entry().empty()) {
      return false;
    }
    const bool returns_value = type == PACKAGE_FUNCTION;
    NativeCommand command{NativeInterface{statement.get_entry(), {}, returns_value}, {}};
    auto &interface = std::get<NativeInterface>(command.operation_);
    runtime::StatementSpec spec{};
    for (int64_t index = 0; index < variables.count(); ++index) {
      const auto &data = *variables.at(index).get_data_type();
      spec.bindings.push_back(slot_expression(static_cast<size_t>(index)));
      command.bind_types_.push_back({data.get_meta_type(), data.get_accuracy()});
      if (function_.get_out_args().has_member(index)) {
        interface.outputs_.push_back(index);
        spec.outputs.push_back(static_cast<size_t>(index));
      }
    }
    const size_t result_slot = static_cast<size_t>(variables.count());
    if (returns_value) {
      uses_sql_control_ = true;
      spec.outputs.push_back(result_slot);
    }
    emit_command(std::move(command), std::move(spec));
    if (returns_value) {
      emit(StatementOp::Return, slot_expression(result_slot));
    }
    return true;
  }

  static bool safe_call_input(const ObRawExpr *expr, int depth = 0)
  {
    if (expr == nullptr || depth >= MAX_DEPTH) {
      return false;
    }
    if (expr->is_const_raw_expr()) {
      return true;
    }
    const bool column_conversion = expr->get_expr_type() == T_FUN_COLUMN_CONV;
    if (!column_conversion && expr->get_expr_type() != T_FUN_SYS_CAST) {
      return false;
    }
    const int64_t index = column_conversion
        ? static_cast<int64_t>(ObExprColumnConv::VALUE_EXPR) : 0;
    if (expr->get_param_count() <= index) {
      return false;
    }
    const auto *child = expr->get_param_expr(index);
    const uint8_t width = integer_width(expr->get_data_type());
    const uint8_t child_width = child == nullptr ? 0 : integer_width(child->get_data_type());
    return child != nullptr && width != 0 && width >= child_width
        && (child->get_data_type() == ObNullType || (child_width > 0
            && ob_is_uint_tc(child->get_data_type()) == ob_is_uint_tc(expr->get_data_type())))
        && safe_call_input(child, depth + 1);
  }

  bool bind(const ObRawExpr *expr, NativeCommand &command, runtime::StatementSpec &spec, bool projection = false)
  {
    size_t value = 0;
    if (expr == nullptr) {
      return false;
    }
    const auto &type = expr->get_result_type().get_obj_meta();
    if (!supported_value(type) || !expression(expr, value)) {
      return false;
    }
    ObObjMeta binding_meta = type;
    size_t slot = 0;
    const bool local = local_slot(expr, slot);
    if (type.is_enum_or_set()) {
      if (local) {
        binding_meta = function_.get_variables().at(slot).get_data_type()->get_meta_type();
      } else if (const auto *definition = enum_definition(expr->get_result_type()); definition != nullptr) {
        binding_meta = definition->get_obj_meta();
      }
      if (!is_native_text_collation(binding_meta.get_collation_type())) {
        LOG_TRACE("PL SQL binding needs enum metadata", K(binding_meta), "item_type", expr->get_expr_type());
        return false;
      }
    }
    spec.bindings.push_back(value);
    command.bind_types_.push_back({binding_meta, expr->get_result_type().get_accuracy(), local && !projection});
    return true;
  }

  bool assign_session_variable(const ObPLAssignStmt &assignment, int64_t index)
  {
    const auto *target = assignment.get_into_expr(index);
    if (target == nullptr || commands_.size() >= UINT32_MAX) {
      return false;
    }
    if (!is_session_assignment(target->get_expr_type())) {
      return false;
    }
    const auto *source = assignment.get_value_expr(index);
    NativeCommand command{NativeSessionAssignment{
        assignment.get_into_index(index), source != nullptr && source->get_expr_type() == T_DEFAULT, std::nullopt}, {}};
    runtime::StatementSpec spec{};
    if (!bind(source, command, spec)) {
      auto &request = std::get<NativeSessionAssignment>(command.operation_).sql_value_;
      request.emplace(NativeSqlScalar{assignment.get_value_index(index), {}, true});
      if (!bind_sql_scalar(source, command, spec, request->input_slots_)) {
        return false;
      }
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  static bool is_session_assignment(ObItemType kind)
  {
    return kind == T_OP_GET_USER_VAR || kind == T_OP_GET_SYS_VAR || kind == T_OP_GET_PACKAGE_VAR;
  }

  bool lower_trigger_assignment(const ObPLAssignStmt &assignment, int64_t index)
  {
    const auto *target = assignment.get_into_expr(index);
    if (!trigger_body_ || target == nullptr || target->get_expr_type() != T_OBJ_ACCESS_REF
        || commands_.size() >= UINT32_MAX) {
      return false;
    }
    const auto &field = static_cast<const ObObjAccessRawExpr &>(*target);
    size_t slot = 0;
    if (!trigger_field(field, true, slot)) {
      return false;
    }
    const auto &type = field.get_orig_access_idxs().at(1).elem_type_;
    NativeCommand command{NativeTriggerAssignment{*type.get_data_type(), type.get_not_null(), std::nullopt}, {}};
    runtime::StatementSpec spec{};
    const auto *source = assignment.get_value_expr(index);
    if (!bind(source, command, spec)) {
      auto &expression = std::get<NativeTriggerAssignment>(command.operation_).sql_value_;
      expression.emplace(NativeSqlScalar{assignment.get_value_index(index), {}, true});
      if (!bind_sql_scalar(source, command, spec, expression->input_slots_)) {
        return false;
      }
    }
    spec.outputs.push_back(slot);
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  bool bind_sql_scalar(const ObRawExpr *expr, NativeCommand &command, runtime::StatementSpec &spec,
                       std::vector<size_t> &slots, int depth = 0)
  {
    if (expr == nullptr || depth >= MAX_DEPTH || expr->has_flag(CNT_ASSIGN_EXPR)) {
      return false;
    }
    size_t slot = 0;
    if (expr->is_obj_access_expr()) {
      if (!trigger_body_ || !trigger_field(static_cast<const ObObjAccessRawExpr &>(*expr), false, slot)) {
        return false;
      }
    } else if (expr->is_const_raw_expr()) {
      const auto &value = static_cast<const ObConstRawExpr *>(expr)->get_value();
      if (!value.is_unknown() || is_host_record_argument(function_, value.get_unknown())) {
        return true;
      } else if (!local_slot(expr, slot)) {
        return false;
      }
    } else {
      for (int64_t index = 0; index < expr->get_param_count(); ++index) {
        if (!bind_sql_scalar(expr->get_param_expr(index), command, spec, slots, depth + 1)) {
          return false;
        }
      }
      return true;
    }
    if (std::find(slots.begin(), slots.end(), slot) == slots.end()) {
      slots.push_back(slot);
      return bind(expr, command, spec, true);
    }
    return true;
  }

  bool evaluate_sql_scalar(const ObRawExpr *expr, int64_t expression_index,
                           std::optional<size_t> destination)
  {
    if (expr == nullptr || commands_.size() >= UINT32_MAX
        || (destination.has_value() && !supported_value(expr->get_result_type().get_obj_meta()))) {
      return false;
    }
    NativeCommand command{NativeSqlScalar{expression_index, {}, destination.has_value()}, {}};
    runtime::StatementSpec spec{};
    if (!bind_sql_scalar(expr, command, spec, std::get<NativeSqlScalar>(command.operation_).input_slots_)) {
      return false;
    }
    if (destination.has_value()) {
      spec.outputs.push_back(*destination);
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  bool lower_session_arithmetic(const ObRawExpr *expr, int64_t expression_index, size_t destination)
  {
    if (trigger_body_ || expr == nullptr || commands_.size() > UINT32_MAX - 2
        || destination >= static_cast<size_t>(function_.get_variables().count())) {
      return false;
    }
    const auto &target = function_.get_variables().at(destination).get_data_type()->get_meta_type();
    if (!target.is_signed_integer()) {
      return false;
    }
    const ObRawExpr *query = expr;
    while (query != nullptr && query->get_result_type().is_signed_integer()) {
      if (query->get_expr_type() == T_FUN_COLUMN_CONV) {
        query = query->get_param_expr(ObExprColumnConv::VALUE_EXPR);
      } else if (query->get_expr_type() == T_FUN_SYS_CAST && CM_IS_IMPLICIT_CAST(query->get_cast_mode())) {
        query = query->get_param_expr(0);
      } else {
        break;
      }
    }
    if (query == nullptr || query->get_expr_type() != T_FUN_SUBQUERY || query->get_param_count() != 1
        || query->get_data_type() != target.get_type() || expr->get_data_type() != target.get_type()) {
      return false;
    }
    const auto &binding = static_cast<const ObPlQueryRefRawExpr *>(query)->user_variable_arithmetic();
    const auto *operand = query->get_param_expr(0);
    size_t local = 0;
    if (binding.operation_ == T_INVALID || operand == nullptr || !operand->get_result_type().is_signed_integer()
        || !local_slot(operand, local)) {
      return false;
    }

    NativeCommand fallback{NativeSqlScalar{expression_index, {}, true}, {}};
    runtime::StatementSpec fallback_spec{};
    if (!bind_sql_scalar(expr, fallback, fallback_spec,
        std::get<NativeSqlScalar>(fallback.operation_).input_slots_)) {
      return false;
    }
    fallback_spec.outputs.push_back(destination);

    const size_t temporary = static_cast<size_t>(function_.get_variables().count());
    const size_t value_slot = temporary + 2 + session_read_slots_++;
    uses_sql_control_ = true;
    runtime::StatementSpec read{};
    read.outputs.push_back(value_slot);
    emit_command(NativeCommand{NativeSessionRead{binding.variable_}, {}}, std::move(read), StatementOp::CachedSessionRead);

    const size_t local_input = slot_expression(local);
    const size_t session_input = slot_expression(value_slot);
    runtime::ExpressionSpec operation{};
    operation.op = binding.operation_ == T_OP_ADD ? ExpressionOp::AddSigned
        : binding.operation_ == T_OP_MINUS ? ExpressionOp::SubSigned : ExpressionOp::MulSigned;
    operation.operands.push_back(binding.variable_first_ ? session_input : local_input);
    operation.operands.push_back(binding.variable_first_ ? local_input : session_input);
    size_t root = expressions_.size();
    expressions_.push_back(std::move(operation));
    const uint8_t width = integer_width(target.get_type());
    if (width != 64) {
      runtime::ExpressionSpec cast{};
      cast.op = ExpressionOp::CastSigned;
      cast.integer_width = width;
      cast.strict = true;
      cast.operands.push_back(root);
      root = expressions_.size();
      expressions_.push_back(std::move(cast));
    }
    runtime::ExpressionSpec attempt{};
    attempt.op = ExpressionOp::TryInteger;
    attempt.operands.push_back(root);
    root = expressions_.size();
    expressions_.push_back(std::move(attempt));
    emit(StatementOp::Assign, root, temporary);

    const size_t result = slot_expression(temporary);
    runtime::ExpressionSpec available{};
    available.op = ExpressionOp::IsNotNull;
    available.operands.push_back(result);
    const size_t condition = expressions_.size();
    expressions_.push_back(std::move(available));
    const size_t branch = emit(StatementOp::Branch, condition);
    emit(StatementOp::Assign, result, destination);
    const size_t done = emit(StatementOp::Jump);
    statements_[branch].destination = statements_.size();
    emit_command(std::move(fallback), std::move(fallback_spec));
    statements_[done].destination = statements_.size();
    return true;
  }

  bool control_expression(const ObRawExpr *expr, int64_t expression_index, size_t &root,
                          std::vector<size_t> *warning_requests = nullptr)
  {
    if (expression(expr, root)) {
      return true;
    }
    // SQL-backed control expressions share one temporary because each result
    // is consumed before the next instruction may evaluate another expression.
    const size_t temporary = static_cast<size_t>(function_.get_variables().count());
    const size_t request = statements_.size();
    if (!evaluate_sql_scalar(expr, expression_index, temporary)) {
      return false;
    }
    uses_sql_control_ = true;
    if (warning_requests == nullptr) {
      unsupported_warning_order_ = true;
    } else {
      warning_requests->push_back(request);
    }
    root = slot_expression(temporary);
    return true;
  }

  void finish_warning_boundary(size_t first_request, size_t after_requests)
  {
    const size_t boundary = statements_.size();
    bool needed = false;
    for (size_t index = first_request; index < after_requests; ++index) {
      if (statements_[index].op == StatementOp::Sql) {
        statements_[index].warning_scope_start = first_request;
        statements_[index].warning_boundary = boundary;
        needed = true;
      }
    }
    if (needed) {
      emit(StatementOp::ApplyDeferredWarnings);
    }
  }

  void finish_compound_warnings(size_t begin, const std::vector<size_t> &requests)
  {
    if (!requests.empty()) {
      for (size_t request : requests) {
        statements_[request].warning_scope_start = begin;
        statements_[request].warning_boundary = statements_.size();
      }
      emit(StatementOp::ApplyDeferredWarnings);
    }
  }

  size_t slot_expression(size_t slot)
  {
    runtime::ExpressionSpec input{};
    input.op = ExpressionOp::Input;
    input.input = slot;
    const size_t root = expressions_.size();
    expressions_.push_back(std::move(input));
    return root;
  }

  bool lower_dynamic_sql(const ObPLExecuteStmt &statement)
  {
    if (commands_.size() >= UINT32_MAX || statement.is_type_record() || statement.get_into().count() != 1
        || statement.get_data_type().count() != 1 || statement.get_not_null_flags().count() != 1
        || statement.get_pl_integer_ranges().count() != 1 || statement.has_out()) {
      return false;
    }
    const int64_t into = statement.get_into().at(0);
    const auto *target = statement.get_expr(into);
    const auto *sql = statement.get_sql_expr();
    if (target == nullptr || target->get_expr_type() != T_OP_GET_USER_VAR || !literal(sql)
        || !sql->get_result_type().get_obj_meta().is_string_type()) {
      return false;
    }
    NativeCommand command{NativeDynamicSql{statement.get_sql(), into, statement.get_data_type(0),
        statement.get_not_null_flags().at(0), statement.get_pl_integer_ranges().at(0)}, {}};
    runtime::StatementSpec spec{};
    for (int64_t index = 0; index < statement.get_using().count(); ++index) {
      if (!bind(statement.get_using_expr(index), command, spec)) {
        return false;
      }
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  void emit_command(NativeCommand &&command, runtime::StatementSpec &&spec, StatementOp op = StatementOp::Sql)
  {
    spec.op = op;
    spec.sql = static_cast<uint32_t>(commands_.size());
    statements_.push_back(std::move(spec));
    commands_.push_back(std::move(command));
  }

  bool lower(const ObPLStmt &statement, int depth)
  {
    size_t value = 0;
    switch (statement.get_type()) {
      case PL_BLOCK:
        return block(&static_cast<const ObPLStmtBlock &>(statement), depth);
      case PL_VAR: {
        const auto &declaration = static_cast<const ObPLDeclareVarStmt &>(statement);
        if (declaration.get_default() != OB_INVALID_INDEX) {
          const size_t begin = statements_.size();
          const auto *expr = declaration.get_default_expr();
          const bool native = expression(expr, value);
          for (int64_t index = 0; index < declaration.get_index().count(); ++index) {
            const size_t slot = static_cast<size_t>(declaration.get_index(index));
            if (native) {
              emit(StatementOp::Assign, value, slot);
            } else if (!evaluate_sql_scalar(expr, declaration.get_default(), slot)) {
              return false;
            }
          }
          if (!native && declaration.get_index().count() > 1) {
            finish_warning_boundary(begin, statements_.size());
          }
        }
        return true;
      }
      case PL_ASSIGN: {
        const auto &assignment = static_cast<const ObPLAssignStmt &>(statement);
        for (int64_t index = 0; index < assignment.get_into().count(); ++index) {
          const auto *target = assignment.get_into_expr(index);
          if (target != nullptr && target->get_expr_type() == T_OP_GET_USER_VAR) {
            emit(StatementOp::ClearDiagnostics);
            break;
          }
        }
        const size_t begin = statements_.size();
        for (int64_t index = 0; index < assignment.get_into().count(); ++index) {
          const auto *source = assignment.get_value_expr(index);
          size_t slot = 0;
          if (assignment_slot(assignment.get_into_expr(index), source, slot)) {
            if (expression(source, value)) {
              emit(StatementOp::Assign, value, slot);
            } else if (trigger_body_ && slot >= row_start()) {
              if (!lower_trigger_assignment(assignment, index)) {
                return false;
              }
            } else if (!lower_session_arithmetic(source, assignment.get_value_index(index), slot)
                       && !evaluate_sql_scalar(source, assignment.get_value_index(index), slot)) {
              return false;
            }
          } else if (!lower_trigger_assignment(assignment, index) && !assign_session_variable(assignment, index)) {
            return false;
          }
        }
        if (assignment.get_into().count() > 1) {
          finish_warning_boundary(begin, statements_.size());
        }
        return true;
      }
      case PL_IF: {
        const auto &branch = static_cast<const ObPLIfStmt &>(statement);
        const size_t begin = statements_.size();
        std::vector<size_t> warning_requests;
        if (!control_expression(branch.get_cond_expr(), branch.get_cond(), value, &warning_requests)) {
          return false;
        }
        const size_t condition = emit(StatementOp::Branch, value);
        if (!block(branch.get_then(), depth)) {
          return false;
        }
        if (branch.get_else() == nullptr) {
          statements_[condition].destination = statements_.size();
        } else {
          const size_t jump = emit(StatementOp::Jump);
          statements_[condition].destination = statements_.size();
          if (!block(branch.get_else(), depth)) {
            return false;
          }
          statements_[jump].destination = statements_.size();
        }
        finish_compound_warnings(begin, warning_requests);
        return true;
      }
      case PL_CASE:
        return lower_case(static_cast<const ObPLCaseStmt &>(statement), depth);
      case PL_WHILE:
      case PL_REPEAT:
      case PL_LOOP:
        return loop(static_cast<const ObPLLoop &>(statement), depth);
      case PL_LEAVE:
      case PL_ITERATE:
        return loop_control(static_cast<const ObPLLoopControl &>(statement));
      case PL_RETURN: {
        const auto &return_statement = static_cast<const ObPLReturnStmt &>(statement);
        std::vector<size_t> warning_requests;
        if (return_statement.get_ret() == OB_INVALID_INDEX) {
          emit(StatementOp::ReturnVoid);
        } else if (control_expression(return_statement.get_ret_expr(), return_statement.get_ret(), value,
                                      &warning_requests)) {
          const size_t address = emit(StatementOp::Return, value);
          for (size_t request : warning_requests) {
            statements_[request].warning_scope_start = request;
            statements_[request].warning_boundary = address;
          }
        } else {
          return false;
        }
        return true;
      }
      case PL_SQL:
        return lower_sql(static_cast<const ObPLSqlStmt &>(statement));
      case PL_EXECUTE:
        return lower_dynamic_sql(static_cast<const ObPLExecuteStmt &>(statement));
      case PL_CALL:
        return lower_call(static_cast<const ObPLCallStmt &>(statement));
      case PL_INTERFACE:
        return lower_interface(static_cast<const ObPLInterfaceStmt &>(statement));
      case PL_SIGNAL:
        return lower_signal(static_cast<const ObPLSignalStmt &>(statement));
      case PL_OPEN:
        return lower_open(static_cast<const ObPLOpenStmt &>(statement));
      case PL_FETCH:
        return lower_fetch(static_cast<const ObPLFetchStmt &>(statement));
      case PL_CLOSE:
        return lower_close(static_cast<const ObPLCloseStmt &>(statement));
      case PL_CURSOR: {
        const auto &declaration = static_cast<const ObPLDeclareCursorStmt &>(statement);
        const auto *cursor = declaration.get_cursor();
        return cursor != nullptr
            && cursor_slot(cursor->get_index(), cursor->get_package_id(), cursor->get_routine_id());
      }
      case PL_DO: {
        const auto &evaluate = static_cast<const ObPLDoStmt &>(statement);
        const size_t begin = statements_.size();
        for (int64_t i = 0; i < evaluate.get_value().count(); ++i) {
          const auto *expr = evaluate.get_value_expr(i);
          if (expression(expr, value)) {
            emit(StatementOp::Evaluate, value);
          } else if (!evaluate_sql_scalar(expr, evaluate.get_value_index(i), std::nullopt)) {
            return false;
          }
        }
        if (evaluate.get_value().count() > 1) {
          finish_warning_boundary(begin, statements_.size());
        }
        return true;
      }
      case PL_COND:
      case PL_HANDLER:
        return true;
      default:
        return false;
    }
  }

  const ObPLFunction &function_;
  const ObSQLSessionInfo &session_;
  size_t session_read_slots_ = 0;
  const bool trigger_body_;
  std::vector<runtime::ExpressionSpec> expressions_;
  std::vector<runtime::StatementSpec> statements_;
  std::vector<NativeCommand> commands_;
  std::vector<NativeRowField> row_fields_;
  std::vector<Scope> scopes_;
  std::vector<HandlerBody> handler_bodies_;
  std::vector<ProtectedBlock> protections_;
  std::vector<runtime::HandlerSpec> handlers_;
  std::vector<runtime::SignalSpec> signals_;
  std::vector<runtime::ConditionSpec> raised_conditions_;
  size_t cursor_slots_ = 0;
  bool uses_sql_control_ = false;
  bool uses_signal_inputs_ = false;
  bool unsupported_warning_order_ = false;
};

} // namespace

NativeRoutine *prepare_native_routine(ObPLFunction &function, ObPLStmtBlock *body,
                                      const ObSQLSessionInfo &session)
{
  NativeLowering lowering(function, session);
  return lowering.prepare(function.get_allocator(), body);
}

} // namespace oceanbase::pl

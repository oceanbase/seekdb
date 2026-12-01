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

#include "ob_pl.h"
#include "ob_pl_exception_handling.h"
#include "ob_pl_stmt.h"
#include "rust/pl_runtime.h"
#include "sql/engine/expr/ob_expr_column_conv.h"
#include "sql/ob_spi.h"
#include "sql/resolver/expr/ob_raw_expr.h"

#include <utility>
#include <variant>
#include <vector>

namespace oceanbase::pl
{
using namespace common;
using namespace sql;

struct NativeBinding
{
  ObObjMeta meta_;
  ObAccuracy accuracy_;
};

struct NativeSql
{
  ObString text_;
  ObString prepared_text_;
  stmt::StmtType kind_;
  std::vector<ObDataType> output_types_;
};

struct NativeCall
{
  struct Output
  {
    int64_t argument_;
    int64_t slot_;
  };

  uint64_t routine_id_;
  std::vector<Output> outputs_;
};

struct NativeCommand
{
  std::variant<NativeSql, NativeCall> operation_;
  std::vector<NativeBinding> bind_types_;
};

struct NativeRoutine
{
  NativeRoutine(rust::Box<runtime::PreparedRoutine> &&program,
                rust::Vec<size_t> &&outputs,
                std::vector<NativeCommand> &&commands)
    : program_(std::move(program)), outputs_(std::move(outputs)), commands_(std::move(commands))
  {}

  rust::Box<runtime::PreparedRoutine> program_;
  rust::Vec<size_t> outputs_;
  std::vector<NativeCommand> commands_;
};

namespace
{

using runtime::ExpressionOp;
using runtime::StatementOp;

struct FrameGuard
{
  runtime::Runtime &runtime_;
  uint64_t frame_;

  ~FrameGuard() { runtime::cancel(runtime_, frame_); }
};

bool supported_slot_type(const ObPLDataType &type)
{
  return type.is_obj_type()
      && !type.is_pl_integer_type()
      && !type.get_not_null()
      && ob_is_int_tc(type.get_data_type()->get_obj_type());
}

uint8_t signed_width(ObObjType type)
{
  switch (type) {
    case ObTinyIntType: return 8;
    case ObSmallIntType: return 16;
    case ObMediumIntType: return 24;
    case ObInt32Type: return 32;
    case ObIntType: return 64;
    default: return 0;
  }
}

class NativeLowering
{
public:
  explicit NativeLowering(const ObPLFunction &function)
    : function_(function)
  {}

  NativeRoutine *prepare(ObIAllocator &allocator, ObPLStmtBlock *body)
  {
    const auto &variables = function_.get_variables();
    if (function_.get_proc_type() == STANDALONE_FUNCTION && !supported_slot_type(function_.get_ret_type())) {
      return nullptr;
    }
    for (int64_t slot = 0; slot < variables.count(); ++slot) {
      if (!supported_slot_type(variables.at(slot))) {
        LOG_TRACE("PL slot needs legacy type handling", K(slot), "type", variables.at(slot));
        return nullptr;
      }
    }
    if (!block(body, 0)) {
      return nullptr;
    }
    rust::Vec<size_t> outputs;
    for (int64_t slot = 0; slot < variables.count(); ++slot) {
      if (function_.get_out_args().has_member(slot)) {
        outputs.push_back(static_cast<size_t>(slot));
      }
    }

    auto program = runtime::prepare(
        {expressions_.data(), expressions_.size()}, {statements_.data(), statements_.size()},
        {outputs.data(), outputs.size()}, static_cast<size_t>(variables.count()));
    if (!program->is_valid()) {
      return nullptr;
    }
    return OB_NEWx(NativeRoutine, (&allocator), std::move(program), std::move(outputs), std::move(commands_));
  }

private:
  static constexpr int MAX_DEPTH = 64;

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
        if (!expression(statement.get_cond_expr(), value)) {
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
    if (type == PL_WHILE) {
      size_t condition = 0;
      if (!expression(static_cast<const ObPLWhileStmt &>(statement).get_cond_expr(), condition)) {
        return false;
      }
      emit(StatementOp::Branch, condition);
    }
    scopes_.push_back({&statement, true, {}, {}});
    if (!block(statement.get_body(), depth)) {
      return false;
    }
    size_t iterate_at = entry;
    if (type == PL_REPEAT) {
      size_t condition = 0;
      if (!expression(static_cast<const ObPLRepeatStmt &>(statement).get_cond_expr(), condition)) {
        return false;
      }
      iterate_at = emit(StatementOp::Branch, condition, entry);
    } else {
      emit(StatementOp::Jump, 0, entry);
    }
    if (type == PL_WHILE) {
      statements_[entry].destination = statements_.size();
    }
    end_scope(iterate_at);
    return true;
  }

  bool lower_case(const ObPLCaseStmt &statement, int depth)
  {
    if (statement.get_case_expr() != OB_INVALID_INDEX && statement.get_case_var() != OB_INVALID_INDEX) {
      size_t value = 0;
      if (!expression(statement.get_expr(statement.get_case_expr()), value)) {
        return false;
      }
      emit(StatementOp::Assign, value, static_cast<size_t>(statement.get_case_var()));
    }

    std::vector<size_t> completed;
    const auto &branches = statement.get_when_clauses();
    for (int64_t i = 0; i < branches.count(); ++i) {
      const auto &branch = branches.at(i);
      size_t value = 0;
      if (!expression(statement.get_expr(branch.expr_), value)) {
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
    return true;
  }

  bool expression(const ObRawExpr *expr, size_t &root, int depth = 0)
  {
    if (expr == nullptr || depth >= MAX_DEPTH) {
      return false;
    }
    runtime::ExpressionSpec spec{};
    if (expr->is_const_raw_expr()) {
      const auto &value = static_cast<const ObConstRawExpr *>(expr)->get_value();
      if (value.is_unknown()) {
        spec.op = ExpressionOp::Input;
        if (!local_slot(expr, spec.input)) {
          return false;
        }
      } else if (value.is_null()) {
        spec.op = ExpressionOp::Constant;
        spec.value.kind = runtime::ScalarKind::Null;
      } else if (value.is_signed_integer()) {
        spec.op = ExpressionOp::Constant;
        spec.value.kind = runtime::ScalarKind::Signed;
        spec.value.signed_value = value.get_int();
      } else {
        return false;
      }
    } else if (T_FUN_COLUMN_CONV == expr->get_expr_type()
               || T_FUN_SYS_CAST == expr->get_expr_type()) {
      const bool column_conversion = T_FUN_COLUMN_CONV == expr->get_expr_type();
      const int64_t input = column_conversion
          ? static_cast<int64_t>(ObExprColumnConv::VALUE_EXPR) : 0;
      const uint8_t width = signed_width(expr->get_data_type());
      if (expr->get_param_count() <= input || width == 0
          || (!column_conversion && width != 64)) {
        return false;
      }
      const ObRawExpr *child = expr->get_param_expr(input);
      if (column_conversion && child != nullptr && child->get_expr_type() == T_FUN_SYS_CAST
          && child->has_flag(IS_OP_OPERAND_IMPLICIT_CAST) && child->get_param_count() > 0
          && child->get_data_type() == expr->get_data_type()) {
        child = child->get_param_expr(0);
      }
      size_t operand = 0;
      if (child == nullptr
          || (!ob_is_int_tc(child->get_data_type()) && child->get_data_type() != ObNullType)
          || !expression(child, operand, depth + 1)) {
        LOG_TRACE("PL cast needs legacy evaluation", "target_type", expr->get_data_type());
        return false;
      }
      if (width == 64) {
        root = operand;
        return true;
      }
      spec.op = ExpressionOp::CastSigned;
      spec.operands.push_back(operand);
      spec.signed_width = width;
      spec.strict = is_strict_mode(function_.get_exec_env().get_sql_mode());
    } else {
      if (!expression_op(*expr, spec.op)) {
        LOG_TRACE("PL operator needs legacy evaluation", "item_type", expr->get_expr_type(),
            "result_type", expr->get_data_type());
        return false;
      }
      for (int64_t index = 0; index < expr->get_param_count(); ++index) {
        const ObRawExpr *operand = expr->get_param_expr(index);
        size_t child = 0;
        if (operand == nullptr
            || (!ob_is_int_tc(operand->get_data_type()) && operand->get_data_type() != ObNullType)
            || !expression(operand, child, depth + 1)) {
          return false;
        }
        spec.operands.push_back(child);
      }
    }
    root = expressions_.size();
    expressions_.push_back(std::move(spec));
    return true;
  }

  static bool expression_op(const ObRawExpr &expr, ExpressionOp &op)
  {
    const bool signed_result = expr.get_data_type() == ObIntType && expr.get_param_count() == 2;
    switch (expr.get_expr_type()) {
      case T_OP_ADD: op = ExpressionOp::AddSigned; return signed_result;
      case T_OP_MINUS: op = ExpressionOp::SubSigned; return signed_result;
      case T_OP_MUL: op = ExpressionOp::MulSigned; return signed_result;
      case T_OP_EQ: op = ExpressionOp::Eq; return true;
      case T_OP_NE: op = ExpressionOp::Ne; return true;
      case T_OP_LT: op = ExpressionOp::Lt; return true;
      case T_OP_LE: op = ExpressionOp::Le; return true;
      case T_OP_GT: op = ExpressionOp::Gt; return true;
      case T_OP_GE: op = ExpressionOp::Ge; return true;
      case T_OP_NSEQ: op = ExpressionOp::NullSafeEq; return true;
      case T_OP_AND: op = ExpressionOp::And; return true;
      case T_OP_OR: op = ExpressionOp::Or; return true;
      case T_OP_NOT: op = ExpressionOp::Not; return true;
      case T_OP_BOOL: op = ExpressionOp::Truth; return true;
      default: return false;
    }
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
    if (depth >= MAX_DEPTH
        || const_cast<ObPLStmtBlock *>(body)->get_eh() != nullptr) {
      return false;
    }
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
    return true;
  }

  bool lower_sql(const ObPLSqlStmt &statement)
  {
    const auto kind = statement.get_stmt_type();
    const bool select_into = kind == stmt::T_SELECT && statement.get_into().count() == 1;
    const bool dml = statement.get_into().empty()
        && (kind == stmt::T_INSERT || kind == stmt::T_UPDATE || kind == stmt::T_DELETE);
    if ((!select_into && !dml) || statement.is_type_record() || statement.is_for_update()
        || commands_.size() >= UINT32_MAX
        || statement.get_into().count() != statement.get_data_type().count()) {
      return false;
    }
    NativeCommand command{NativeSql{
        statement.get_sql(), statement.get_ps_sql(), kind, {}}, {}};
    auto &sql = std::get<NativeSql>(command.operation_);
    runtime::StatementSpec spec{};
    for (int64_t index = 0; index < statement.get_params().count(); ++index) {
      if (!bind(statement.get_expr(statement.get_params().at(index)), command, spec)) {
        return false;
      }
    }
    for (int64_t index = 0; index < statement.get_into().count(); ++index) {
      size_t slot = 0;
      const auto &type = statement.get_data_type(index);
      if (!ob_is_int_tc(type.get_obj_type())
          || !local_slot(statement.get_expr(statement.get_into(index)), slot)) {
        return false;
      }
      spec.outputs.push_back(slot);
      sql.output_types_.push_back(type);
    }
    emit_command(std::move(command), std::move(spec));
    return true;
  }

  bool lower_call(const ObPLCallStmt &statement)
  {
    if (statement.get_package_id() != OB_INVALID_ID || !statement.get_subprogram_path().empty()
        || statement.get_is_object_udf() || commands_.size() >= UINT32_MAX) {
      return false;
    }
    NativeCommand command{NativeCall{static_cast<uint64_t>(statement.get_proc_id()), {}}, {}};
    auto &call = std::get<NativeCall>(command.operation_);
    runtime::StatementSpec spec{};
    for (int64_t index = 0; index < statement.get_params().count(); ++index) {
      if (statement.is_pure_out(index)) {
        runtime::ExpressionSpec empty{};
        empty.op = ExpressionOp::Constant;
        empty.value.kind = runtime::ScalarKind::Null;
        spec.bindings.push_back(expressions_.size());
        expressions_.push_back(std::move(empty));
        command.bind_types_.emplace_back();
      } else {
        const ObRawExpr *expr = statement.get_param_expr(index);
        if (!safe_call_input(expr) || !bind(expr, command, spec)) {
          return false;
        }
      }
      if (statement.is_out(index)) {
        const int64_t slot = statement.get_out_index(index);
        if (slot < 0 || slot >= function_.get_variables().count()) {
          return false;
        }
        spec.outputs.push_back(static_cast<size_t>(slot));
        call.outputs_.push_back({index, slot});
      }
    }
    emit_command(std::move(command), std::move(spec));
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
    const uint8_t width = signed_width(expr->get_data_type());
    return child != nullptr && width != 0 && width >= signed_width(child->get_data_type())
        && safe_call_input(child, depth + 1);
  }

  bool bind(const ObRawExpr *expr, NativeCommand &command, runtime::StatementSpec &spec)
  {
    size_t value = 0;
    if (expr == nullptr || (!ob_is_int_tc(expr->get_data_type()) && expr->get_data_type() != ObNullType)
        || !expression(expr, value)) {
      return false;
    }
    spec.bindings.push_back(value);
    command.bind_types_.push_back({
        expr->get_result_type().get_obj_meta(), expr->get_result_type().get_accuracy()});
    return true;
  }

  void emit_command(NativeCommand &&command, runtime::StatementSpec &&spec)
  {
    spec.op = StatementOp::Sql;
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
          if (!expression(declaration.get_default_expr(), value)) {
            return false;
          }
          for (int64_t index = 0; index < declaration.get_index().count(); ++index) {
            emit(StatementOp::Assign, value, static_cast<size_t>(declaration.get_index(index)));
          }
        }
        return true;
      }
      case PL_ASSIGN: {
        const auto &assignment = static_cast<const ObPLAssignStmt &>(statement);
        for (int64_t index = 0; index < assignment.get_into().count(); ++index) {
          size_t slot = 0;
          if (!local_slot(assignment.get_into_expr(index), slot)
              || !expression(assignment.get_value_expr(index), value)) {
            return false;
          }
          emit(StatementOp::Assign, value, slot);
        }
        return true;
      }
      case PL_IF: {
        const auto &branch = static_cast<const ObPLIfStmt &>(statement);
        if (!expression(branch.get_cond_expr(), value)) {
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
        if (return_statement.get_ret() == OB_INVALID_INDEX) {
          emit(StatementOp::ReturnVoid);
        } else if (expression(return_statement.get_ret_expr(), value)) {
          emit(StatementOp::Return, value);
        } else {
          return false;
        }
        return true;
      }
      case PL_SQL:
        return lower_sql(static_cast<const ObPLSqlStmt &>(statement));
      case PL_CALL:
        return lower_call(static_cast<const ObPLCallStmt &>(statement));
      default:
        return false;
    }
  }

  const ObPLFunction &function_;
  std::vector<runtime::ExpressionSpec> expressions_;
  std::vector<runtime::StatementSpec> statements_;
  std::vector<NativeCommand> commands_;
  std::vector<Scope> scopes_;
};

bool read_scalar(const ObObj &object, runtime::Scalar &value)
{
  if (object.is_null()) {
    value.kind = runtime::ScalarKind::Null;
  } else if (object.is_signed_integer()) {
    value.kind = runtime::ScalarKind::Signed;
    value.signed_value = object.get_int();
  } else {
    return false;
  }
  return true;
}

int write_scalar(const runtime::Scalar &value, ObObjType type, ObObj &target)
{
  if (value.kind == runtime::ScalarKind::Signed && ob_is_int_tc(type)) {
    target.set_int(type, value.signed_value);
  } else if (value.kind == runtime::ScalarKind::Null) {
    target.set_null();
  } else {
    return OB_ERR_UNEXPECTED;
  }
  return OB_SUCCESS;
}

int invoke_routine(ObPLExecCtx &ctx, const NativeCall &routine, ParamStore &args, ParamStore &outputs)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObObjParam *, 4> argv;
  ob_reset_tsi_warning_buffer();
  for (int64_t i = 0; OB_SUCC(ret) && i < args.count(); ++i) {
    OZ (argv.push_back(&args.at(i)));
  }
  OZ (SMART_CALL(ObPL::execute_proc(ctx, OB_INVALID_ID, routine.routine_id_, nullptr, 0, 0,
      argv.count(), argv.empty() ? nullptr : &argv.at(0))));
  for (const auto &output : routine.outputs_) {
    ObObjParam param;
    OZ (ObSPIService::spi_convert_objparam(&ctx, &args.at(output.argument_), output.slot_, &param, false));
    OZ (outputs.push_back(param));
  }
  return ret;
}

bool sql_completion(int code)
{
  if (code == OB_SUCCESS) {
    return false;
  }
  const char *state = ob_sqlstate(code);
  if (code == OB_ERR_SIGNAL_EXCEPTION) {
    if (const auto *warnings = ob_get_tsi_warning_buffer(); warnings != nullptr) {
      state = warnings->get_sql_state();
    }
  }
  const auto condition = ObPLEH::eh_classify_exception(state);
  return condition == NOT_FOUND || condition == SQL_WARNING;
}

} // namespace

ObPLFunction::~ObPLFunction()
{
  if (native_routine_ != nullptr) {
    native_routine_->~NativeRoutine();
  }
}

void ObPLFunction::set_ast(ObPLFunctionAST *ast)
{
  ast_ = ast;
  if (native_routine_ == nullptr && ast != nullptr
      && (get_proc_type() == STANDALONE_PROCEDURE || get_proc_type() == STANDALONE_FUNCTION)) {
    NativeLowering lowering(*this);
    native_routine_ = lowering.prepare(get_allocator(), ast->get_body());
    LOG_TRACE("prepared native PL routine", "routine", get_function_name(),
        "prepared", native_routine_ != nullptr);
  }
}

runtime::Runtime &ObPLContext::native_runtime()
{
  if (native_runtime_ == nullptr) {
    native_runtime_ = runtime::new_runtime().into_raw();
  }
  return *native_runtime_;
}

void ObPLContext::reset_native_runtime()
{
  auto owner = rust::Box<runtime::Runtime>::from_raw(native_runtime_);
  native_runtime_ = nullptr;
}

int ObPLExecState::execute_native(bool &used)
{
  int ret = OB_SUCCESS;
  used = false;
  const NativeRoutine *routine = get_function().get_native_routine();
  ObPLExecCtx &ctx = get_exec_ctx();
  if (routine == nullptr || ctx.params_ == nullptr
      || ctx.params_->count() != get_function().get_variables().count()) {
    return ret;
  }

  rust::Vec<runtime::Scalar> inputs;
  for (int64_t slot = 0; slot < ctx.params_->count(); ++slot) {
    runtime::Scalar value{};
    if (!read_scalar(ctx.params_->at(slot), value)) {
      return ret;
    }
    inputs.push_back(std::move(value));
  }

  used = true;
  ObPLContext *session_pl = ctx.exec_ctx_->get_my_session()->get_pl_context();
  if (session_pl == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  auto &executor = session_pl->native_runtime();
  const uint64_t frame = runtime::enter(executor, *routine->program_, std::move(inputs));
  if (frame == 0) {
    return OB_ERR_UNEXPECTED;
  }
  const FrameGuard frame_guard{executor, frame};

  using Kind = runtime::StepKind;
  constexpr size_t STEP_BUDGET = 10000;
  ret = ObSPIService::spi_check_early_exit(&ctx);
  auto result = ret == OB_SUCCESS ? runtime::step(executor, frame, STEP_BUDGET)
                                  : runtime::cancel(executor, frame);
  size_t sql_requests = 0;
  while (ret == OB_SUCCESS && (result.kind == Kind::CheckStatus || result.kind == Kind::Sql)) {
    if (result.kind == Kind::CheckStatus) {
      ret = ObSPIService::spi_check_early_exit(&ctx);
      result = ret == OB_SUCCESS ? runtime::step(executor, frame, STEP_BUDGET)
                                 : runtime::cancel(executor, frame);
    } else if (result.command >= routine->commands_.size()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const NativeCommand &command = routine->commands_[result.command];
      if (result.values.size() != command.bind_types_.size()) {
        ret = OB_ERR_UNEXPECTED;
      }
      ObArenaAllocator bind_allocator("PlSqlBind", OB_MALLOC_NORMAL_BLOCK_SIZE);
      ParamStore bindings{ObWrapperAllocator(bind_allocator)};
      for (size_t index = 0; OB_SUCC(ret) && index < result.values.size(); ++index) {
        ObObjParam binding;
        OZ (write_scalar(result.values[index], command.bind_types_[index].meta_.get_type(), binding));
        OX (binding.set_param_meta(command.bind_types_[index].meta_));
        OX (binding.set_accuracy(command.bind_types_[index].accuracy_));
        OX (binding.set_need_to_check_type(true));
        OZ (bindings.push_back(binding));
      }
      if (OB_SUCC(ret)) {
        ++sql_requests;
        runtime::SqlFailure failure{};
        ParamStore values{ObWrapperAllocator(bind_allocator)};
        if (const auto *sql = std::get_if<NativeSql>(&command.operation_); sql != nullptr) {
          failure.error_code = ObSPIService::execute_bound_sql(
              ctx, sql->text_, sql->prepared_text_, sql->kind_, bindings,
              sql->output_types_.data(), static_cast<int64_t>(sql->output_types_.size()), values);
          failure.leave_outputs_unchanged = sql_completion(failure.error_code);
        } else {
          failure.error_code = invoke_routine(
              ctx, std::get<NativeCall>(command.operation_), bindings, values);
        }
        rust::Vec<runtime::Scalar> outputs;
        for (int64_t index = 0; failure.error_code == OB_SUCCESS && OB_SUCC(ret) && index < values.count(); ++index) {
          runtime::Scalar value{};
          if (read_scalar(values.at(index), value)) {
            outputs.push_back(std::move(value));
          } else {
            ret = OB_ERR_UNEXPECTED;
          }
        }
        if (OB_SUCC(ret)) {
          result = runtime::resume(executor, frame, result.ordinal,
              std::move(outputs), std::move(failure));
        }
      }
    }
  }

  if (ret == OB_SUCCESS) {
    switch (result.kind) {
      case Kind::FellThrough:
      case Kind::ReturnVoid:
      case Kind::ReturnValue:
        if (result.values.size() != routine->outputs_.size()) {
          ret = OB_ERR_UNEXPECTED;
        } else if (result.kind != Kind::ReturnValue && get_function().is_function()) {
          ret = OB_ER_SP_NORETURNEND;
        } else {
          if (result.kind == Kind::ReturnValue && ctx.result_ != nullptr) {
            ret = write_scalar(result.returned,
                get_function().get_ret_type().get_data_type()->get_obj_type(), *ctx.result_);
          }
          for (size_t i = 0; OB_SUCC(ret) && i < result.values.size(); ++i) {
            const size_t slot = routine->outputs_[i];
            ObObjParam &target = ctx.params_->at(slot);
            OZ (write_scalar(result.values[i],
                get_function().get_variables().at(slot).get_data_type()->get_obj_type(), target));
            OX (target.set_param_meta());
          }
        }
        break;
      case Kind::SqlError:
        ret = result.error_code;
        break;
      case Kind::IntegerOutOfRange:
        ret = OB_DATA_OUT_OF_RANGE;
        break;
      case Kind::Overflow: {
        char expression[80];
        int64_t position = 0;
        databuff_printf(expression, sizeof(expression), position, "'(%" PRId64 " %c %" PRId64 ")'",
            result.overflow_left, result.overflow_op, result.overflow_right);
        ret = OB_OPERATE_OVERFLOW;
        LOG_USER_ERROR(OB_OPERATE_OVERFLOW, "BIGINT", expression);
        break;
      }
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  LOG_TRACE("executed native PL routine", K(ret), K(frame), K(sql_requests),
      "routine", get_function().get_function_name());
  return ret;
}

} // namespace oceanbase::pl

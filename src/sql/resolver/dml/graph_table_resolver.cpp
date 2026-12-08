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

#include <vector>
#include <new>
#include <initializer_list>

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/dml/ob_dml_resolver.h"
#include "sql/resolver/dml/ob_select_stmt.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/session/ob_sql_session_info.h"
#include "share/schema/graph_schema.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_column_schema.h"
#include "sql/engine/graph/graph_path_spec.h"

namespace oceanbase
{
using namespace common;
using namespace share::schema;
namespace sql
{
namespace
{
using GraphNode = const peg::Node;

ObString graph_node_name(const peg::Node &node)
{
  const auto text = node.text();
  return ObString(static_cast<int32_t>(text.size()), reinterpret_cast<const char *>(text.data()));
}

GraphNode *graph_optional(const peg::Node &node)
{
  return node.kind() == peg::NodeKind::Missing ? nullptr : &node;
}

rust::Slice<const peg::Node> graph_children(const peg::Node &node)
{
  return peg::build_children(node);
}

GraphNode *graph_child(const peg::Node &node, size_t index)
{
  const auto children = graph_children(node);
  return index < children.size() ? graph_optional(children[index]) : nullptr;
}

GraphNode &graph_unparenthesized(GraphNode &node)
{
  GraphNode *expression = &node;
  while (expression->kind() == peg::NodeKind::Parenthesized) {
    expression = &peg::parenthesized_expression(*expression);
  }
  return *expression;
}

GraphNode *graph_column_qualifier(const peg::Node &node)
{
  const auto parts = peg::name_parts(node);
  return parts.size() == 2 ? &parts[0] : nullptr;
}

GraphNode *graph_column_name(const peg::Node &node)
{
  const auto parts = peg::name_parts(node);
  return parts.empty() ? nullptr : &parts[parts.size() - 1];
}

bool graph_qualified_column(const peg::Node &node)
{
  return node.kind() == peg::NodeKind::Column && !peg::name_is_wildcard(node)
      && peg::name_parts(node).size() == 2;
}

bool graph_aggregate(const peg::Node &node)
{
  using K = peg::NodeKind;
  switch (node.kind()) {
    case K::Count: case K::Sum: case K::Min: case K::Max: case K::Avg:
    case K::JsonArrayAgg: case K::JsonObjectAgg: case K::Grouping:
    case K::Stddev: case K::StddevPop: case K::StddevSamp:
    case K::Variance: case K::VarPop: case K::VarSamp:
    case K::BitAnd: case K::BitOr: case K::BitXor: case K::GroupConcat:
    case K::ArrayAgg: case K::PercentileCont: case K::ApproxCountDistinct:
    case K::ApproxCountDistinctSynopsis: case K::ApproxCountDistinctSynopsisMerge:
    case K::SumOpnsize: case K::Mvt: case K::TopFreHist: case K::HybridHist: return true;
    default: return false;
  }
}

struct GraphBinding
{
  const GraphElement *element_ = nullptr;
  const ObTableSchema *table_ = nullptr;
  GraphNode *variable_ = nullptr;
  TO_STRING_KV(KP_(element), KP_(table), KP_(variable));
};

struct GraphNodeRef
{
  GraphNode *node_ = nullptr;
  TO_STRING_KV(KP_(node));
};

// Own the actual Rust PEG nodes. Every operation emits a complete immutable
// syntax value; C++ never owns a second syntax tree or writes Rust children.
class GraphRelationBuilder final
{
public:
  GraphRelationBuilder(ObIAllocator &, const ObString &database_name)
      : database_name_(database_name), error_(OB_SUCCESS) {}
  template <typename F> GraphNode *emit(F &&function)
  {
    if (error_ != OB_SUCCESS) { return nullptr; }
    try {
      owned_.push_back(function());
      return &*owned_.back();
    } catch (const rust::Error &) {
      error_ = OB_ERR_UNEXPECTED;
      return nullptr;
    } catch (const std::bad_alloc &) {
      error_ = OB_ALLOCATE_MEMORY_FAILED;
      return nullptr;
    }
  }
  static rust::Slice<const uint8_t> bytes(const ObString &text)
  { return {reinterpret_cast<const uint8_t *>(text.ptr()), static_cast<size_t>(text.length())}; }
  GraphNode *missing() { return emit([] { return peg::build_missing(); }); }
  GraphNode *identifier(const ObString &name)
  { return emit([&] { return peg::build_identifier(bytes(name), false); }); }
  GraphNode *internal_identifier(const char *prefix, int64_t group, int64_t index)
  {
    char buffer[OB_MAX_COLUMN_NAME_BUF_LENGTH] = {};
    const int length = snprintf(buffer, sizeof(buffer), "%s%ld_%ld", prefix, group, index);
    if (length <= 0 || length >= sizeof(buffer)) { set_error(OB_ERR_UNEXPECTED); return nullptr; }
    return identifier(ObString(length, buffer));
  }
  GraphNode *integer(int64_t value)
  { return emit([&] { return peg::build_integer(value); }); }
  GraphNode *null_value() { return emit([] { return peg::build_null(); }); }
  GraphNode *false_value() { return emit([] { return peg::build_boolean(false); }); }
  GraphNode *string(const ObString &value)
  { return emit([&] { return peg::build_bytes(bytes(value)); }); }
  GraphNode *clone(const peg::Node &source)
  { return emit([&] { return peg::build_clone(source); }); }
  GraphNode *function(const char *name, const ObIArray<GraphNodeRef> &arguments)
  {
    return emit([&] {
      auto list = peg::build_list();
      for (int64_t i = 0; i < arguments.count(); ++i) { peg::build_list_push(*list, *arguments.at(i).node_); }
      return peg::build_call(bytes(ObString::make_string(name)), *list);
    });
  }
  GraphNode *column(const GraphBinding &binding, uint64_t id)
  {
    const auto *column = binding.table_->get_column_schema(id);
    if (column == nullptr) { set_error(OB_ERR_UNEXPECTED); return nullptr; }
    return this->column(binding.variable_, column->get_column_name_str());
  }
  GraphNode *column(GraphNode *variable, const ObString &name)
  {
    GraphNode *column_name = identifier(name);
    if (variable == nullptr || column_name == nullptr) { return nullptr; }
    return emit([&] { return peg::build_column(*variable, *column_name); });
  }
  GraphNode *project(GraphNode *expression, GraphNode *alias)
  {
    if (alias == nullptr) { alias = missing(); }
    if (expression == nullptr || alias == nullptr) { return nullptr; }
    return emit([&] { return peg::build_projection(*expression, *alias); });
  }
  GraphNode *binary(peg::BinaryOperator op, GraphNode *left, GraphNode *right)
  {
    if (left == nullptr || right == nullptr) { set_error(OB_ERR_UNEXPECTED); return nullptr; }
    return emit([&] { return peg::build_binary(op, *left, *right); });
  }
  GraphNode *choose(GraphNode *condition, GraphNode *yes, GraphNode *no)
  {
    ObArray<GraphNodeRef> arguments;
    int ret = OB_SUCCESS;
    if (OB_FAIL(arguments.push_back({condition})) || OB_FAIL(arguments.push_back({yes}))
        || OB_FAIL(arguments.push_back({no}))) { set_error(ret); }
    return function("if", arguments);
  }
  GraphNode *join(GraphNode *left, GraphNode *right, GraphNode *condition, bool outer = false)
  {
    if (condition == nullptr) { condition = missing(); }
    if (left == nullptr || right == nullptr || condition == nullptr) { return nullptr; }
    return emit([&] { return peg::build_join(outer ? peg::JoinKind::Left : peg::JoinKind::Inner,
                                            *left, *right, *condition); });
  }
  void append_condition(GraphNode *condition, GraphNode *&where)
  { if (condition != nullptr) { where = where == nullptr ? condition : binary(peg::BinaryOperator::LogicalAnd, where, condition); } }
  GraphNode *relation(const GraphBinding &binding, const ObString *index_name = nullptr)
  {
    auto *database = identifier(database_name_);
    auto *name = identifier(binding.table_->get_table_name_str());
    auto *index = index_name == nullptr || index_name->empty() ? missing() : identifier(*index_name);
    if (error() != OB_SUCCESS) { return nullptr; }
    return emit([&] { return peg::build_relation(*database, *name, *binding.variable_, *index); });
  }
  GraphNode *relation(const ObString &name, GraphNode *variable)
  {
    auto *absent = missing(); auto *table = identifier(name);
    if (error() != OB_SUCCESS) { return nullptr; }
    return emit([&] { return peg::build_relation(*absent, *table, *variable, *absent); });
  }
  GraphNode *derived(GraphNode *query, GraphNode *alias)
  {
    if (query == nullptr || alias == nullptr) { return nullptr; }
    return emit([&] { return peg::build_derived(*query, *alias); });
  }
  GraphNode *list(peg::NodeKind kind, const ObIArray<GraphNodeRef> &nodes)
  {
    return emit([&] {
      auto list = peg::build_list();
      for (int64_t i = 0; i < nodes.count(); ++i) {
        auto *node = nodes.at(i).node_;
        if (node == nullptr) { node = missing(); }
        if (node == nullptr) { throw std::bad_alloc(); }
        peg::build_list_push(*list, *node);
      }
      switch (kind) {
        case peg::NodeKind::ProjectList: return peg::build_project_list(*list);
        case peg::NodeKind::FromList: return peg::build_source_list(*list);
        case peg::NodeKind::ExprList: return peg::build_expression_list(*list);
        default: return peg::build_cte_list(*list, true);
      }
    });
  }
  GraphNode *list(peg::NodeKind kind, std::initializer_list<GraphNode *> nodes = {})
  {
    ObArray<GraphNodeRef> items;
    for (auto *node : nodes) { int ret = items.push_back({node}); if (ret != OB_SUCCESS) { set_error(ret); } }
    return list(kind, items);
  }
  GraphNode *list_set(GraphNode *source, int64_t index, GraphNode *value)
  {
    if (source == nullptr) { return nullptr; }
    ObArray<GraphNodeRef> items;
    const auto children = graph_children(*source);
    const int64_t count = MAX(static_cast<int64_t>(children.size()), index + 1);
    for (int64_t i = 0; i < count; ++i) {
      int ret = items.push_back({i == index ? value : i < children.size() ? &children[i] : nullptr});
      if (ret != OB_SUCCESS) { set_error(ret); }
    }
    return list(source->kind(), items);
  }
  GraphNode *select(GraphNode *projects = nullptr, GraphNode *sources = nullptr,
                    GraphNode *filter = nullptr, GraphNode *ctes = nullptr, GraphNode *set = nullptr, bool serial = false)
  {
    return emit([&] {
      auto query = peg::build_query();
      auto copy_list = [&](GraphNode *node) {
        auto list = peg::build_list();
        if (node != nullptr) { for (const auto &child : graph_children(*node)) { peg::build_list_push(*list, child); } }
        return list;
      };
      if (projects != nullptr) { auto list = copy_list(projects); peg::build_query_projects(*query, *list); }
      if (sources != nullptr) { auto list = copy_list(sources); peg::build_query_sources(*query, *list); }
      if (filter != nullptr) { peg::build_query_filter(*query, *filter); }
      if (ctes != nullptr) { auto list = copy_list(ctes); peg::build_query_ctes(*query, *list, true); }
      if (set != nullptr) { peg::build_query_set(*query, *set); }
      if (serial) { peg::build_query_serial(*query); }
      return peg::build_select(std::move(query));
    });
  }
  GraphNode *query_list(const peg::Node &query, peg::NodeKind kind)
  {
    for (const auto &node : graph_children(query)) { if (node.kind() == kind) { return &node; } }
    return nullptr;
  }
  GraphNode *with(GraphNode *query, peg::NodeKind field, GraphNode *value)
  {
    if (query == nullptr) { return nullptr; }
    auto *projects = query_list(*query, peg::NodeKind::ProjectList);
    auto *sources = query_list(*query, peg::NodeKind::FromList);
    auto *filter = peg::query_has_filter(*query) ? &peg::query_filter(*query) : nullptr;
    auto *ctes = query_list(*query, peg::NodeKind::WithClause);
    GraphNode *set = nullptr;
    for (const auto &child : graph_children(*query)) {
      if (child.kind() == peg::NodeKind::UnionAll || child.kind() == peg::NodeKind::GraphFeedbackLoop) { set = &child; }
    }
    switch (field) {
      case peg::NodeKind::ProjectList: projects = value; break;
      case peg::NodeKind::FromList: sources = value; break;
      case peg::NodeKind::Where: filter = value; break;
      case peg::NodeKind::WithClause: ctes = value; break;
      default: set = value; break;
    }
    bool serial = false;
    for (const auto &hint : peg::query_hints(*query)) {
      serial = serial || hint.kind() == peg::NodeKind::NoParallel;
    }
    return select(projects, sources, filter, ctes, set, serial);
  }
  void force_serial(GraphNode *&query)
  {
    if (query == nullptr) { return; }
    query = emit([&] {
      auto parts = peg::build_query();
      auto copy = [&](rust::Slice<const peg::Node> nodes) {
        auto list = peg::build_list();
        for (const auto &node : nodes) { peg::build_list_push(*list, node); }
        return list;
      };
      auto projections = copy(peg::query_projection(*query));
      auto sources = copy(peg::query_sources(*query));
      auto ctes = copy(peg::query_ctes(*query));
      peg::build_query_projects(*parts, *projections);
      peg::build_query_sources(*parts, *sources);
      peg::build_query_ctes(*parts, *ctes, peg::query_recursive(*query));
      if (peg::query_has_filter(*query)) { peg::build_query_filter(*parts, peg::query_filter(*query)); }
      for (const auto &child : graph_children(*query)) {
        if (child.kind() == peg::NodeKind::UnionAll || child.kind() == peg::NodeKind::GraphFeedbackLoop) {
          peg::build_query_set(*parts, child);
        }
      }
      peg::build_query_serial(*parts);
      return peg::build_select(std::move(parts));
    });
  }
  GraphNode *union_all(const ObIArray<GraphNodeRef> &branches)
  {
    return emit([&] {
      auto list = peg::build_list();
      for (int64_t i = 0; i < branches.count(); ++i) { peg::build_list_push(*list, *branches.at(i).node_); }
      return peg::build_union_all(*list);
    });
  }
  GraphNode *feedback(GraphNode *anchor, GraphNode *step, const GraphPathDesc &desc)
  {
    if (anchor == nullptr || step == nullptr) { return nullptr; }
    return emit([&] { return peg::build_feedback(*anchor, *step, peg::FeedbackSyntax{
        static_cast<uint16_t>(desc.lower_bound_), static_cast<uint16_t>(desc.upper_bound_),
        static_cast<uint8_t>(desc.direction_), static_cast<uint8_t>(desc.path_mode_)}); });
  }
  GraphNode *cte(GraphNode *name, const ObIArray<GraphNodeRef> &columns, GraphNode *query)
  {
    if (name == nullptr || query == nullptr) { return nullptr; }
    return emit([&] {
      auto list = peg::build_list();
      for (int64_t i = 0; i < columns.count(); ++i) { peg::build_list_push(*list, *columns.at(i).node_); }
      return peg::build_cte(*name, *list, *query);
    });
  }
  GraphNode *rank(const ObIArray<GraphNodeRef> &order, GraphNode *partition, bool dense)
  {
    return emit([&] {
      auto ordering = peg::build_list(); auto partitions = peg::build_list();
      for (int64_t i = 0; i < order.count(); ++i) { peg::build_list_push(*ordering, *order.at(i).node_); }
      if (partition != nullptr) {
        if (partition->kind() == peg::NodeKind::ExprList) {
          for (const auto &key : graph_children(*partition)) { peg::build_list_push(*partitions, key); }
        } else { peg::build_list_push(*partitions, *partition); }
      }
      return peg::build_rank(dense, *partitions, *ordering);
    });
  }
  GraphNode *rebuild(const peg::Node &source, const ObIArray<GraphNodeRef> &children)
  {
    return emit([&] {
      auto list = peg::build_list();
      for (int64_t i = 0; i < children.count(); ++i) { peg::build_list_push(*list, *children.at(i).node_); }
      return peg::build_rebuild(source, *list);
    });
  }
  GraphNode *rewrite(const peg::Node &source, const ObIArray<GraphNodeRef> &from,
                      const ObIArray<GraphNodeRef> &to)
  {
    return emit([&] {
      auto substitutions = peg::build_substitutions();
      for (int64_t i = 0; i < from.count(); ++i) { peg::build_substitute(*substitutions, *from.at(i).node_, *to.at(i).node_); }
      return peg::build_rewrite(source, *substitutions);
    });
  }
  void set_error(int error) { if (error_ == OB_SUCCESS) { error_ = error; } }
  int error() const { return error_; }
private:
  ObString database_name_;
  int error_;
  std::vector<rust::Box<peg::Node>> owned_;
};

// Pick only a readable, visible ordinary index whose user-declared key starts
// with every typed source/destination column in graph-mapping order.
int find_adjacency_index(const GraphBinding &edge,
                         GraphPathDirection direction,
                         bool need_edge_identity,
                         ObSchemaGetterGuard &schema_guard,
                         ObString &index_name)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObAuxTableMetaInfo, 8> index_infos;
  const bool reverse = direction == GraphPathDirection::INCOMING;
  const uint64_t *columns = reverse ? edge.element_->destination_columns_
                                    : edge.element_->source_columns_;
  const int64_t column_count = reverse ? edge.element_->destination_key_count_
                                       : edge.element_->source_key_count_;
  const uint64_t *next_columns = reverse ? edge.element_->source_columns_
                                         : edge.element_->destination_columns_;
  const int64_t next_column_count = reverse ? edge.element_->source_key_count_
                                            : edge.element_->destination_key_count_;
  int64_t best_covered_columns = -1;
  int64_t best_index_key_count = INT64_MAX;
  uint64_t best_index_table_id = OB_INVALID_ID;
  index_name.reset();
  if (OB_FAIL(edge.table_->get_simple_index_infos(index_infos))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < index_infos.count(); ++i) {
    const ObTableSchema *index_schema = nullptr;
    if (OB_FAIL(schema_guard.get_table_schema(index_infos.at(i).table_id_,
                                               index_schema))) {
    } else if (OB_ISNULL(index_schema)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("adjacency index schema is missing", K(ret), K(index_infos.at(i)));
    } else if ((!index_schema->is_normal_index() && !index_schema->is_unique_index())
               || index_schema->is_global_index_table()
               || !index_schema->can_read_index()
               || !index_schema->is_index_visible()
               || index_schema->is_final_invalid_index()) {
      // Special, remote, invisible or unavailable indexes are not adjacency
      // access paths for the single-node graph feedback operator.
    } else {
      const ObIndexInfo &index_columns = index_schema->get_index_info();
      bool prefix_matches = index_columns.get_size() >= column_count;
      for (int64_t j = 0; prefix_matches && j < column_count; ++j) {
        const ObIndexColumn *column = index_columns.get_column(j);
        prefix_matches = column != nullptr && column->column_id_ == columns[j];
      }
      int64_t covered_columns = 0;
      const uint64_t *required_groups[] = {
          columns, next_columns, edge.element_->key_columns_};
      const int64_t required_counts[] = {
          column_count, next_column_count,
          need_edge_identity ? edge.element_->key_count_ : 0};
      for (int64_t group = 0; OB_SUCC(ret) && prefix_matches
           && group < ARRAYSIZEOF(required_groups); ++group) {
        for (int64_t column = 0; OB_SUCC(ret)
             && column < required_counts[group]; ++column) {
          const uint64_t column_id = required_groups[group][column];
          bool already_counted = false;
          bool covered = false;
          for (int64_t prior_group = 0; !already_counted
               && prior_group <= group; ++prior_group) {
            const int64_t prior_limit = prior_group == group
                ? column : required_counts[prior_group];
            for (int64_t prior = 0; !already_counted
                 && prior < prior_limit; ++prior) {
              already_counted = required_groups[prior_group][prior] == column_id;
            }
          }
          if (!already_counted
              && OB_FAIL(index_schema->has_column(column_id, covered))) {
            LOG_WARN("failed to inspect graph adjacency index coverage", K(ret),
                     K(column_id), KPC(index_schema));
          } else if (!already_counted && covered) {
            ++covered_columns;
          }
        }
      }
      // Prefix compatibility determines correctness. Among compatible access
      // paths, prefer the ordinary index that covers the most identities the
      // native edge scan must read. A narrower declared key is the stable
      // tie-breaker; the table ID makes the result independent of schema-list
      // iteration order.
      const int64_t index_key_count = index_columns.get_size();
      if (OB_SUCC(ret) && prefix_matches
          && (covered_columns > best_covered_columns
              || (covered_columns == best_covered_columns
                  && (index_key_count < best_index_key_count
                      || (index_key_count == best_index_key_count
                          && index_schema->get_table_id()
                              < best_index_table_id))))) {
        ObString candidate_name;
        if (OB_FAIL(index_schema->get_index_name(candidate_name))) {
          LOG_WARN("failed to read adjacency index name", K(ret), KPC(index_schema));
        } else {
          index_name = candidate_name;
          best_covered_columns = covered_columns;
          best_index_key_count = index_key_count;
          best_index_table_id = index_schema->get_table_id();
        }
      }
    }
  }
  return ret;
}

struct GraphExpressionNode
{
  GraphNode *node_ = nullptr;
  TO_STRING_KV(KP_(node));
};

bool contains_item_type(GraphNode &root, peg::NodeKind type)
{
  if (root.kind() == type) { return true; }
  for (const auto &child : graph_children(root)) {
    if (contains_item_type(child, type)) { return true; }
  }
  return false;
}

int check_graph_expression(GraphNode &root, const GraphSchema &graph,
                           const ObIArray<GraphBinding> &bindings,
                           bool allow_outer_reference = false)
{
  int ret = OB_SUCCESS;
  ObSEArray<GraphExpressionNode, 16> pending;
  if (OB_FAIL(pending.push_back(GraphExpressionNode{&root}))) {
  }
  while (OB_SUCC(ret) && !pending.empty()) {
    GraphNode *node = pending.at(pending.count() - 1).node_;
    pending.pop_back();
    if (node->kind() == peg::NodeKind::Select || node->kind() == peg::NodeKind::GraphTable || graph_aggregate(*node)
        || node->kind() == peg::NodeKind::WindowFunction) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "subqueries, aggregate or window functions inside GRAPH_TABLE");
    } else if (node->kind() == peg::NodeKind::Column) {
      bool found = false;
      bool graph_variable = false;
      if (graph_qualified_column(*node)) {
        const ObString variable = graph_node_name(*graph_column_qualifier(*node));
        const ObString property = graph_node_name(*graph_column_name(*node));
        for (int64_t i = 0; !found && i < bindings.count(); ++i) {
          const GraphBinding &binding = bindings.at(i);
          if (ObSchemaNameComparator().compare(variable, graph_node_name(*binding.variable_)) == 0) {
            graph_variable = true;
            for (int64_t j = 0; !found && j < graph.get_properties().count(); ++j) {
              const GraphProperty &p = graph.get_properties().at(j);
              found = p.element_id_ == binding.element_->id_
                  && ObSchemaNameComparator().compare(property, p.name_) == 0;
            }
          }
        }
        // Only qualified names outside the complete graph-variable namespace
        // may reach ordinary SQL correlation resolution. A declared variable
        // with an unknown property must never fall through to an outer alias.
        // Unqualified names stay forbidden to avoid capturing hidden columns.
        found = found || (allow_outer_reference && !graph_variable);
      }
      if (!found) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "GRAPH_TABLE references other than declared variable.property mappings");
      }
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(*node).size(); ++i) {
        if (graph_child(*node, i) != nullptr) { ret = pending.push_back(GraphExpressionNode{graph_child(*node, i)}); }
      }
    }
  }
  return ret;
}

enum class GraphExprBindingKind
{
  SCALAR,
  GROUP,
  NULL_SCALAR,
  FORBIDDEN
};

struct GraphRuntimePropertyArray
{
  uint64_t column_id_ = common::OB_INVALID_ID;
  GraphNode *array_ = nullptr;
  TO_STRING_KV(K_(column_id), KP_(array));
};

struct GraphRuntimePropertyCount
{
  uint64_t column_id_ = common::OB_INVALID_ID;
  GraphNode *count_ = nullptr;
};

struct GraphRuntimeGroup
{
  GraphNode *count_ = nullptr;
  GraphNode *identity_array_ = nullptr;
  const ObIArray<GraphRuntimePropertyArray> *property_arrays_ = nullptr;
  const ObIArray<GraphRuntimePropertyCount> *property_counts_ = nullptr;
  TO_STRING_KV(KP_(count), KP_(identity_array), KP_(property_arrays), KP_(property_counts));
};

// A step iterator may visit different element mappings in a composed path.
// Its property/identity expression selects the binding for the current step;
// the selector is never used as an element identity.
struct GraphConditionalBinding
{
  GraphBinding binding_{};
  GraphNode *condition_ = nullptr;
  TO_STRING_KV(K_(binding), KP_(condition));
};

struct GraphExprBinding
{
  ObString name_{};
  GraphExprBindingKind kind_ = GraphExprBindingKind::SCALAR;
  const GraphBinding *binding_ = nullptr;
  const ObIArray<GraphBinding> *group_ = nullptr;
  const GraphRuntimeGroup *runtime_group_ = nullptr;
  const ObIArray<GraphConditionalBinding> *conditional_ = nullptr;
  int64_t element_number_ = -1;
  GraphNode *element_number_expr_ = nullptr;
  GraphNode *null_guard_ = nullptr;
  bool is_edge_ = false;
  TO_STRING_KV(K_(name), K_(kind), KP_(binding), KP_(group), KP_(runtime_group),
               K_(element_number), K_(is_edge));
};

bool graph_name_equal(const ObString &left, const ObString &right)
{
  return ObSchemaNameComparator().compare(left, right) == 0;
}

bool get_graph_variable_name(GraphNode &source, ObString &name)
{
  GraphNode &node = graph_unparenthesized(source);
  if (node.kind() == peg::NodeKind::Ident) { name = graph_node_name(node); return true; }
  if (node.kind() == peg::NodeKind::Column && !peg::name_is_wildcard(node)
      && peg::name_parts(node).size() == 1) {
    name = graph_node_name(*graph_column_name(node)); return true;
  }
  return false;
}

bool is_graph_function(GraphNode &source, const char *name)
{
  GraphNode &node = graph_unparenthesized(source);
  if (node.kind() != peg::NodeKind::Function) { return false; }
  const auto function = peg::call_name(node);
  return ObString(function.size(), function.data()).case_compare(name) == 0;
}

GraphNode *get_single_function_argument(GraphNode &source)
{
  GraphNode &node = graph_unparenthesized(source);
  if (node.kind() != peg::NodeKind::Function) { return nullptr; }
  const auto arguments = peg::call_arguments(node);
  return arguments.size() == 1 ? &arguments[0] : nullptr;
}

const GraphProperty *find_graph_property(const GraphSchema &graph,
                                         uint64_t element_id,
                                         const ObString &name)
{
  const GraphProperty *property = nullptr;
  for (int64_t i = 0; property == nullptr && i < graph.get_properties().count(); ++i) {
    const GraphProperty &candidate = graph.get_properties().at(i);
    if (candidate.element_id_ == element_id && graph_name_equal(candidate.name_, name)) {
      property = &candidate;
    }
  }
  return property;
}

// This is only a certificate for the native shortest-path fast path, never a
// replacement for the normal terminal predicate. Keep the first version
// intentionally narrow: a single primary-key property equated to a literal
// or prepared parameter, with no other terminal condition. Composite keys or
// coercions still use the fully general graph result plan.
bool is_exact_shortest_goal_filter(GraphNode *filter,
                                   const GraphSchema &graph,
                                   const GraphBinding &target)
{
  if (filter != nullptr) { filter = &graph_unparenthesized(*filter); }
  if (filter == nullptr || filter->kind() != peg::NodeKind::Binary
      || peg::binary_operator(*filter) != peg::BinaryOperator::Equal
      || target.element_ == nullptr || target.element_->key_count_ != 1
      || target.variable_ == nullptr) { return false; }
  GraphNode *sides[] = {&peg::binary_left(*filter), &peg::binary_right(*filter)};
  for (int side = 0; side < 2; ++side) {
    GraphNode &column = graph_unparenthesized(*sides[side]);
    GraphNode &value = graph_unparenthesized(*sides[1-side]);
    if (graph_qualified_column(column)
        && (value.kind() == peg::NodeKind::Int || value.kind() == peg::NodeKind::Uint
            || value.kind() == peg::NodeKind::Parameter)) {
      const auto *property = find_graph_property(graph, target.element_->id_,
          graph_node_name(*graph_column_name(column)));
      if (graph_name_equal(graph_node_name(*graph_column_qualifier(column)),
                           graph_node_name(*target.variable_)) && property != nullptr
          && property->column_id_ == target.element_->key_columns_[0]) { return true; }
    }
  }
  return false;
}

const GraphProperty *counted_nullable_property(
    GraphNode &node, const GraphSchema &graph, const GraphBinding &edge)
{
  const GraphProperty *property = nullptr;
  if (node.kind() == peg::NodeKind::Count && peg::call_arguments(node).size() == 1) {
    GraphNode &argument = graph_unparenthesized(peg::call_arguments(node)[0]);
    if (graph_qualified_column(argument)
        && graph_name_equal(graph_node_name(*graph_column_qualifier(argument)),
                            graph_node_name(*edge.variable_))) {
      property = find_graph_property(graph, edge.element_->id_,
                                     graph_node_name(*graph_column_name(argument)));
      const ObColumnSchemaV2 *column = property == nullptr ? nullptr
          : edge.table_->get_column_schema(property->column_id_);
      if (column == nullptr || column->is_not_null_for_read()) { property = nullptr; }
    }
  }
  return property;
}

bool has_nullable_group_count(GraphNode &node, const GraphSchema &graph,
                              const GraphBinding &edge)
{
  if (counted_nullable_property(node, graph, edge) != nullptr) { return true; }
  for (const auto &child : graph_children(node)) {
    if (has_nullable_group_count(child, graph, edge)) { return true; }
  }
  return false;
}

GraphNode *non_null_count_increment(GraphRelationBuilder &builder, GraphNode *value)
{
  ObArray<GraphNodeRef> arguments;
  const int ret = arguments.push_back({value});
  if (ret != OB_SUCCESS) { builder.set_error(ret); return nullptr; }
  // SQL NULL is excluded, while zero, empty strings and JSON null all count.
  return builder.binary(peg::BinaryOperator::Subtract, builder.integer(1),
                         builder.function("isnull", arguments));
}

int collect_path_projection_requirements(
    GraphNode &node,
    const GraphSchema &graph,
    const GraphBinding &edge,
    bool &need_match_number,
    bool &need_edge_identity,
    ObIArray<const GraphProperty *> &edge_properties,
    ObIArray<const GraphProperty *> &counted_properties)
{
  int ret = OB_SUCCESS;
  const GraphProperty *counted = counted_nullable_property(node, graph, edge);
  if (counted != nullptr) {
    bool exists = false;
    for (int64_t i = 0; !exists && i < counted_properties.count(); ++i) {
      exists = counted_properties.at(i)->column_id_ == counted->column_id_;
    }
    if (!exists) { ret = counted_properties.push_back(counted); }
  }
  if (is_graph_function(node, "matchnum")) {
    need_match_number = true;
    need_edge_identity = true;
  } else if (node.kind() == peg::NodeKind::JsonArrayAgg && peg::call_arguments(node).size() == 1) {
    GraphNode &argument = graph_unparenthesized(peg::call_arguments(node)[0]);
    ObString variable;
    if (is_graph_function(argument, "edge_id")) {
      GraphNode *identity_argument = get_single_function_argument(argument);
      if (identity_argument != nullptr
          && get_graph_variable_name(*identity_argument, variable)
          && graph_name_equal(variable, graph_node_name(*edge.variable_))) {
        need_edge_identity = true;
      }
    } else if (graph_qualified_column(argument)
               && graph_name_equal(graph_node_name(*graph_column_qualifier(argument)),
                                   graph_node_name(*edge.variable_))) {
      const GraphProperty *property = find_graph_property(
          graph, edge.element_->id_, graph_node_name(*graph_column_name(argument)));
      bool exists = false;
      for (int64_t i = 0; property != nullptr && !exists
                          && i < edge_properties.count(); ++i) {
        exists = edge_properties.at(i)->column_id_ == property->column_id_;
      }
      if (property != nullptr && !exists) {
        ret = edge_properties.push_back(property);
      }
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(node).size(); ++i) {
    if (graph_child(node, i) != nullptr) {
      ret = collect_path_projection_requirements(
          *graph_child(node, i), graph, edge, need_match_number,
          need_edge_identity, edge_properties, counted_properties);
    }
  }
  return ret;
}

class GraphExprRewriter final
{
public:
  GraphExprRewriter(GraphRelationBuilder &builder,
                    const GraphSchema &graph,
                    const ObString &database_name,
                    const ObIArray<GraphExprBinding> &bindings,
                    GraphNode *match_number,
                    bool allow_outer_reference,
                    bool allow_unqualified_outer_reference = false)
    : builder_(builder),
      graph_(graph),
      database_name_(database_name),
      bindings_(bindings),
      match_number_(match_number),
      allow_outer_reference_(allow_outer_reference),
      allow_unqualified_outer_reference_(allow_unqualified_outer_reference)
  {}

  int rewrite(GraphNode &source, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    result = nullptr;
    if (source.kind() == peg::NodeKind::Select || source.kind() == peg::NodeKind::GraphTable
        || source.kind() == peg::NodeKind::WindowFunction) {
      ret = unsupported("subqueries, nested GRAPH_TABLE or window functions inside a graph path expression");
    } else if (source.kind() == peg::NodeKind::Column) {
      ret = rewrite_column(source, result);
    } else if (source.kind() == peg::NodeKind::Count || source.kind() == peg::NodeKind::JsonArrayAgg) {
      ret = rewrite_group_aggregate(source, result);
    } else if (is_graph_function(source, "vertex_id")) {
      ret = rewrite_identity(source, false, result);
    } else if (is_graph_function(source, "edge_id")) {
      ret = rewrite_identity(source, true, result);
    } else if (is_graph_function(source, "matchnum")) {
      const bool has_no_arguments = peg::call_arguments(source).empty();
      if (has_no_arguments && match_number_ != nullptr) {
        result = builder_.clone(*match_number_);
      } else {
        ret = unsupported("MATCHNUM() without arguments in a path result");
      }
    } else if (is_graph_function(source, "element_number")) {
      ret = rewrite_element_number(source, result);
    } else if (graph_aggregate(source)) {
      ret = unsupported("only COUNT and JSON_ARRAYAGG over the quantified edge variable");
    } else {
      ObArray<GraphNodeRef> children;
      for (const auto &child : graph_children(source)) {
        GraphNode *rewritten = nullptr;
        if (OB_FAIL(rewrite(child, rewritten))) { break; }
        if (OB_FAIL(children.push_back({rewritten}))) { break; }
      }
      if (OB_SUCC(ret)) { result = builder_.rebuild(source, children); }
    }
    if (OB_SUCC(ret) && builder_.error() != OB_SUCCESS) {
      ret = builder_.error();
    }
    return ret;
  }

private:
  int unsupported(const char *feature)
  {
    const int ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, feature);
    builder_.set_error(ret);
    return ret;
  }

  const GraphExprBinding *find_binding(const ObString &name) const
  {
    const GraphExprBinding *binding = nullptr;
    for (int64_t i = 0; binding == nullptr && i < bindings_.count(); ++i) {
      if (graph_name_equal(name, bindings_.at(i).name_)) {
        binding = &bindings_.at(i);
      }
    }
    return binding;
  }

  int rewrite_column(GraphNode &source, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    if (source.kind() != peg::NodeKind::Column || peg::name_is_wildcard(source)
        || peg::name_parts(source).empty() || peg::name_parts(source).size() > 2) {
      ret = unsupported("qualified graph variable.property references");
    } else if (graph_column_qualifier(source) == nullptr) {
      if (allow_outer_reference_ && allow_unqualified_outer_reference_) {
        result = builder_.clone(source);
      } else {
        ret = unsupported("unqualified columns inside GRAPH_TABLE path expressions");
      }
    } else {
      const ObString variable = graph_node_name(*graph_column_qualifier(source));
      const ObString property_name = graph_node_name(*graph_column_name(source));
      const GraphExprBinding *expr_binding = find_binding(variable);
      if (expr_binding == nullptr) {
        if (allow_outer_reference_) {
          result = builder_.clone(source);
        } else {
          ret = unsupported("references other than declared graph path variables");
        }
      } else if (expr_binding->kind_ == GraphExprBindingKind::GROUP) {
        ret = unsupported("a quantified edge property outside COUNT or JSON_ARRAYAGG");
      } else if (expr_binding->kind_ == GraphExprBindingKind::FORBIDDEN) {
        ret = unsupported("a graph variable outside its element filter");
      } else if (expr_binding->kind_ == GraphExprBindingKind::NULL_SCALAR) {
        result = builder_.null_value();
      } else if (expr_binding->conditional_ != nullptr) {
        ret = rewrite_conditional(source, *expr_binding, false, result);
      } else if (expr_binding->binding_ == nullptr || expr_binding->binding_->element_ == nullptr) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const GraphProperty *property = find_graph_property(
            graph_, expr_binding->binding_->element_->id_, property_name);
        if (property == nullptr) {
          ret = unsupported("an unknown graph property");
        } else {
          result = builder_.column(*expr_binding->binding_, property->column_id_);
        }
      }
    }
    return ret;
  }

  int rewrite_conditional(GraphNode &source, const GraphExprBinding &binding,
                          bool identity, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    result = builder_.null_value();
    bool found = false;
    for (int64_t i = 0; OB_SUCC(ret) && i < binding.conditional_->count(); ++i) {
      const GraphConditionalBinding &alternative = binding.conditional_->at(i);
      if (!identity && find_graph_property(graph_, alternative.binding_.element_->id_,
              graph_node_name(*graph_column_name(source))) == nullptr) {
        // A property absent from one of the iterator's mappings is NULL for
        // that mapping. A name absent from every mapping is still an error.
        continue;
      }
      found = true;
      GraphExprBinding scalar = binding;
      scalar.conditional_ = nullptr;
      scalar.binding_ = &alternative.binding_;
      scalar.null_guard_ = nullptr;
      ObArray<GraphExprBinding> scalar_bindings;
      GraphNode *value = nullptr;
      if (OB_FAIL(scalar_bindings.push_back(scalar))) {
      } else {
        GraphExprRewriter rewriter(builder_, graph_, database_name_, scalar_bindings,
                                  nullptr, false);
        if (OB_FAIL(rewriter.rewrite(source, value))) {
        } else {
          result = builder_.choose(builder_.clone(*alternative.condition_), value, result);
        }
      }
    }
    if (OB_SUCC(ret) && !found) { ret = unsupported("an unknown graph property"); }
    return ret;
  }

  int rewrite_group_aggregate(GraphNode &source, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    GraphNode *argument = nullptr;
    const GraphExprBinding *group_binding = nullptr;
    if (peg::call_arguments(source).size() != 1
        || peg::aggregate_quantifier(source) == peg::AggregateQuantifier::Distinct) {
      ret = unsupported("DISTINCT or malformed graph group-variable aggregates");
    } else {
      argument = &graph_unparenthesized(peg::call_arguments(source)[0]);
      ObString group_name;
      if (graph_qualified_column(*argument)) {
        group_name = graph_node_name(*graph_column_qualifier(*argument));
      } else if (is_graph_function(*argument, "edge_id")) {
        GraphNode *identity_argument = get_single_function_argument(*argument);
        if (identity_argument != nullptr) {
          (void)get_graph_variable_name(*identity_argument, group_name);
        }
      }
      group_binding = group_name.empty() ? nullptr : find_binding(group_name);
      if (group_binding == nullptr || group_binding->kind_ != GraphExprBindingKind::GROUP
          || !group_binding->is_edge_
          || (group_binding->group_ == nullptr && group_binding->runtime_group_ == nullptr)) {
        ret = unsupported("COUNT or JSON_ARRAYAGG over the quantified edge variable");
      } else if (argument->kind() == peg::NodeKind::Column
                 && (group_binding->binding_ == nullptr
                     || group_binding->binding_->element_ == nullptr
                     || find_graph_property(graph_, group_binding->binding_->element_->id_,
                                            graph_node_name(*graph_column_name(*argument))) == nullptr)) {
        ret = unsupported("an unknown graph property");
      }
    }
    const GraphProperty *counted = OB_SUCC(ret)
        ? counted_nullable_property(source, graph_, *group_binding->binding_) : nullptr;
    if (OB_SUCC(ret) && group_binding->runtime_group_ != nullptr) {
      const GraphRuntimeGroup &runtime = *group_binding->runtime_group_;
      if (counted != nullptr) {
        for (int64_t i = 0; runtime.property_counts_ != nullptr
             && i < runtime.property_counts_->count(); ++i) {
          const GraphRuntimePropertyCount &candidate = runtime.property_counts_->at(i);
          if (candidate.column_id_ == counted->column_id_) {
            result = builder_.clone(*candidate.count_);
            break;
          }
        }
        if (result == nullptr) { ret = OB_ERR_UNEXPECTED; }
      } else if (source.kind() == peg::NodeKind::Count && runtime.count_ != nullptr) {
        result = builder_.clone(*runtime.count_);
      } else if (is_graph_function(*argument, "edge_id")
                 && runtime.identity_array_ != nullptr) {
        result = builder_.clone(*runtime.identity_array_);
      } else if (argument->kind() == peg::NodeKind::Column
                 && runtime.property_arrays_ != nullptr) {
        const GraphProperty *property = find_graph_property(
            graph_, group_binding->binding_->element_->id_,
            graph_node_name(*graph_column_name(*argument)));
        for (int64_t i = 0; result == nullptr
             && property != nullptr && i < runtime.property_arrays_->count(); ++i) {
          const GraphRuntimePropertyArray &candidate = runtime.property_arrays_->at(i);
          if (candidate.column_id_ == property->column_id_ && candidate.array_ != nullptr) {
            result = builder_.clone(*candidate.array_);
          }
        }
        if (result == nullptr) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    } else if (OB_SUCC(ret) && source.kind() == peg::NodeKind::Count) {
      result = builder_.integer(counted == nullptr ? group_binding->group_->count() : 0);
      for (int64_t i = 0; counted != nullptr && i < group_binding->group_->count(); ++i) {
        result = builder_.binary(peg::BinaryOperator::Add, result,
            non_null_count_increment(builder_,
                builder_.column(group_binding->group_->at(i), counted->column_id_)));
      }
    } else if (OB_SUCC(ret) && group_binding->group_->empty()) {
      // Match the existing aggregate-on-empty-set result.
      result = builder_.null_value();
    } else if (OB_SUCC(ret)) {
      ObSEArray<GraphNodeRef, GRAPH_PATH_MAX_HOPS> values;
      for (int64_t i = 0; OB_SUCC(ret) && i < group_binding->group_->count(); ++i) {
        ObSEArray<GraphExprBinding, 8> scalar_bindings;
        if (OB_FAIL(scalar_bindings.assign(bindings_))) {
        } else {
          for (int64_t j = 0; j < scalar_bindings.count(); ++j) {
            if (graph_name_equal(scalar_bindings.at(j).name_, group_binding->name_)) {
              scalar_bindings.at(j).kind_ = GraphExprBindingKind::SCALAR;
              scalar_bindings.at(j).binding_ = &group_binding->group_->at(i);
              scalar_bindings.at(j).group_ = nullptr;
              scalar_bindings.at(j).element_number_ = i + 1;
            }
          }
          GraphNode *value = nullptr;
          GraphExprRewriter scalar_rewriter(builder_, graph_, database_name_,
                                             scalar_bindings, match_number_, false);
          if (OB_FAIL(scalar_rewriter.rewrite(*argument, value))) {
          } else if (OB_FAIL(values.push_back(GraphNodeRef{value}))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        result = builder_.function("json_array", values);
      }
    }
    return ret;
  }

  int rewrite_identity(GraphNode &source, bool expect_edge, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    ObString variable;
    GraphNode *argument = get_single_function_argument(source);
    const GraphExprBinding *expr_binding = nullptr;
    if (argument == nullptr || !get_graph_variable_name(*argument, variable)
        || (expr_binding = find_binding(variable)) == nullptr) {
      ret = unsupported(expect_edge ? "EDGE_ID(edge_variable)" : "VERTEX_ID(vertex_variable)");
    } else if (expr_binding->kind_ == GraphExprBindingKind::FORBIDDEN) {
      ret = unsupported("a graph variable outside its element filter");
    } else if (expr_binding->kind_ == GraphExprBindingKind::GROUP) {
      ret = unsupported("EDGE_ID of a quantified edge outside COUNT or JSON_ARRAYAGG");
    } else if (expr_binding->is_edge_ != expect_edge) {
      ret = unsupported(expect_edge ? "EDGE_ID on an edge variable" : "VERTEX_ID on a vertex variable");
    } else if (expr_binding->kind_ == GraphExprBindingKind::NULL_SCALAR) {
      result = builder_.null_value();
    } else if (expr_binding->conditional_ != nullptr) {
      ret = rewrite_conditional(source, *expr_binding, true, result);
    } else if (expr_binding->binding_ == nullptr || expr_binding->binding_->element_ == nullptr
               || expr_binding->binding_->table_ == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const GraphBinding &binding = *expr_binding->binding_;
      ObSEArray<GraphNodeRef, 8> key_arguments;
      ObSEArray<GraphNodeRef, 8> identity_arguments;
      for (int64_t i = 0; OB_SUCC(ret) && i < binding.element_->key_count_; ++i) {
        const ObColumnSchemaV2 *column = binding.table_->get_column_schema(
            binding.element_->key_columns_[i]);
        if (column == nullptr) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(key_arguments.push_back(
                       GraphNodeRef{builder_.string(column->get_column_name_str())}))) {
        } else {
          GraphNode *key_value = builder_.column(binding, binding.element_->key_columns_[i]);
          if (ob_is_string_type(column->get_data_type())
              && CS_TYPE_BINARY == column->get_collation_type()) {
            // JSON identities are text: encode binary keys losslessly instead of
            // interpreting their bytes as UTF-8. Internal identity comparisons
            // still use the original typed key, not this presentation value.
            ObSEArray<GraphNodeRef, 1> arguments;
            if (OB_FAIL(arguments.push_back(GraphNodeRef{key_value}))) {
            } else {
              key_value = builder_.function("hex", arguments);
            }
          }
          if (OB_SUCC(ret)) {
            ret = key_arguments.push_back(GraphNodeRef{key_value});
          }
        }
      }
      GraphNode *key_object = nullptr;
      if (OB_SUCC(ret)) {
        key_object = builder_.function("json_object", key_arguments);
        if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{
                builder_.string(ObString::make_string("GRAPH_OWNER"))}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{builder_.string(database_name_)}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{
                       builder_.string(ObString::make_string("GRAPH_NAME"))}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{builder_.string(graph_.get_name())}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{
                       builder_.string(ObString::make_string("ELEM_TABLE"))}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{
                       builder_.string(binding.table_->get_table_name_str())}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{
                       builder_.string(ObString::make_string("KEY_VALUE"))}))) {
        } else if (OB_FAIL(identity_arguments.push_back(GraphNodeRef{key_object}))) {
        } else {
          result = builder_.function("json_object", identity_arguments);
          if (expr_binding->null_guard_ != nullptr) {
            result = builder_.choose(builder_.clone(*expr_binding->null_guard_),
                                     builder_.null_value(), result);
          }
        }
      }
    }
    return ret;
  }

  int rewrite_element_number(GraphNode &source, GraphNode *&result)
  {
    int ret = OB_SUCCESS;
    ObString variable;
    GraphNode *argument = get_single_function_argument(source);
    const GraphExprBinding *expr_binding = nullptr;
    if (argument == nullptr || !get_graph_variable_name(*argument, variable)
        || (expr_binding = find_binding(variable)) == nullptr
        || expr_binding->kind_ == GraphExprBindingKind::GROUP) {
      ret = unsupported("ELEMENT_NUMBER on a ONE ROW PER STEP iteration variable");
    } else if (expr_binding->kind_ == GraphExprBindingKind::FORBIDDEN) {
      ret = unsupported("a graph variable outside its element filter");
    } else if (expr_binding->kind_ == GraphExprBindingKind::NULL_SCALAR) {
      result = builder_.null_value();
    } else if (expr_binding->element_number_expr_ != nullptr) {
      result = builder_.clone(*expr_binding->element_number_expr_);
    } else if (expr_binding->element_number_ < 0) {
      ret = unsupported("ELEMENT_NUMBER on a ONE ROW PER STEP iteration variable");
    } else {
      result = builder_.integer(expr_binding->element_number_);
    }
    return ret;
  }

private:
  GraphRelationBuilder &builder_;
  const GraphSchema &graph_;
  ObString database_name_;
  const ObIArray<GraphExprBinding> &bindings_;
  GraphNode *match_number_;
  bool allow_outer_reference_;
  bool allow_unqualified_outer_reference_;
};

int add_expr_binding(ObIArray<GraphExprBinding> &bindings,
                     GraphNode &name,
                     GraphExprBindingKind kind,
                     const GraphBinding *binding,
                     const ObIArray<GraphBinding> *group,
                     int64_t element_number,
                     bool is_edge,
                     const GraphRuntimeGroup *runtime_group = nullptr)
{
  GraphExprBinding item;
  item.name_ = graph_node_name(name);
  item.kind_ = kind;
  item.binding_ = binding;
  item.group_ = group;
  item.runtime_group_ = runtime_group;
  item.element_number_ = element_number;
  item.is_edge_ = is_edge;
  return bindings.push_back(item);
}

GraphNode *make_row_number(GraphRelationBuilder &builder,
                           const ObIArray<GraphNodeRef> &ordering,
                           GraphNode *partition_key = nullptr,
                           bool dense_rank = false)
{
  return builder.rank(ordering, partition_key, dense_rank);
}

GraphNode *make_match_number(GraphRelationBuilder &builder,
                             const ObIArray<GraphBinding> &vertices,
                             const ObIArray<GraphBinding> &edges,
                             int64_t hop, int64_t lower_bound, int64_t upper_bound)
{
  ObArray<GraphNodeRef> ordering;
  int ret = OB_SUCCESS;
  if (edges.empty()) {
    for (int64_t k = 0; OB_SUCC(ret) && k < vertices.at(0).element_->key_count_; ++k) {
      ret = ordering.push_back({builder.column(vertices.at(0), vertices.at(0).element_->key_columns_[k])});
    }
  } else {
    for (int64_t e = 0; OB_SUCC(ret) && e < edges.count(); ++e) {
      for (int64_t k = 0; OB_SUCC(ret) && k < edges.at(e).element_->key_count_; ++k) {
        ret = ordering.push_back({builder.column(edges.at(e), edges.at(e).element_->key_columns_[k])});
      }
    }
  }
  if (ret != OB_SUCCESS) { builder.set_error(ret); }
  GraphNode *row_number = make_row_number(builder, ordering);
  return builder.binary(peg::BinaryOperator::Add,
      builder.binary(peg::BinaryOperator::Multiply,
          builder.binary(peg::BinaryOperator::Subtract, row_number, builder.integer(1)),
          builder.integer(upper_bound - lower_bound + 1)), builder.integer(hop - lower_bound + 1));
}

int rewrite_graph_filter(GraphRelationBuilder &builder,
                         const GraphSchema &graph,
                         const ObString &database_name,
                         GraphNode *filter,
                         GraphNode &logical_name,
                         const GraphBinding *binding,
                         const GraphBinding *forbidden_one,
                         const GraphBinding *forbidden_two,
                         bool allow_unqualified_outer,
                         GraphNode *&condition)
{
  int ret = OB_SUCCESS;
  if (filter != nullptr) {
    ObSEArray<GraphExprBinding, 1> expr_bindings;
    if (OB_FAIL(add_expr_binding(expr_bindings, logical_name,
                                GraphExprBindingKind::SCALAR, binding,
                                nullptr, -1, !binding->element_->is_vertex()))) {
    } else if (forbidden_one != nullptr
               && OB_FAIL(add_expr_binding(expr_bindings, *forbidden_one->variable_,
                                           GraphExprBindingKind::FORBIDDEN,
                                           forbidden_one, nullptr, -1,
                                           !forbidden_one->element_->is_vertex()))) {
    } else if (forbidden_two != nullptr
               && OB_FAIL(add_expr_binding(expr_bindings, *forbidden_two->variable_,
                                           GraphExprBindingKind::FORBIDDEN,
                                           forbidden_two, nullptr, -1,
                                           !forbidden_two->element_->is_vertex()))) {
    } else {
      // Preserve references outside the graph-variable namespace for normal
      // LATERAL resolution. Each outer row may supply its own seed, edge
      // predicate or endpoint constraint. Other declared graph variables stay
      // forbidden here; they are not mistaken for outer correlation.
      // Edge/endpoint outer references must be qualified: an unqualified
      // name could otherwise bind to a hidden base-table column after lowering.
      // Keep the pre-existing unqualified seed-filter behavior unchanged.
      GraphExprRewriter rewriter(builder, graph, database_name, expr_bindings,
                                 nullptr, true, allow_unqualified_outer);
      ret = rewriter.rewrite(*filter, condition);
    }
  }
  return ret;
}

int rewrite_graph_projects(GraphRelationBuilder &builder,
                           const GraphSchema &graph,
                           const ObString &database_name,
                           GraphNode &projects,
                           const ObIArray<GraphExprBinding> &expr_bindings,
                           GraphNode *match_number,
                           GraphNode *&rewritten_projects)
{
  int ret = OB_SUCCESS;
  ObArray<GraphNodeRef> rewritten;
  GraphExprRewriter rewriter(builder, graph, database_name, expr_bindings, match_number, false);
  for (const auto &project : graph_children(projects)) {
    if (OB_FAIL(ret)) { break; }
    if (project.kind() != peg::NodeKind::Projection) { ret = OB_ERR_UNEXPECTED; }
    else {
      GraphNode *expression = nullptr;
      if (OB_FAIL(rewriter.rewrite(peg::projection_expression(project), expression))) {
      } else {
        ObArray<GraphNodeRef> from; ObArray<GraphNodeRef> to;
        if (OB_FAIL(from.push_back({&peg::projection_expression(project)}))
            || OB_FAIL(to.push_back({expression}))) {
        } else { ret = rewritten.push_back({builder.rewrite(project, from, to)}); }
      }
    }
  }
  if (OB_SUCC(ret)) { rewritten_projects = builder.list(peg::NodeKind::ProjectList, rewritten); }
  return OB_SUCC(ret) ? builder.error() : ret;
}

GraphNode *make_internal_column(GraphRelationBuilder &builder,
                                GraphNode *variable,
                                const char *prefix,
                                int64_t index)
{
  GraphNode *name = builder.internal_identifier(prefix, 0, index);
  return name == nullptr ? nullptr : builder.column(variable, graph_node_name(*name));
}

GraphNode *make_internal_column(GraphRelationBuilder &builder,
                                GraphNode *variable,
                                const char *prefix,
                                int64_t group,
                                int64_t index)
{
  GraphNode *name = builder.internal_identifier(prefix, group, index);
  return name == nullptr ? nullptr : builder.column(variable, graph_node_name(*name));
}

// Graph element identity is (graph mapping, element mapping, complete typed key).
// The graph is fixed for one GRAPH_TABLE invocation, so different element
// mappings are always different identities. Elements from the same mapping are
// different when at least one non-null primary-key component differs.
int make_element_identity_not_equal(GraphRelationBuilder &builder,
                                    const GraphBinding &left,
                                    const GraphBinding &right,
                                    GraphNode *&condition)
{
  int ret = OB_SUCCESS;
  condition = nullptr;
  if (left.element_ == nullptr || right.element_ == nullptr
      || left.table_ == nullptr || right.table_ == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (left.element_->id_ == right.element_->id_) {
    if (left.element_->key_count_ <= 0
        || left.element_->key_count_ != right.element_->key_count_) {
      ret = OB_ERR_UNEXPECTED;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < left.element_->key_count_; ++i) {
      GraphNode *key_differs = builder.binary(
          peg::BinaryOperator::NotEqual,
          builder.column(left, left.element_->key_columns_[i]),
          builder.column(right, right.element_->key_columns_[i]));
      condition = condition == nullptr
          ? key_differs : builder.binary(peg::BinaryOperator::LogicalOr, condition, key_differs);
    }
  }
  if (OB_SUCC(ret) && builder.error() != OB_SUCCESS) {
    ret = builder.error();
  }
  return ret;
}

// TRAIL and ACYCLIC are per-path constraints over edge and vertex positions,
// respectively. They never deduplicate distinct paths or parallel edges.
int append_distinct_element_conditions(GraphRelationBuilder &builder,
                                       const ObIArray<GraphBinding> &elements,
                                       GraphNode *&where)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < elements.count(); ++i) {
    for (int64_t j = i + 1; OB_SUCC(ret) && j < elements.count(); ++j) {
      GraphNode *condition = nullptr;
      if (OB_FAIL(make_element_identity_not_equal(builder, elements.at(i), elements.at(j),
                                               condition))) {
      } else {
        // A null condition means the two positions use different graph element
        // mappings and therefore cannot denote the same graph element.
        builder.append_condition(condition, where);
      }
    }
  }
  return ret;
}

// Slot zero is the real seed; slots 1..upper are traversal destinations. The
// mapping of each slot is known at compile time, including alternating A/B
// mappings. Unpopulated slots impose no constraint, and key types/collations
// are preserved rather than comparing JSON identities.
void append_vertex_history_condition(GraphRelationBuilder &builder,
                                     const GraphBinding &vertex,
                                     const GraphBinding &slot_mapping,
                                     GraphNode *history_alias,
                                     int64_t slot,
                                     GraphNode *&where)
{
  if (vertex.element_->id_ == slot_mapping.element_->id_) {
    GraphNode *different = nullptr;
    for (int64_t k = 0; k < vertex.element_->key_count_; ++k) {
      GraphNode *part = builder.binary(peg::BinaryOperator::NotEqual,
          builder.column(vertex, vertex.element_->key_columns_[k]),
          make_internal_column(builder, history_alias, "__g_vertex_key_", slot, k));
      different = different == nullptr ? part : builder.binary(peg::BinaryOperator::LogicalOr, different, part);
    }
    builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr,
        builder.binary(peg::BinaryOperator::Less,
            builder.column(history_alias, ObString::make_string("__g_depth")),
            builder.integer(slot)), different), where);
  }
}

int make_project_list(GraphRelationBuilder &builder,
                      const ObIArray<GraphNodeRef> &expressions,
                      GraphNode *&projects)
{
  int ret = OB_SUCCESS;
  ObArray<GraphNodeRef> items;
  for (int64_t i = 0; OB_SUCC(ret) && i < expressions.count(); ++i) {
    ret = items.push_back({builder.project(expressions.at(i).node_, nullptr)});
  }
  if (OB_SUCC(ret)) { projects = builder.list(peg::NodeKind::ProjectList, items); }
  return OB_SUCC(ret) ? builder.error() : ret;
}

int make_edge_identity(GraphRelationBuilder &builder,
                       const GraphSchema &graph,
                       const ObString &database_name,
                       const GraphBinding &logical_edge,
                       const GraphBinding &physical_edge,
                       GraphNode *&identity)
{
  int ret = OB_SUCCESS;
  ObSEArray<GraphNodeRef, 1> arguments;
  ObSEArray<GraphExprBinding, 1> bindings;
  GraphNode *edge_id = nullptr;
  if (OB_FAIL(arguments.push_back(GraphNodeRef{logical_edge.variable_}))) {
  } else if (OB_ISNULL(edge_id = builder.function("edge_id", arguments))) {
    ret = builder.error();
  } else if (OB_FAIL(add_expr_binding(bindings, *logical_edge.variable_,
                                      GraphExprBindingKind::SCALAR,
                                      &physical_edge, nullptr, -1, true))) {
  } else {
    GraphExprRewriter rewriter(builder, graph, database_name, bindings,
                               nullptr, false);
    ret = rewriter.rewrite(*edge_id, identity);
  }
  return ret;
}

// Keep path qualification below row shaping. In particular, a volatile path
// predicate must not be reevaluated for each step. The ordinary view-merge
// rules retain non-deterministic derived queries. A derived table also supports
// correlated rescans, unlike a materialized CTE. Only needed columns cross it.
int qualify_paths_before_steps(GraphRelationBuilder &builder,
                               GraphNode &base_from,
                               GraphNode *base_where,
                               GraphNode *base_relation,
                               GraphNode *&select,
                               const GraphBinding *shortest_source = nullptr,
                               const GraphBinding *shortest_target = nullptr,
                               GraphNode *shortest_depth = nullptr)
{
  int ret = OB_SUCCESS;
  if (select == nullptr || base_relation == nullptr) { return OB_ERR_UNEXPECTED; }
  GraphNode *alias = builder.identifier(ObString::make_string("__g_step_matches"));
  ObArray<GraphNodeRef> pending;
  ObArray<GraphNodeRef> columns;
  ObArray<GraphNodeRef> names;
  ObArray<GraphNodeRef> replace_from;
  ObArray<GraphNodeRef> replace_to;
  GraphNode *sources = builder.query_list(*select, peg::NodeKind::FromList);
  GraphNode *projects = builder.query_list(*select, peg::NodeKind::ProjectList);
  if (OB_FAIL(pending.push_back({sources})) || OB_FAIL(pending.push_back({projects}))) {
  }
  const auto base_origin = peg::build_origin_key(*base_relation);
  while (OB_SUCC(ret) && !pending.empty()) {
    GraphNode *node = pending.at(pending.count() - 1).node_;
    pending.pop_back();
    if (node == nullptr || peg::build_origin_key(*node) == base_origin) { continue; }
    bool local_column = false;
    if (graph_qualified_column(*node)) {
      for (const auto &relation : graph_children(base_from)) {
        if (relation.kind() == peg::NodeKind::Table && peg::table_has_alias(relation)
            && graph_name_equal(graph_node_name(peg::table_alias(relation)),
                                 graph_node_name(*graph_column_qualifier(*node)))) {
          local_column = true;
          break;
        }
      }
    }
    if (local_column) {
      int64_t index = 0;
      for (; index < columns.count(); ++index) {
        GraphNode &column = *columns.at(index).node_;
        if (graph_name_equal(graph_node_name(*graph_column_qualifier(column)),
                             graph_node_name(*graph_column_qualifier(*node)))
            && graph_name_equal(graph_node_name(*graph_column_name(column)),
                                graph_node_name(*graph_column_name(*node)))) { break; }
      }
      if (index == columns.count()) {
        if (OB_FAIL(columns.push_back({builder.clone(*node)}))
            || OB_FAIL(names.push_back({builder.internal_identifier("__g_match_column_", 0, index)}))) {
        }
      }
      if (OB_SUCC(ret) && builder.error() == OB_SUCCESS) {
        GraphNode *replacement = builder.column(alias, graph_node_name(*names.at(index).node_));
        if (OB_FAIL(replace_from.push_back({node})) || OB_FAIL(replace_to.push_back({replacement}))) {
        }
      }
    } else {
      for (const auto &child : graph_children(*node)) {
        if (OB_FAIL(pending.push_back({&child}))) { break; }
      }
    }
  }
  GraphNode *projection = builder.list(peg::NodeKind::ProjectList);
  for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
    projection = builder.list_set(projection, i, builder.project(columns.at(i).node_, names.at(i).node_));
  }
  if (columns.empty()) { projection = builder.list_set(projection, 0, builder.project(builder.integer(1), nullptr)); }
  if (OB_SUCC(ret) && shortest_source != nullptr) {
    if (shortest_target == nullptr || shortest_depth == nullptr) { ret = OB_ERR_UNEXPECTED; }
    else {
      const GraphBinding *endpoints[] = {shortest_source, shortest_target};
      ObArray<GraphNodeRef> partition;
      ObArray<GraphNodeRef> ordering;
      for (const auto *endpoint : endpoints) {
        for (int64_t k = 0; OB_SUCC(ret) && k < endpoint->element_->key_count_; ++k) {
          ret = partition.push_back({builder.column(*endpoint, endpoint->element_->key_columns_[k])});
        }
      }
      GraphNode *order_depth = builder.binary(peg::BinaryOperator::Add,
                                              builder.clone(*shortest_depth), builder.integer(0));
      if (OB_SUCC(ret) && OB_FAIL(ordering.push_back({order_depth}))) {
      } else if (OB_SUCC(ret)) {
        projection = builder.list_set(projection, graph_children(*projection).size(), builder.project(
            make_row_number(builder, ordering, builder.list(peg::NodeKind::ExprList, partition)),
            builder.identifier(ObString::make_string("__g_shortest_rank"))));
      }
    }
  }
  GraphNode *query = builder.select(projection, &base_from, base_where, nullptr, nullptr, true);
  if (OB_SUCC(ret) && shortest_source != nullptr) {
    GraphNode *ranked_alias = builder.identifier(ObString::make_string("__g_shortest_candidates"));
    GraphNode *filtered_projects = builder.list(peg::NodeKind::ProjectList);
    for (int64_t i = 0; i < columns.count(); ++i) {
      filtered_projects = builder.list_set(filtered_projects, i, builder.project(
          builder.column(ranked_alias, graph_node_name(*names.at(i).node_)), names.at(i).node_));
    }
    if (columns.empty()) {
      filtered_projects = builder.list_set(filtered_projects, 0, builder.project(builder.integer(1), nullptr));
    }
    GraphNode *filter = builder.binary(peg::BinaryOperator::Equal,
        builder.column(ranked_alias, ObString::make_string("__g_shortest_rank")), builder.integer(1));
    query = builder.select(filtered_projects,
        builder.list(peg::NodeKind::FromList, {builder.derived(query, ranked_alias)}), filter, nullptr, nullptr, true);
  }
  if (OB_SUCC(ret) && builder.error() == OB_SUCCESS) {
    GraphNode *rewritten_sources = builder.rewrite(*sources, replace_from, replace_to);
    GraphNode *rewritten_projects = builder.rewrite(*projects, replace_from, replace_to);
    ObArray<GraphNodeRef> relation_from;
    ObArray<GraphNodeRef> relation_to;
    if (OB_FAIL(relation_from.push_back({base_relation}))
        || OB_FAIL(relation_to.push_back({builder.derived(query, alias)}))) {
    } else if (builder.error() == OB_SUCCESS) {
      rewritten_sources = builder.rewrite(*rewritten_sources, relation_from, relation_to);
      select = builder.with(select, peg::NodeKind::FromList, rewritten_sources);
      select = builder.with(select, peg::NodeKind::ProjectList, rewritten_projects);
    }
  }
  return OB_SUCC(ret) ? builder.error() : ret;
}

int select_shortest_matches(GraphRelationBuilder &builder,
                            GraphNode *&select,
                            const GraphBinding &source,
                            const GraphBinding &target,
                            GraphNode *depth)
{
  GraphNode *base_from = builder.query_list(*select, peg::NodeKind::FromList);
  if (base_from == nullptr || graph_children(*base_from).empty()) { return OB_ERR_UNEXPECTED; }
  GraphNode *where = peg::query_has_filter(*select) ? &peg::query_filter(*select) : nullptr;
  const auto sources = graph_children(*base_from);
  GraphNode *relation = builder.clone(sources[0]);
  for (size_t i = 1; i < sources.size(); ++i) {
    relation = builder.join(relation, builder.clone(sources[i]), builder.integer(1));
  }
  select = builder.with(select, peg::NodeKind::FromList, builder.list(peg::NodeKind::FromList, {relation}));
  select = builder.with(select, peg::NodeKind::Where, nullptr);
  return qualify_paths_before_steps(builder, *base_from, where, relation, select, &source, &target, depth);
}


// Expand one path relation against a tiny step-number relation. The feedback
// loop is referenced exactly once; UNION branches over paths would duplicate
// the traversal because recursive CTE references are inlined by the resolver.
int build_recursive_step_rows(GraphRelationBuilder &builder,
                              const GraphSchema &graph,
                              const ObString &database_name,
                              const GraphPathDesc &path_desc,
                              const GraphBinding &source_pattern,
                              const GraphBinding &edge_pattern,
                              const GraphBinding &target_pattern,
                              const GraphBinding &result_source,
                              const GraphBinding &result_target,
                              GraphNode *path_alias,
                              GraphNode &base_from,
                              GraphNode *base_where,
                              GraphNode &shape,
                              GraphNode &projects,
                              const GraphRuntimeGroup &runtime_group,
                              bool need_match_number,
                              GraphNode *with_list,
                              GraphNode *&select,
                              const ObIArray<GraphBinding> *composed_actual = nullptr,
                              const ObIArray<GraphExprBinding> *composed_expressions = nullptr,
                              int64_t quantified_index = 1,
                              const GraphBinding *opposite_pattern = nullptr)
{
  if (builder.error() != OB_SUCCESS) {
    return builder.error();
  }
  int ret = OB_SUCCESS;
  const ObString depth_name = ObString::make_string("__g_depth");
  const ObString step_name = ObString::make_string("__g_step");
  GraphNode *step_alias = builder.identifier(ObString::make_string("__g_steps"));
  GraphNode *step_number = builder.column(step_alias, step_name);
  GraphNode *zero = builder.binary(peg::BinaryOperator::Equal, step_number, builder.integer(0));
  const int64_t prefix_steps = (quantified_index - 1) / 2;
  const int64_t fixed_steps = composed_actual == nullptr ? 0 : (composed_actual->count() - 3) / 2;
  const int64_t first_step = fixed_steps == 0 && path_desc.lower_bound_ == 0 ? 0 : 1;
  const int64_t step_count = path_desc.upper_bound_ + fixed_steps - first_step + 1;
  GraphNode *quantified_step = builder.binary(peg::BinaryOperator::Subtract, step_number, builder.integer(prefix_steps));
  GraphNode *depth = builder.column(path_alias, depth_name);
  ObArray<GraphNodeRef> step_branches;
  for (int64_t i = 0; OB_SUCC(ret) && i < step_count; ++i) {
    GraphNode *projection = builder.list(peg::NodeKind::ProjectList,
        {builder.project(builder.integer(first_step + i), builder.identifier(step_name))});
    ret = step_branches.push_back({builder.select(projection, nullptr, nullptr, nullptr, nullptr, true)});
  }
  GraphNode *step_query = step_count == 1 ? step_branches.at(0).node_
      : builder.select(nullptr, nullptr, nullptr, nullptr, builder.union_all(step_branches), true);
  GraphNode *step_relation = builder.derived(step_query, step_alias);
  GraphNode *relation = builder.clone(*graph_child(base_from, 0));
  for (int64_t i = 1; i < graph_children(base_from).size(); ++i) {
    relation = builder.join(relation, builder.clone(*graph_child(base_from, i)), builder.integer(1));
  }
  GraphNode *qualified_relation = relation;
  // Zero-hop paths emit step 0 only; non-empty paths emit steps 1..depth.
  GraphNode *step_condition = builder.choose(zero,
      builder.binary(peg::BinaryOperator::Equal, builder.column(path_alias, depth_name), builder.integer(0)),
      builder.binary(peg::BinaryOperator::LessEqual, step_number,
          builder.binary(peg::BinaryOperator::Add, depth, builder.integer(fixed_steps))));
  relation = builder.join(relation, step_relation, step_condition);
  GraphBinding iter_edge = {edge_pattern.element_, edge_pattern.table_,
      builder.identifier(ObString::make_string("__g_iter_edge"))};
  GraphBinding iter_from = {source_pattern.element_, source_pattern.table_,
      builder.identifier(ObString::make_string("__g_iter_from"))};
  const GraphBinding &other_pattern = opposite_pattern == nullptr ? target_pattern : *opposite_pattern;
  GraphBinding iter_to = {other_pattern.element_, other_pattern.table_,
      builder.identifier(ObString::make_string("__g_iter_to"))};
  GraphNode *edge_condition = nullptr;
  for (int64_t key = 0; key < edge_pattern.element_->key_count_; ++key) {
    GraphNode *selected_key = builder.null_value();
    for (int64_t slot = path_desc.upper_bound_ - 1; slot >= 0; --slot) {
      selected_key = builder.choose(
          builder.binary(peg::BinaryOperator::Equal, quantified_step, builder.integer(slot + 1)),
          make_internal_column(builder, path_alias, "__g_trail_edge_key_", slot, key),
          selected_key);
    }
    builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
        builder.column(iter_edge, edge_pattern.element_->key_columns_[key]), selected_key),
        edge_condition);
  }
  relation = builder.join(relation, builder.relation(iter_edge), edge_condition, true);
  const bool reverse = opposite_pattern == nullptr ? path_desc.direction_ == GraphPathDirection::INCOMING
      : source_pattern.element_->id_ == edge_pattern.element_->destination_id_;
  GraphNode *step_reverse = nullptr;
  if (path_desc.direction_ == GraphPathDirection::BOTH && opposite_pattern == nullptr) {
    step_reverse = builder.binary(peg::BinaryOperator::BitAnd,
        builder.binary(peg::BinaryOperator::ShiftRight,
            builder.column(path_alias, ObString::make_string("__g_reverse_steps")),
            builder.binary(peg::BinaryOperator::Subtract, quantified_step, builder.integer(1))), builder.integer(1));
  }
  const uint64_t *from_keys = reverse ? edge_pattern.element_->destination_columns_
                                     : edge_pattern.element_->source_columns_;
  const uint64_t *to_keys = reverse ? edge_pattern.element_->source_columns_
                                   : edge_pattern.element_->destination_columns_;
  GraphNode *from_condition = nullptr;
  GraphNode *to_condition = nullptr;
  for (int64_t key = 0; key < source_pattern.element_->key_count_; ++key) {
    builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
        builder.column(iter_from, source_pattern.element_->key_columns_[key]),
        builder.choose(zero,
            builder.column(result_source, source_pattern.element_->key_columns_[key]),
            step_reverse == nullptr ? builder.column(iter_edge, from_keys[key])
                : builder.choose(step_reverse,
                    builder.column(iter_edge, edge_pattern.element_->destination_columns_[key]),
                    builder.column(iter_edge, edge_pattern.element_->source_columns_[key])))), from_condition);
  }
  for (int64_t key = 0; key < other_pattern.element_->key_count_; ++key) {
    builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
        builder.column(iter_to, other_pattern.element_->key_columns_[key]),
        step_reverse == nullptr ? builder.column(iter_edge, to_keys[key])
            : builder.choose(step_reverse,
                builder.column(iter_edge, edge_pattern.element_->source_columns_[key]),
                builder.column(iter_edge, edge_pattern.element_->destination_columns_[key]))), to_condition);
  }
  relation = builder.join(relation, builder.relation(iter_from), from_condition,
                          composed_actual != nullptr);
  relation = builder.join(relation, builder.relation(iter_to), to_condition, true);

  GraphNode *match_number = nullptr;
  ObArray<GraphNodeRef> ordering;
  if (need_match_number) {
    for (int64_t key = 0; OB_SUCC(ret) && key < source_pattern.element_->key_count_; ++key) {
      ret = ordering.push_back(GraphNodeRef{path_desc.direction_ == GraphPathDirection::BOTH
          ? make_internal_column(builder, path_alias, "__g_source_key_", key) : builder.choose(
          builder.binary(peg::BinaryOperator::Equal, builder.column(path_alias, depth_name), builder.integer(0)),
          make_internal_column(builder, path_alias, "__g_source_key_", key), builder.null_value())});
    }
    for (int64_t hop = 0; OB_SUCC(ret) && hop < path_desc.upper_bound_; ++hop) {
      for (int64_t key = 0; OB_SUCC(ret) && key < edge_pattern.element_->key_count_; ++key) {
        ret = ordering.push_back(GraphNodeRef{
            make_internal_column(builder, path_alias, "__g_trail_edge_key_", hop, key)});
      }
    }
    for (int64_t i = 1; OB_SUCC(ret) && composed_actual != nullptr
         && i < composed_actual->count(); i += 2) {
      if (i == quantified_index) { continue; }
      const GraphBinding &edge = composed_actual->at(i);
      for (int64_t k = 0; OB_SUCC(ret) && k < edge.element_->key_count_; ++k) {
        ret = ordering.push_back(GraphNodeRef{
            builder.column(edge, edge.element_->key_columns_[k])});
      }
    }
    // The anchor has one row per typed source key. A non-empty edge-key
    // sequence uniquely identifies a WALK from that source. DENSE_RANK gives
    // all step copies of that path the same number without collapsing rows.
    GraphNode *rank = make_row_number(
        builder, ordering, builder.column(path_alias, depth_name), true);
    match_number = builder.binary(peg::BinaryOperator::Add,
        builder.binary(peg::BinaryOperator::Multiply, builder.binary(peg::BinaryOperator::Subtract, rank, builder.integer(1)),
                       builder.integer(path_desc.upper_bound_ - path_desc.lower_bound_ + 1)),
        builder.binary(peg::BinaryOperator::Add,
            builder.binary(peg::BinaryOperator::Subtract, builder.column(path_alias, depth_name),
                           builder.integer(path_desc.lower_bound_)), builder.integer(1)));
  }
  ObArray<GraphExprBinding> bindings;
  if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, peg::graph_shape_iterators(shape)[0],
          GraphExprBindingKind::SCALAR, &iter_from, nullptr, -1, false))) {
  } else if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, peg::graph_shape_iterators(shape)[1],
          GraphExprBindingKind::SCALAR, &iter_edge, nullptr, -1, true))) {
  } else if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, peg::graph_shape_iterators(shape)[2],
          GraphExprBindingKind::SCALAR, &iter_to, nullptr, -1, false))) {
  } else if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, *source_pattern.variable_,
          GraphExprBindingKind::SCALAR, &result_source, nullptr, -1, false))) {
  } else if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, *target_pattern.variable_,
          GraphExprBindingKind::SCALAR, &result_target, nullptr, -1, false))) {
  } else if (OB_SUCC(ret) && OB_FAIL(add_expr_binding(bindings, *edge_pattern.variable_,
          GraphExprBindingKind::GROUP, &edge_pattern, nullptr, -1, true, &runtime_group))) {
  }
  ObArray<GraphConditionalBinding> from_alternatives;
  ObArray<GraphConditionalBinding> edge_alternatives;
  ObArray<GraphConditionalBinding> to_alternatives;
  if (OB_SUCC(ret) && opposite_pattern != nullptr) {
    GraphNode *odd = builder.binary(peg::BinaryOperator::Equal,
        builder.binary(peg::BinaryOperator::Modulo, quantified_step, builder.integer(2)), builder.integer(1));
    GraphNode *even = builder.binary(peg::BinaryOperator::Equal,
        builder.binary(peg::BinaryOperator::Modulo, quantified_step, builder.integer(2)), builder.integer(0));
    GraphNode *active = builder.binary(peg::BinaryOperator::LogicalAnd,
        builder.binary(peg::BinaryOperator::Greater, quantified_step, builder.integer(0)),
        builder.binary(peg::BinaryOperator::LessEqual, quantified_step, depth));
    GraphNode *odd_step = builder.binary(peg::BinaryOperator::LogicalAnd, active, odd);
    GraphNode *even_step = builder.binary(peg::BinaryOperator::LogicalAnd, active, even);
    if (OB_FAIL(from_alternatives.push_back(GraphConditionalBinding{iter_from,
            composed_actual == nullptr ? builder.binary(peg::BinaryOperator::LogicalOr, zero, odd_step) : odd_step}))) {
    } else if (OB_FAIL(from_alternatives.push_back(GraphConditionalBinding{iter_to, even_step}))) {
    } else if (OB_FAIL(to_alternatives.push_back(GraphConditionalBinding{iter_to, odd_step}))) {
    } else if (OB_FAIL(to_alternatives.push_back(GraphConditionalBinding{iter_from, even_step}))) {
    } else {
      bindings.at(0).conditional_ = &from_alternatives;
      bindings.at(2).conditional_ = &to_alternatives;
    }
  }
  if (OB_SUCC(ret) && composed_actual != nullptr) {
    GraphNode *in_quantified = builder.binary(peg::BinaryOperator::LogicalAnd,
        builder.binary(peg::BinaryOperator::Greater, quantified_step, builder.integer(0)),
        builder.binary(peg::BinaryOperator::LessEqual, quantified_step, depth));
    if (opposite_pattern == nullptr) {
      if (OB_FAIL(from_alternatives.push_back(GraphConditionalBinding{iter_from, in_quantified}))) {
      } else if (OB_FAIL(to_alternatives.push_back(GraphConditionalBinding{iter_to, in_quantified}))) {
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(edge_alternatives.push_back(GraphConditionalBinding{iter_edge, in_quantified}))) {
    }
    for (int64_t i = 1; OB_SUCC(ret) && i < composed_actual->count(); i += 2) {
      if (i == quantified_index) { continue; }
      GraphNode *position = i < quantified_index ? builder.integer((i + 1) / 2)
          : builder.binary(peg::BinaryOperator::Add, depth, builder.integer((i - 1) / 2));
      GraphNode *condition = builder.binary(peg::BinaryOperator::Equal, step_number, position);
      if (OB_FAIL(from_alternatives.push_back(GraphConditionalBinding{composed_actual->at(i - 1), condition}))) {
      } else if (OB_FAIL(edge_alternatives.push_back(GraphConditionalBinding{composed_actual->at(i), condition}))) {
      } else if (OB_FAIL(to_alternatives.push_back(GraphConditionalBinding{composed_actual->at(i + 1), condition}))) {
      }
    }
    if (OB_SUCC(ret)) {
      bindings.at(0).conditional_ = &from_alternatives;
      bindings.at(1).conditional_ = &edge_alternatives;
      bindings.at(2).conditional_ = &to_alternatives;
      // The existing six bindings cover the iterators and quantified segment.
      // Append only the additional singleton variables from the composition.
      for (int64_t i = 3; OB_SUCC(ret) && i < composed_expressions->count(); ++i) {
        ret = bindings.push_back(composed_expressions->at(i));
      }
    }
  }
  if (OB_SUCC(ret)) {
    GraphNode *edge_number = builder.binary(peg::BinaryOperator::Multiply, step_number, builder.integer(2));
    bindings.at(0).element_number_expr_ = builder.choose(zero, builder.integer(1),
        builder.binary(peg::BinaryOperator::Subtract, edge_number, builder.integer(1)));
    bindings.at(1).element_number_expr_ = builder.choose(zero, builder.null_value(), edge_number);
    bindings.at(2).element_number_expr_ = builder.choose(zero, builder.null_value(),
        builder.binary(peg::BinaryOperator::Add, edge_number, builder.integer(1)));
    bindings.at(1).null_guard_ = zero;
    bindings.at(2).null_guard_ = zero;
    GraphNode *rewritten = nullptr;
    GraphNode *from = builder.list(peg::NodeKind::FromList);
    select = builder.select();
    if (OB_FAIL(rewrite_graph_projects(
            builder, graph, database_name, projects, bindings, match_number, rewritten))) {
    } else if (select != nullptr && from != nullptr) {
      builder.force_serial(select);
      from = builder.list_set(from, 0, relation);
      select = builder.with(select, peg::NodeKind::FromList, from);
      select = builder.with(select, peg::NodeKind::ProjectList, rewritten);
      select = builder.with(select, peg::NodeKind::WithClause, with_list);
      ret = qualify_paths_before_steps(builder, base_from, base_where, qualified_relation, select,
          !path_desc.any_shortest_ ? nullptr : composed_actual == nullptr
              ? &result_source : &composed_actual->at(0),
          !path_desc.any_shortest_ ? nullptr : composed_actual == nullptr
              ? &result_target : &composed_actual->at(composed_actual->count() - 1),
          builder.column(path_alias, depth_name));
    }
  }
  return OB_SUCC(ret) ? builder.error() : ret;
}

// Build a real breadth-first feedback loop for the common homogeneous
// path case. The recursive member performs exactly one edge hop,
// joins the target vertex on every iteration, and carries typed frontier keys,
// optional TRAIL edge-key history and JSON presentation arrays. Source
// predicates live exclusively in the anchor; terminal predicates live
// exclusively in the result query.
// Attach singleton segments to the two endpoints of the quantified segment.
// The loop still enumerates only its own segment; these joins retain each
// prefix/suffix binding rather than collapsing paths with equal endpoints.
int make_composed_alias(GraphRelationBuilder &builder, GraphNode &chain,
                        const char *prefix, int64_t index, GraphNode *&alias)
{
  struct NodeRef
  {
    GraphNode *node_ = nullptr;
    TO_STRING_KV(KP_(node));
  };
  int ret = OB_SUCCESS;
  ObArray<NodeRef> pending;
  ObArray<ObString> qualifiers;
  if (OB_FAIL(pending.push_back(NodeRef{&chain}))) {
  }
  while (OB_SUCC(ret) && !pending.empty()) {
    GraphNode *node = pending.at(pending.count() - 1).node_;
    pending.pop_back();
    if (graph_qualified_column(*node)) {
      ret = qualifiers.push_back(graph_node_name(*graph_column_qualifier(*node)));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(*node).size(); ++i) {
      if (graph_child(*node, i) != nullptr) { ret = pending.push_back(NodeRef{graph_child(*node, i)}); }
    }
  }
  // Correlated references survive lowering. Generated aliases must not turn
  // one of those outer references into a reference to a hidden local table.
  // Check the entire chain because several element filters share SQL scopes.
  alias = nullptr;
  for (int64_t candidate = 0; OB_SUCC(ret) && alias == nullptr; ++candidate) {
    GraphNode *name = builder.internal_identifier(prefix, candidate, index);
    if (name == nullptr) {
      ret = builder.error();
    } else {
      bool conflicts = false;
      for (int64_t i = 0; !conflicts && i < qualifiers.count(); ++i) {
        conflicts = graph_name_equal(graph_node_name(*name), qualifiers.at(i));
      }
      if (!conflicts) { alias = name; }
    }
  }
  return ret;
}

int append_fixed_path_segments(GraphRelationBuilder &builder,
                               const GraphSchema &graph,
                               const ObString &database_name,
                               GraphNode &chain,
                               const ObIArray<GraphBinding> &patterns,
                               int64_t quantified_index,
                               const GraphBinding &source,
                               const GraphBinding &target,
                               const GraphPathDesc &path_desc,
                               GraphNode *path_alias,
                               ObIArray<GraphBinding> &actual,
                               ObIArray<GraphExprBinding> &expressions,
                               GraphNode *&from,
                               GraphNode *&where,
                               const ObIArray<GraphBinding> *unrolled_edges = nullptr,
                               const ObIArray<GraphBinding> *unrolled_vertices = nullptr,
                               const GraphBinding *opposite_pattern = nullptr)
{
  int ret = OB_SUCCESS;
  // Reserve before taking pointers into this array for expression bindings.
  if (OB_FAIL(actual.reserve(patterns.count()))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < patterns.count(); ++i) {
    GraphBinding binding = patterns.at(i);
    if (i == quantified_index - 1) {
      binding = source;
    } else if (i == quantified_index + 1) {
      binding = target;
    } else {
      ret = make_composed_alias(builder, chain, "__g_fixed_", i, binding.variable_);
    }
    if (OB_SUCC(ret)) { ret = actual.push_back(binding); }
  }
  GraphNode *extended = nullptr;
  if (OB_SUCC(ret)) {
    extended = builder.list(peg::NodeKind::FromList);
    if (extended == nullptr) {
      ret = builder.error();
    } else {
      for (int64_t i = 0; i < graph_children(*from).size(); ++i) {
        extended = builder.list_set(extended, i, graph_child(*from, i));
      }
      int64_t pos = graph_children(*from).size();
      for (int64_t i = 0; OB_SUCC(ret) && i < patterns.count(); ++i) {
        if (i < quantified_index - 1 || i > quantified_index + 1) {
          extended = builder.list_set(extended, pos++, builder.relation(actual.at(i)));
          ret = add_expr_binding(expressions, *patterns.at(i).variable_,
              GraphExprBindingKind::SCALAR, &actual.at(i), nullptr, -1, i % 2 == 1);
        }
      }
      from = extended;
    }
  }
  // Prefix keys carried by the loop bind the exact prefix that produced this
  // path. Joining only its terminal vertex would multiply equal-endpoint
  // prefixes a second time. Prefix predicates were already evaluated in the
  // anchor; do not evaluate them again after traversal.
  if (OB_SUCC(ret) && path_alias != nullptr) {
    for (int64_t i = 0; i < quantified_index - 1; ++i) {
      for (int64_t k = 0; k < actual.at(i).element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(actual.at(i), actual.at(i).element_->key_columns_[k]),
            make_internal_column(builder, path_alias, "__g_prefix_key_", i, k)), where);
      }
    }
  }
  ObArray<GraphBinding> fixed_edges;
  for (int64_t i = 1; OB_SUCC(ret) && i < patterns.count(); i += 2) {
    if (i == quantified_index) { continue; }
    const GraphBinding &edge = actual.at(i);
    const bool reverse = peg::graph_pattern_direction(*graph_child(chain, i)) == 1;
    const GraphBinding &src = actual.at(reverse ? i + 1 : i - 1);
    const GraphBinding &dst = actual.at(reverse ? i - 1 : i + 1);
    if (edge.element_->source_id_ != src.element_->id_
        || edge.element_->destination_id_ != dst.element_->id_) {
      builder.append_condition(builder.false_value(), where);
    } else {
      for (int64_t k = 0; k < src.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, edge.element_->source_columns_[k]),
            builder.column(src, src.element_->key_columns_[k])), where);
      }
      for (int64_t k = 0; k < dst.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, edge.element_->destination_columns_[k]),
            builder.column(dst, dst.element_->key_columns_[k])), where);
      }
    }
    if (OB_FAIL(fixed_edges.push_back(edge))) {
    } else if (unrolled_edges == nullptr && path_desc.path_mode_ == GraphPathMode::TRAIL
               && edge.element_->id_ == patterns.at(quantified_index).element_->id_) {
      // Compare complete typed keys, not serialized EDGE_ID JSON. Unused
      // history slots do not constrain a zero/shorter quantified match.
      for (int64_t slot = 0; slot < path_desc.upper_bound_; ++slot) {
        GraphNode *different = nullptr;
        for (int64_t k = 0; k < edge.element_->key_count_; ++k) {
          GraphNode *key_differs = builder.binary(peg::BinaryOperator::NotEqual,
              builder.column(edge, edge.element_->key_columns_[k]),
              make_internal_column(builder, path_alias, "__g_trail_edge_key_", slot, k));
          different = different == nullptr ? key_differs
              : builder.binary(peg::BinaryOperator::LogicalOr, different, key_differs);
        }
        builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr,
            builder.binary(peg::BinaryOperator::LessEqual,
                builder.column(path_alias, ObString::make_string("__g_depth")),
                builder.integer(slot)), different), where);
      }
    }
  }
  if (OB_SUCC(ret) && unrolled_edges != nullptr) {
    for (int64_t i = 0; OB_SUCC(ret) && i < unrolled_edges->count(); ++i) {
      ret = fixed_edges.push_back(unrolled_edges->at(i));
    }
  }
  if (OB_SUCC(ret) && path_desc.path_mode_ == GraphPathMode::TRAIL) {
    ret = append_distinct_element_conditions(builder, fixed_edges, where);
  }
  if (OB_SUCC(ret) && path_desc.path_mode_ == GraphPathMode::ACYCLIC) {
    ObArray<GraphBinding> vertices;
    // Segment boundaries are already history positions. In particular a zero
    // hop has ONE vertex, not separate source and target positions.
    for (int64_t i = 0; OB_SUCC(ret) && i < actual.count(); i += 2) {
      if (i == quantified_index - 1 || i == quantified_index + 1) { continue; }
      if (OB_FAIL(vertices.push_back(actual.at(i)))) {
      } else if (path_alias != nullptr) {
        for (int64_t slot = 0; slot <= path_desc.upper_bound_; ++slot) {
          const GraphBinding &mapping = opposite_pattern != nullptr && slot % 2 == 1
              ? *opposite_pattern : source;
          append_vertex_history_condition(builder, actual.at(i), mapping, path_alias, slot, where);
        }
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && unrolled_vertices != nullptr
         && i < unrolled_vertices->count(); ++i) {
      ret = vertices.push_back(unrolled_vertices->at(i));
    }
    if (OB_SUCC(ret)) { ret = append_distinct_element_conditions(builder, vertices, where); }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < patterns.count(); ++i) {
    if (i >= quantified_index - 1 && i <= quantified_index + 1) { continue; }
    if (path_alias != nullptr && i < quantified_index - 1) { continue; }
    GraphNode *filter = graph_optional(peg::graph_pattern_filter(*graph_child(chain, i)));
    if (filter != nullptr) {
      ObArray<GraphExprBinding> filter_bindings;
      for (int64_t j = 0; OB_SUCC(ret) && j < patterns.count(); ++j) {
        ret = add_expr_binding(filter_bindings, *patterns.at(j).variable_,
            i == j ? GraphExprBindingKind::SCALAR : GraphExprBindingKind::FORBIDDEN,
            &actual.at(j), nullptr, -1, j % 2 == 1);
      }
      GraphNode *condition = nullptr;
      GraphExprRewriter rewriter(builder, graph, database_name, filter_bindings,
                                nullptr, true, false);
      if (OB_SUCC(ret) && OB_FAIL(rewriter.rewrite(*filter, condition))) {
      } else if (OB_SUCC(ret)) {
        builder.append_condition(condition, where);
      }
    }
  }
  return OB_SUCC(ret) ? builder.error() : ret;
}

// Seed the loop from complete prefix bindings, not every vertex in the graph.
// Carry typed keys through recursion so parallel prefixes keep their identity
// and filters (including correlated/volatile expressions) run only here.
int build_graph_prefix_seed(GraphRelationBuilder &builder,
                            const GraphSchema &graph,
                            const ObString &database_name,
                            GraphNode &chain,
                            const ObIArray<GraphBinding> &patterns,
                            int64_t quantified_index,
                            const GraphBinding &seed,
                            GraphNode *frontier_alias,
                            GraphNode *&from,
                            GraphNode *&where,
                            ObIArray<GraphNodeRef> &anchor_keys,
                            ObIArray<GraphNodeRef> &recursive_keys,
                            ObIArray<GraphNodeRef> &key_names)
{
  int ret = OB_SUCCESS;
  ObArray<GraphBinding> prefix;
  for (int64_t i = 0; OB_SUCC(ret) && i < quantified_index; ++i) {
    GraphBinding binding = patterns.at(i);
    if (i == quantified_index - 1) {
      binding = seed;
    } else {
      ret = make_composed_alias(builder, chain, "__g_prefix_", i, binding.variable_);
    }
    if (OB_SUCC(ret)) { ret = prefix.push_back(binding); }
  }
  GraphNode *extended = builder.list(peg::NodeKind::FromList);
  if (OB_SUCC(ret) && extended == nullptr) {
    ret = builder.error();
  } else if (OB_SUCC(ret)) {
    // Preserve the seed's constant-false history-type join, if present.
    extended = builder.list_set(extended, 0, graph_child(*from, 0));
    for (int64_t i = 0; i < quantified_index - 1; ++i) {
      extended = builder.list_set(extended, i + 1, builder.relation(prefix.at(i)));
    }
    from = extended;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < quantified_index - 1; ++i) {
    const GraphBinding &binding = prefix.at(i);
    for (int64_t k = 0; OB_SUCC(ret) && k < binding.element_->key_count_; ++k) {
      GraphNode *name = builder.internal_identifier("__g_prefix_key_", i, k);
      if (name == nullptr) {
        ret = builder.error();
      } else if (OB_FAIL(anchor_keys.push_back(GraphNodeRef{
                     builder.column(binding, binding.element_->key_columns_[k])}))) {
      } else if (OB_FAIL(recursive_keys.push_back(GraphNodeRef{
                     builder.column(frontier_alias, graph_node_name(*name))}))) {
      } else if (OB_FAIL(key_names.push_back(GraphNodeRef{name}))) {
      }
    }
    GraphNode *filter = graph_optional(peg::graph_pattern_filter(*graph_child(chain, i)));
    if (OB_SUCC(ret) && filter != nullptr) {
      // The complete graph namespace was checked before lowering, so unknown
      // names here can only be genuine outer references, not other variables.
      GraphNode *condition = nullptr;
      if (OB_FAIL(rewrite_graph_filter(builder, graph, database_name, filter,
                  *patterns.at(i).variable_, &binding, nullptr, nullptr, false, condition))) {
      } else {
        builder.append_condition(condition, where);
      }
    }
  }
  for (int64_t i = 1; OB_SUCC(ret) && i < quantified_index - 1; i += 2) {
    const GraphBinding &edge = prefix.at(i);
    const bool reverse = peg::graph_pattern_direction(*graph_child(chain, i)) == 1;
    const GraphBinding &src = prefix.at(reverse ? i + 1 : i - 1);
    const GraphBinding &dst = prefix.at(reverse ? i - 1 : i + 1);
    if (edge.element_->source_id_ != src.element_->id_
        || edge.element_->destination_id_ != dst.element_->id_) {
      builder.append_condition(builder.false_value(), where);
    } else {
      for (int64_t k = 0; k < src.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, edge.element_->source_columns_[k]),
            builder.column(src, src.element_->key_columns_[k])), where);
      }
      for (int64_t k = 0; k < dst.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, edge.element_->destination_columns_[k]),
            builder.column(dst, dst.element_->key_columns_[k])), where);
      }
    }
  }
  return OB_SUCC(ret) ? builder.error() : ret;
}

// The recursive anchor/step already verify vertex existence. When results use
// integral vertex keys, their values are exactly represented in the path row.
// Rewrite those keys even beside property projections, so ORDER BY keys can
// run before property lookups. If there are no properties, omit both lookups.
// Do not generalize
// this to collation/tolerance equality: an edge's stored key can compare equal
// to a vertex key while having a different representation (e.g. "a" vs "A").
int rewrite_graph_key_projections(GraphRelationBuilder &builder,
                                  const GraphBinding &source,
                                  const GraphBinding &target,
                                  GraphNode *path_alias,
                                  GraphNode *&projects,
                                  bool &replaced)
{
  int ret = OB_SUCCESS;
  bool safe = true;
  bool keys_only = true;
  replaced = false;
  const GraphBinding *bindings[] = {&source, &target};
  const char *prefixes[] = {"__g_source_key_", "__g_current_key_"};
  ObArray<GraphNodeRef> pending;
  ObArray<GraphNodeRef> columns;
  ObArray<GraphNodeRef> replacements;
  for (int64_t b = 0; safe && b < ARRAYSIZEOF(bindings); ++b) {
    for (int64_t k = 0; safe && k < bindings[b]->element_->key_count_; ++k) {
      const ObColumnSchemaV2 *column = bindings[b]->table_->get_column_schema(
          bindings[b]->element_->key_columns_[k]);
      safe = column != nullptr && ob_is_integer_type(column->get_data_type());
    }
  }
  if (safe && OB_FAIL(pending.push_back(GraphNodeRef{projects}))) {
  }
  while (OB_SUCC(ret) && safe && !pending.empty()) {
    GraphNode *node = pending.at(pending.count() - 1).node_;
    pending.pop_back();
    if (node == nullptr) { continue; }
    if (graph_qualified_column(*node)) {
      for (int64_t b = 0; OB_SUCC(ret) && safe && b < ARRAYSIZEOF(bindings); ++b) {
        const GraphBinding &binding = *bindings[b];
        if (graph_name_equal(graph_node_name(*graph_column_qualifier(*node)),
                             graph_node_name(*binding.variable_))) {
          int64_t key = 0;
          for (; key < binding.element_->key_count_; ++key) {
            const ObColumnSchemaV2 *column = binding.table_->get_column_schema(
                binding.element_->key_columns_[key]);
            if (graph_name_equal(graph_node_name(*graph_column_name(*node)),
                                 column->get_column_name_str())) { break; }
          }
          if (key == binding.element_->key_count_) {
            keys_only = false;
          } else if (OB_FAIL(columns.push_back(GraphNodeRef{node}))) {
          } else if (OB_FAIL(replacements.push_back(GraphNodeRef{
              make_internal_column(builder, path_alias, prefixes[b], key)}))) {
          }
        }
      }
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(*node).size(); ++i) {
        ret = pending.push_back(GraphNodeRef{graph_child(*node, i)});
      }
    }
  }
  if (OB_SUCC(ret) && builder.error() != OB_SUCCESS) { ret = builder.error(); }
  if (OB_SUCC(ret) && safe) {
    projects = builder.rewrite(*projects, columns, replacements);
    replaced = keys_only;
  }
  return ret;
}

// Removing the relational ANY SHORTEST selector is safe only when the native
// feedback loop can produce the complete result without endpoint lookups.
// Prove the same key-only condition used by rewrite_graph_key_projections()
// before the generated CTE is resolved, so the path descriptor never promises
// a native-only optimization for a property-producing result.
int can_project_shortest_feedback_keys(const GraphBinding &source,
                                       const GraphBinding &target,
                                       GraphNode &projects,
                                       bool &can_project)
{
  int ret = OB_SUCCESS;
  can_project = true;
  const GraphBinding *bindings[] = {&source, &target};
  ObArray<GraphNode *> pending;
  for (int64_t b = 0; can_project && b < ARRAYSIZEOF(bindings); ++b) {
    for (int64_t k = 0; can_project && k < bindings[b]->element_->key_count_; ++k) {
      const ObColumnSchemaV2 *column = bindings[b]->table_->get_column_schema(
          bindings[b]->element_->key_columns_[k]);
      can_project = column != nullptr && ob_is_integer_type(column->get_data_type());
    }
  }
  if (can_project && OB_FAIL(pending.push_back(&projects))) {
  }
  while (OB_SUCC(ret) && can_project && !pending.empty()) {
    GraphNode *node = pending.at(pending.count() - 1);
    pending.pop_back();
    if (node == nullptr) {
      continue;
    } else if (graph_qualified_column(*node)) {
      for (int64_t b = 0; can_project && b < ARRAYSIZEOF(bindings); ++b) {
        const GraphBinding &binding = *bindings[b];
        if (graph_name_equal(graph_node_name(*graph_column_qualifier(*node)),
                             graph_node_name(*binding.variable_))) {
          bool is_key = false;
          for (int64_t k = 0; !is_key && k < binding.element_->key_count_; ++k) {
            const ObColumnSchemaV2 *column = binding.table_->get_column_schema(
                binding.element_->key_columns_[k]);
            is_key = column != nullptr
                && graph_name_equal(graph_node_name(*graph_column_name(*node)),
                                    column->get_column_name_str());
          }
          can_project = is_key;
        }
      }
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(*node).size(); ++i) {
        ret = pending.push_back(graph_child(*node, i));
      }
    }
  }
  return ret;
}

int build_recursive_graph_match(GraphRelationBuilder &builder,
                                const GraphSchema &graph,
                                const ObString &database_name,
                                const GraphPathDesc &path_desc,
                                const ObString *adjacency_index,
                                const GraphBinding &source_pattern,
                                const GraphBinding &edge_pattern,
                                const GraphBinding &target_pattern,
                                GraphNode *source_filter,
                                GraphNode *edge_filter,
                                GraphNode *target_filter,
                                GraphNode *shape,
                                GraphNode &projects,
                                GraphNode *&select,
                                GraphNode *composed_chain = nullptr,
                                const ObIArray<GraphBinding> *composed_bindings = nullptr,
                                int64_t quantified_index = 1,
                                const GraphBinding *opposite_pattern = nullptr)
{
  int ret = OB_SUCCESS;
  static const ObString CTE_NAME = ObString::make_string("__g_walk_frontier");
  static const ObString DEPTH_NAME = ObString::make_string("__g_depth");
  static const char *SOURCE_KEY_PREFIX = "__g_source_key_";
  static const char *CURRENT_KEY_PREFIX = "__g_current_key_";
  static const char *OTHER_KEY_PREFIX = "__g_other_key_";
  static const char *TRAIL_EDGE_KEY_PREFIX = "__g_trail_edge_key_";
  static const char *EDGE_PROPERTY_PREFIX = "__g_edge_property_";
  static const char *EDGE_COUNT_PREFIX = "__g_edge_non_null_count_";
  static const ObString EDGE_IDENTITY_NAME = ObString::make_string("__g_edge_identity");
  static const ObString REVERSE_STEPS_NAME = ObString::make_string("__g_reverse_steps");
  const bool keep_orientation = path_desc.direction_ == GraphPathDirection::BOTH
      && path_desc.row_shape_ == GraphPathRowShape::PER_STEP && opposite_pattern == nullptr;
  const bool alternating = opposite_pattern != nullptr;
  const GraphBinding &current_pattern = alternating ? source_pattern : target_pattern;

  GraphNode *seed_alias = builder.identifier(ObString::make_string("__g_seed_vertex"));
  GraphNode *frontier_alias = builder.identifier(ObString::make_string("__g_frontier"));
  GraphNode *edge_alias = builder.identifier(ObString::make_string("__g_step_edge"));
  GraphNode *step_vertex_alias = builder.identifier(ObString::make_string("__g_step_vertex"));
  GraphNode *path_alias = builder.identifier(ObString::make_string("__g_path"));
  GraphNode *result_source_alias = builder.identifier(ObString::make_string("__g_result_source"));
  GraphNode *result_target_alias = builder.identifier(ObString::make_string("__g_result_target"));
  GraphBinding seed = {source_pattern.element_, source_pattern.table_, seed_alias};
  GraphBinding edge = {edge_pattern.element_, edge_pattern.table_, edge_alias};
  GraphBinding step_vertex = {current_pattern.element_, current_pattern.table_, step_vertex_alias};
  GraphBinding other_vertex = alternating ? *opposite_pattern : current_pattern;
  GraphBinding other_types = other_vertex;
  if (alternating) {
    GraphNode *filters = builder.list(peg::NodeKind::ExprList);
    if (filters == nullptr) {
      ret = builder.error();
    } else {
      filters = builder.list_set(filters, 0, source_filter == nullptr ? nullptr : builder.clone(*source_filter));
      filters = builder.list_set(filters, 1, edge_filter == nullptr ? nullptr : builder.clone(*edge_filter));
      filters = builder.list_set(filters, 2, target_filter == nullptr ? nullptr : builder.clone(*target_filter));
      GraphNode &scope = composed_chain == nullptr ? *filters : *composed_chain;
      if (OB_FAIL(make_composed_alias(builder, scope, "__g_other_vertex_", 0, other_vertex.variable_))) {
      } else if (OB_FAIL(make_composed_alias(builder, scope, "__g_other_key_types_", 0, other_types.variable_))) {
      }
    }
  }
  GraphBinding result_source = {source_pattern.element_, source_pattern.table_, result_source_alias};
  GraphBinding result_target = {target_pattern.element_, target_pattern.table_, result_target_alias};
  GraphBinding history_types = {edge_pattern.element_, edge_pattern.table_,
      builder.identifier(ObString::make_string("__g_history_key_types"))};

  bool need_match_number = false;
  bool need_edge_identity = false;
  const bool need_trail_history = path_desc.path_mode_ == GraphPathMode::TRAIL;
  const bool need_edge_history = path_desc.needs_edge_key_history();
  ObSEArray<const GraphProperty *, 4> edge_properties;
  ObArray<const GraphProperty *> counted_properties;
  if (OB_SUCC(ret) && OB_FAIL(collect_path_projection_requirements(
          projects, graph, edge_pattern, need_match_number,
          need_edge_identity, edge_properties, counted_properties))) {
  }

  ObSEArray<GraphNodeRef, 32> anchor_exprs;
  ObSEArray<GraphNodeRef, 32> recursive_exprs;
  ObSEArray<GraphNodeRef, 32> cte_column_names;
  ObArray<GraphNodeRef> prefix_recursive_keys;
  if (OB_SUCC(ret)) {
    ret = anchor_exprs.push_back(GraphNodeRef{builder.integer(0)});
  }
  if (OB_SUCC(ret)) {
    ret = cte_column_names.push_back(GraphNodeRef{builder.identifier(DEPTH_NAME)});
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < source_pattern.element_->key_count_; ++i) {
    GraphNode *name = builder.internal_identifier(SOURCE_KEY_PREFIX, 0, i);
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
            builder.column(seed, source_pattern.element_->key_columns_[i])}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{name}))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < current_pattern.element_->key_count_; ++i) {
    GraphNode *name = builder.internal_identifier(CURRENT_KEY_PREFIX, 0, i);
    GraphNode *key = builder.column(seed, source_pattern.element_->key_columns_[i]);
    if (alternating) { key = builder.choose(builder.integer(1), key, builder.null_value()); }
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
            key}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{name}))) {
    }
  }
  // TRAIL and PER_STEP keep one typed edge-key slot per possible hop. Slot N is
  // populated while expanding a frontier at depth N. Keeping key components as
  // SQL values avoids using the JSON returned by EDGE_ID() for internal
  // equality, and the recursive CTE row store accounts the extra memory.
  for (int64_t slot = 0; OB_SUCC(ret) && need_edge_history
       && slot < path_desc.upper_bound_; ++slot) {
    for (int64_t key = 0; OB_SUCC(ret) && key < edge_pattern.element_->key_count_; ++key) {
      GraphNode *name = builder.internal_identifier(TRAIL_EDGE_KEY_PREFIX, slot, key);
      if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
              builder.column(history_types, edge_pattern.element_->key_columns_[key])}))) {
      } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{name}))) {
      }
    }
  }
  if (OB_SUCC(ret) && need_edge_identity) {
    ObSEArray<GraphNodeRef, 1> no_arguments;
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
            builder.function("json_array", no_arguments)}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{
                   builder.identifier(EDGE_IDENTITY_NAME)}))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < edge_properties.count(); ++i) {
    ObSEArray<GraphNodeRef, 1> no_arguments;
    GraphNode *name = builder.internal_identifier(EDGE_PROPERTY_PREFIX, 0, i);
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
            builder.function("json_array", no_arguments)}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{name}))) {
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < counted_properties.count(); ++i) {
    if (OB_FAIL(anchor_exprs.push_back({builder.integer(0)}))) {
    } else if (OB_FAIL(cte_column_names.push_back({
        builder.internal_identifier(EDGE_COUNT_PREFIX, 0, i)}))) {
    }
  }
  if (OB_SUCC(ret) && keep_orientation) {
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{builder.integer(0)}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{
        builder.identifier(REVERSE_STEPS_NAME)}))) {
    }
  }
  // Alternating mappings retain separate typed key slots. Never UNION or CAST
  // unrelated primary keys into one common SQL type merely to carry a frontier.
  for (int64_t i = 0; OB_SUCC(ret) && alternating && i < other_vertex.element_->key_count_; ++i) {
    if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{
        builder.column(other_types, other_vertex.element_->key_columns_[i])}))) {
    } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{
        builder.internal_identifier(OTHER_KEY_PREFIX, 0, i)}))) {
    }
  }
  if (path_desc.path_mode_ == GraphPathMode::ACYCLIC) {
    for (int64_t slot = 0; OB_SUCC(ret) && slot <= path_desc.upper_bound_; ++slot) {
      const GraphBinding &types = alternating && slot % 2 == 1 ? other_types : seed;
      for (int64_t k = 0; OB_SUCC(ret) && k < types.element_->key_count_; ++k) {
        GraphNode *key = builder.column(types, types.element_->key_columns_[k]);
        // Retain the original nullable key type. Slot zero is the seed;
        // later slots are populated exactly once, when their hop is reached.
        if (slot > 0) { key = builder.choose(builder.false_value(), key, builder.null_value()); }
        if (OB_FAIL(anchor_exprs.push_back(GraphNodeRef{key}))) {
        } else if (OB_FAIL(cte_column_names.push_back(GraphNodeRef{
            builder.internal_identifier("__g_vertex_key_", slot, k)}))) {
        }
      }
    }
  }
  GraphNode *anchor = nullptr;
  if (OB_SUCC(ret)) {
    GraphNode *anchor_from = builder.list(peg::NodeKind::FromList);
    GraphNode *anchor_projects = nullptr;
    GraphNode *anchor_where = nullptr;
    GraphNode *condition = nullptr;
    if (anchor_from == nullptr) {
      ret = builder.error();
    } else {
      anchor_from = builder.list_set(anchor_from, 0, builder.relation(seed));
      if (alternating) {
        anchor_from = builder.list_set(anchor_from, 0, builder.join(graph_child(*anchor_from, 0),
            builder.relation(other_types), builder.false_value(), true));
      }
      if (need_edge_history && path_desc.upper_bound_ > 0) {
        // A constant-false outer join supplies typed NULLs without inventing a
        // CAST mapping for every SQL key type/collation. No edge row is read.
        // Recursive CTE column types are fixed by their anchor, so an untyped
        // NULL would make every later edge-history slot remain NULL.
        anchor_from = builder.list_set(anchor_from, 0,
            builder.join(graph_child(*anchor_from, 0), builder.relation(history_types), builder.false_value(), true));
      }
    }
    if (OB_SUCC(ret) && source_filter != nullptr
        && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, source_filter,
                                        *source_pattern.variable_, &seed,
                                        &edge_pattern, &target_pattern, true,
                                        condition))) {
    } else if (OB_SUCC(ret)) {
      builder.append_condition(condition, anchor_where);
    }
    if (OB_SUCC(ret) && composed_chain != nullptr && quantified_index > 1) {
      ret = build_graph_prefix_seed(builder, graph, database_name,
          *composed_chain, *composed_bindings, quantified_index, seed, frontier_alias,
          anchor_from, anchor_where, anchor_exprs, prefix_recursive_keys, cte_column_names);
    }
    if (OB_SUCC(ret) && OB_FAIL(make_project_list(builder, anchor_exprs, anchor_projects))) {
    } else if (OB_SUCC(ret) && OB_ISNULL(anchor = builder.select())) {
      ret = builder.error();
    } else if (OB_SUCC(ret)) {
      builder.force_serial(anchor);
      anchor = builder.with(anchor, peg::NodeKind::FromList, anchor_from);
      anchor = builder.with(anchor, peg::NodeKind::ProjectList, anchor_projects);
      if (anchor_where != nullptr) {
        anchor = builder.with(anchor, peg::NodeKind::Where, anchor_where);
      }
    }
  }

  GraphNode *recursive = nullptr;
  if (OB_SUCC(ret)) {
    GraphNode *recursive_from = builder.list(peg::NodeKind::FromList);
    GraphNode *recursive_projects = nullptr;
    GraphNode *recursive_where = nullptr;
    if (recursive_from == nullptr) {
      ret = builder.error();
    } else {
      recursive_from = builder.list_set(recursive_from, 0, builder.relation(CTE_NAME, frontier_alias));
      recursive_from = builder.list_set(recursive_from, 1, builder.relation(edge, adjacency_index));
      recursive_from = builder.list_set(recursive_from, 2, builder.relation(step_vertex));
      if (alternating) { recursive_from = builder.list_set(recursive_from, 3, builder.relation(other_vertex)); }
    }
    if (OB_SUCC(ret)) {
      GraphNode *depth = builder.column(frontier_alias, DEPTH_NAME);
      if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
              builder.binary(peg::BinaryOperator::Add, depth, builder.integer(1))}))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < source_pattern.element_->key_count_; ++i) {
      if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
              make_internal_column(builder, frontier_alias, SOURCE_KEY_PREFIX, i)}))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < current_pattern.element_->key_count_; ++i) {
      GraphNode *key = builder.column(step_vertex, current_pattern.element_->key_columns_[i]);
      if (alternating) {
        key = builder.choose(builder.binary(peg::BinaryOperator::Modulo, builder.column(frontier_alias, DEPTH_NAME),
                                           builder.integer(2)), key, builder.null_value());
      }
      if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
              key}))) {
      }
    }
    for (int64_t slot = 0; OB_SUCC(ret) && need_edge_history
         && slot < path_desc.upper_bound_; ++slot) {
      for (int64_t key = 0; OB_SUCC(ret) && key < edge_pattern.element_->key_count_; ++key) {
        ObSEArray<GraphNodeRef, 3> arguments;
        if (OB_FAIL(arguments.push_back(GraphNodeRef{builder.binary(
                peg::BinaryOperator::Equal,
                builder.column(frontier_alias, DEPTH_NAME),
                builder.integer(slot))}))) {
        } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                       builder.column(edge, edge_pattern.element_->key_columns_[key])}))) {
        } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                       make_internal_column(builder, frontier_alias,
                                            TRAIL_EDGE_KEY_PREFIX, slot, key)}))) {
        } else if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
                       builder.function("if", arguments)}))) {
        }
      }
    }
    if (OB_SUCC(ret) && need_edge_identity) {
      GraphNode *edge_identity = nullptr;
      ObSEArray<GraphNodeRef, 3> arguments;
      if (OB_FAIL(make_edge_identity(builder, graph, database_name,
                                     edge_pattern, edge, edge_identity))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                     builder.column(frontier_alias, EDGE_IDENTITY_NAME)}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                     builder.string(ObString::make_string("$"))}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{edge_identity}))) {
      } else if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
                     builder.function("json_array_append", arguments)}))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < edge_properties.count(); ++i) {
      ObSEArray<GraphNodeRef, 3> arguments;
      if (OB_FAIL(arguments.push_back(GraphNodeRef{
              make_internal_column(builder, frontier_alias, EDGE_PROPERTY_PREFIX, i)}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                     builder.string(ObString::make_string("$"))}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                     builder.column(edge, edge_properties.at(i)->column_id_)}))) {
      } else if (OB_FAIL(recursive_exprs.push_back(GraphNodeRef{
                     builder.function("json_array_append", arguments)}))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < counted_properties.count(); ++i) {
      ret = recursive_exprs.push_back({builder.binary(peg::BinaryOperator::Add,
          make_internal_column(builder, frontier_alias, EDGE_COUNT_PREFIX, i),
          non_null_count_increment(builder,
              builder.column(edge, counted_properties.at(i)->column_id_)))});
    }
    if (OB_SUCC(ret)) {
      builder.append_condition(builder.binary(peg::BinaryOperator::Less,
          builder.column(frontier_alias, DEPTH_NAME), builder.integer(path_desc.upper_bound_)),
          recursive_where);
      GraphNode *condition = nullptr;
      if (edge_filter != nullptr
          && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, edge_filter,
                                          *edge_pattern.variable_, &edge,
                                          &source_pattern, &target_pattern, false,
                                          condition))) {
      } else {
        builder.append_condition(condition, recursive_where);
      }
    }
    // Only slots before the current depth contain previously traversed edges.
    // For every active slot, require at least one primary-key component of the
    // candidate edge to differ. This is a per-frontier-row check, so paths that
    // happen to use the same edge remain separate paths rather than being
    // globally deduplicated.
    for (int64_t slot = 0; OB_SUCC(ret) && need_trail_history
         && slot < path_desc.upper_bound_; ++slot) {
      GraphNode *edge_differs = nullptr;
      for (int64_t key = 0; key < edge_pattern.element_->key_count_; ++key) {
        GraphNode *key_differs = builder.binary(
            peg::BinaryOperator::NotEqual,
            builder.column(edge, edge_pattern.element_->key_columns_[key]),
            make_internal_column(builder, frontier_alias,
                                 TRAIL_EDGE_KEY_PREFIX, slot, key));
        edge_differs = edge_differs == nullptr
            ? key_differs : builder.binary(peg::BinaryOperator::LogicalOr, edge_differs, key_differs);
      }
      GraphNode *slot_unused = builder.binary(
          peg::BinaryOperator::LessEqual,
          builder.column(frontier_alias, DEPTH_NAME),
          builder.integer(slot));
      builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr, slot_unused, edge_differs),
                               recursive_where);
    }
    if (OB_SUCC(ret) && alternating) {
      const bool source_is_stored_source = source_pattern.element_->id_ == edge.element_->source_id_;
      const uint64_t *primary_keys = source_is_stored_source
          ? edge.element_->source_columns_ : edge.element_->destination_columns_;
      const uint64_t *other_keys = source_is_stored_source
          ? edge.element_->destination_columns_ : edge.element_->source_columns_;
      GraphNode *odd = builder.binary(peg::BinaryOperator::Modulo, builder.column(frontier_alias, DEPTH_NAME),
                                      builder.integer(2));
      GraphNode *at_primary = builder.binary(peg::BinaryOperator::Equal, odd, builder.integer(0));
      GraphNode *at_other = builder.binary(peg::BinaryOperator::Equal, odd, builder.integer(1));
      for (int64_t i = 0; i < current_pattern.element_->key_count_; ++i) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal, builder.column(edge, primary_keys[i]),
            builder.column(step_vertex, current_pattern.element_->key_columns_[i])), recursive_where);
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal, builder.column(edge, primary_keys[i]),
            make_internal_column(builder, frontier_alias, CURRENT_KEY_PREFIX, i)), at_primary);
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < other_vertex.element_->key_count_; ++i) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal, builder.column(edge, other_keys[i]),
            builder.column(other_vertex, other_vertex.element_->key_columns_[i])), recursive_where);
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal, builder.column(edge, other_keys[i]),
            make_internal_column(builder, frontier_alias, OTHER_KEY_PREFIX, i)), at_other);
        ret = recursive_exprs.push_back(GraphNodeRef{builder.choose(odd, builder.null_value(),
            builder.column(other_vertex, other_vertex.element_->key_columns_[i]))});
      }
      builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr, at_primary, at_other), recursive_where);
    } else if (OB_SUCC(ret) && path_desc.direction_ == GraphPathDirection::BOTH) {
      GraphNode *directions[2] = {nullptr, nullptr};
      GraphNode *current_matches[2] = {nullptr, nullptr};
      GraphNode *forward_source = nullptr;
      for (int64_t orientation = 0; orientation < 2; ++orientation) {
        const uint64_t *current_columns = orientation == 0
            ? edge.element_->source_columns_ : edge.element_->destination_columns_;
        const uint64_t *next_columns = orientation == 0
            ? edge.element_->destination_columns_ : edge.element_->source_columns_;
        if (edge.element_->source_id_ != source_pattern.element_->id_
            || edge.element_->destination_id_ != target_pattern.element_->id_) {
          directions[orientation] = builder.false_value();
          current_matches[orientation] = builder.false_value();
        } else {
          for (int64_t i = 0; i < source_pattern.element_->key_count_; ++i) {
            builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
                builder.column(edge, current_columns[i]),
                make_internal_column(builder, frontier_alias, CURRENT_KEY_PREFIX, i)),
                directions[orientation]);
          }
          current_matches[orientation] = directions[orientation] == nullptr
              ? nullptr : builder.clone(*directions[orientation]);
          if (orientation == 0) { forward_source = directions[0]; }
          for (int64_t i = 0; i < target_pattern.element_->key_count_; ++i) {
            builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
                builder.column(edge, next_columns[i]),
                builder.column(step_vertex, target_pattern.element_->key_columns_[i])),
                directions[orientation]);
          }
        }
      }
      // Expose the frontier/edge predicate separately from the three-relation
      // orientation predicate. Otherwise the recursive step can form an
      // edge/vertex Cartesian product before testing adjacency. Keep the full
      // orientation predicate below, including its one-row self-loop semantics.
      builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr, current_matches[0], current_matches[1]),
                               recursive_where);
      // OR matches a physical self-loop once, not twice as UNION ALL would.
      builder.append_condition(builder.binary(peg::BinaryOperator::LogicalOr, directions[0], directions[1]), recursive_where);
      if (keep_orientation) {
        GraphNode *bit = builder.choose(forward_source == nullptr ? builder.false_value() : forward_source,
                                       builder.integer(0), builder.integer(1));
        ret = recursive_exprs.push_back(GraphNodeRef{builder.binary(peg::BinaryOperator::BitOr,
            builder.column(frontier_alias, REVERSE_STEPS_NAME),
            builder.binary(peg::BinaryOperator::ShiftLeft, bit, builder.column(frontier_alias, DEPTH_NAME)))});
      }
    } else if (OB_SUCC(ret)) {
      const bool reverse = path_desc.direction_ == GraphPathDirection::INCOMING;
      const uint64_t expected_current = reverse ? edge.element_->destination_id_
                                                : edge.element_->source_id_;
      const uint64_t expected_next = reverse ? edge.element_->source_id_
                                             : edge.element_->destination_id_;
      if (source_pattern.element_->id_ != expected_current
          || target_pattern.element_->id_ != expected_next) {
        builder.append_condition(builder.false_value(), recursive_where);
      } else {
        const uint64_t *current_columns = reverse ? edge.element_->destination_columns_
                                                  : edge.element_->source_columns_;
        const uint64_t *next_columns = reverse ? edge.element_->source_columns_
                                               : edge.element_->destination_columns_;
        for (int64_t i = 0; i < source_pattern.element_->key_count_; ++i) {
          builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
              builder.column(edge, current_columns[i]),
              make_internal_column(builder, frontier_alias, CURRENT_KEY_PREFIX, i)),
              recursive_where);
        }
        for (int64_t i = 0; i < target_pattern.element_->key_count_; ++i) {
          builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
              builder.column(edge, next_columns[i]),
              builder.column(step_vertex, target_pattern.element_->key_columns_[i])),
              recursive_where);
        }
      }
    }
    if (path_desc.path_mode_ == GraphPathMode::ACYCLIC) {
      for (int64_t slot = 0; OB_SUCC(ret) && slot <= path_desc.upper_bound_; ++slot) {
        const GraphBinding &next = alternating && slot % 2 == 1 ? other_vertex : step_vertex;
        for (int64_t k = 0; OB_SUCC(ret) && k < next.element_->key_count_; ++k) {
          GraphNode *old_key = make_internal_column(builder, frontier_alias, "__g_vertex_key_", slot, k);
          GraphNode *key = slot == 0 ? old_key : builder.choose(
              builder.binary(peg::BinaryOperator::Equal, builder.column(frontier_alias, DEPTH_NAME), builder.integer(slot - 1)),
              builder.column(next, next.element_->key_columns_[k]), old_key);
          ret = recursive_exprs.push_back(GraphNodeRef{key});
        }
        GraphNode *not_visited = nullptr;
        append_vertex_history_condition(builder, next, next, frontier_alias, slot, not_visited);
        if (alternating) {
          // At even frontier depth the next mapping is B, at odd depth A.
          // A slot from the other mapping cannot match the next identity.
          not_visited = builder.binary(peg::BinaryOperator::LogicalOr,
              builder.binary(peg::BinaryOperator::Equal,
                  builder.binary(peg::BinaryOperator::Modulo, builder.column(frontier_alias, DEPTH_NAME), builder.integer(2)),
                  builder.integer(slot % 2)), not_visited);
        }
        builder.append_condition(not_visited, recursive_where);
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < prefix_recursive_keys.count(); ++i) {
      ret = recursive_exprs.push_back(prefix_recursive_keys.at(i));
    }
    if (OB_SUCC(ret) && OB_FAIL(make_project_list(builder, recursive_exprs,
                                                  recursive_projects))) {
    } else if (OB_SUCC(ret)
               && OB_ISNULL(recursive = builder.select())) {
      ret = builder.error();
    } else if (OB_SUCC(ret)) {
      builder.force_serial(recursive);
      recursive = builder.with(recursive, peg::NodeKind::FromList, recursive_from);
      recursive = builder.with(recursive, peg::NodeKind::ProjectList, recursive_projects);
      if (recursive_where != nullptr) {
        recursive = builder.with(recursive, peg::NodeKind::Where, recursive_where);
      }
    }
  }

  GraphNode *with_list = nullptr;
  if (OB_SUCC(ret)) {
    ObArray<GraphNodeRef> members;
    if (OB_FAIL(members.push_back({anchor})) || OB_FAIL(members.push_back({recursive}))) {
    } else {
      GraphNode *set = alternating ? builder.union_all(members) : builder.feedback(anchor, recursive, path_desc);
      GraphNode *cte_query = builder.select(nullptr, nullptr, nullptr, nullptr, set, true);
      GraphNode *with_as = builder.cte(builder.identifier(CTE_NAME), cte_column_names, cte_query);
      with_list = builder.list(peg::NodeKind::WithClause, {with_as});
    }
  }

  if (OB_SUCC(ret)) {
    GraphNode *from = builder.list(peg::NodeKind::FromList);
    GraphNode *where = nullptr;
    if (from == nullptr) {
      ret = builder.error();
    } else {
      from = builder.list_set(from, 0, builder.relation(CTE_NAME, path_alias));
      from = builder.list_set(from, 1, builder.relation(result_source));
      from = builder.list_set(from, 2, builder.relation(result_target));
    }
    if (OB_SUCC(ret)) {
      builder.append_condition(builder.binary(peg::BinaryOperator::GreaterEqual,
          builder.column(path_alias, DEPTH_NAME), builder.integer(path_desc.lower_bound_)), where);
      for (int64_t i = 0; i < source_pattern.element_->key_count_; ++i) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(result_source, source_pattern.element_->key_columns_[i]),
            make_internal_column(builder, path_alias, SOURCE_KEY_PREFIX, i)), where);
      }
      const bool target_is_primary = target_pattern.element_->id_ == current_pattern.element_->id_;
      const bool target_is_other = alternating
          && target_pattern.element_->id_ == other_vertex.element_->id_;
      if (alternating && !target_is_primary && !target_is_other) {
        builder.append_condition(builder.false_value(), where);
      }
      for (int64_t i = 0; (!alternating || target_is_primary || target_is_other)
           && i < target_pattern.element_->key_count_; ++i) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(result_target, target_pattern.element_->key_columns_[i]),
            make_internal_column(builder, path_alias,
                                 target_is_other ? OTHER_KEY_PREFIX : CURRENT_KEY_PREFIX, i)), where);
      }
      GraphNode *condition = nullptr;
      if (target_filter != nullptr
          && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, target_filter,
                                          *target_pattern.variable_, &result_target,
                                          &source_pattern, &edge_pattern, false,
                                          condition))) {
      } else {
        builder.append_condition(condition, where);
      }
    }

    ObSEArray<GraphRuntimePropertyArray, 16> runtime_properties;
    GraphRuntimeGroup runtime_group;
    GraphNode *depth = builder.column(path_alias, DEPTH_NAME);
    runtime_group.count_ = depth;
    ObSEArray<GraphNodeRef, 3> if_identity_arguments;
    if (OB_SUCC(ret) && need_edge_identity) {
      if (OB_FAIL(if_identity_arguments.push_back(GraphNodeRef{
              builder.binary(peg::BinaryOperator::Equal, builder.column(path_alias, DEPTH_NAME),
                             builder.integer(0))}))) {
      } else if (OB_FAIL(if_identity_arguments.push_back(GraphNodeRef{builder.null_value()}))) {
      } else if (OB_FAIL(if_identity_arguments.push_back(GraphNodeRef{
                     builder.column(path_alias, EDGE_IDENTITY_NAME)}))) {
      } else {
        runtime_group.identity_array_ = builder.function("if", if_identity_arguments);
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < edge_properties.count(); ++i) {
      ObSEArray<GraphNodeRef, 3> arguments;
      GraphRuntimePropertyArray runtime_property;
      runtime_property.column_id_ = edge_properties.at(i)->column_id_;
      if (OB_FAIL(arguments.push_back(GraphNodeRef{
              builder.binary(peg::BinaryOperator::Equal, builder.column(path_alias, DEPTH_NAME),
                             builder.integer(0))}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{builder.null_value()}))) {
      } else if (OB_FAIL(arguments.push_back(GraphNodeRef{
                     make_internal_column(builder, path_alias, EDGE_PROPERTY_PREFIX, i)}))) {
      } else if (OB_ISNULL(runtime_property.array_ = builder.function("if", arguments))) {
        ret = builder.error();
      } else if (OB_FAIL(runtime_properties.push_back(runtime_property))) {
      }
    }
    runtime_group.property_arrays_ = &runtime_properties;
    ObArray<GraphRuntimePropertyCount> runtime_counts;
    for (int64_t i = 0; OB_SUCC(ret) && i < counted_properties.count(); ++i) {
      GraphRuntimePropertyCount count;
      count.column_id_ = counted_properties.at(i)->column_id_;
      count.count_ = make_internal_column(builder, path_alias, EDGE_COUNT_PREFIX, i);
      ret = runtime_counts.push_back(count);
    }
    runtime_group.property_counts_ = &runtime_counts;

    ObSEArray<GraphNodeRef, 8> match_ordering;
    if (need_match_number) {
      for (int64_t i = 0; OB_SUCC(ret) && i < source_pattern.element_->key_count_; ++i) {
        ret = match_ordering.push_back(GraphNodeRef{
            make_internal_column(builder, path_alias, SOURCE_KEY_PREFIX, i)});
      }
      if (OB_SUCC(ret)) {
        ret = match_ordering.push_back(GraphNodeRef{builder.column(path_alias, DEPTH_NAME)});
      }
      if (OB_SUCC(ret)) {
        ret = match_ordering.push_back(GraphNodeRef{
            builder.column(path_alias, EDGE_IDENTITY_NAME)});
      }
    }
    GraphNode *match_number = need_match_number && OB_SUCC(ret)
        ? make_row_number(builder, match_ordering) : nullptr;
    ObSEArray<GraphExprBinding, 3> expr_bindings;
    if (OB_SUCC(ret)
        && OB_FAIL(add_expr_binding(expr_bindings, *source_pattern.variable_,
                                    GraphExprBindingKind::SCALAR,
                                    &result_source, nullptr, -1, false))) {
    } else if (OB_SUCC(ret)
               && OB_FAIL(add_expr_binding(expr_bindings, *edge_pattern.variable_,
                                           GraphExprBindingKind::GROUP,
                                           &edge_pattern, nullptr, -1, true,
                                           &runtime_group))) {
    } else if (OB_SUCC(ret)
               && OB_FAIL(add_expr_binding(expr_bindings, *target_pattern.variable_,
                                           GraphExprBindingKind::SCALAR,
                                           &result_target, nullptr, -1, false))) {
    }
    ObArray<GraphBinding> composed_actual;
    if (OB_SUCC(ret) && composed_chain != nullptr) {
      ret = append_fixed_path_segments(builder, graph, database_name,
          *composed_chain, *composed_bindings, quantified_index,
          result_source, result_target, path_desc, path_alias,
          composed_actual, expr_bindings, from, where, nullptr, nullptr, opposite_pattern);
    }
    if (OB_SUCC(ret) && path_desc.row_shape_ == GraphPathRowShape::PER_STEP) {
      if (OB_ISNULL(shape)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ret = build_recursive_step_rows(builder, graph, database_name, path_desc,
            source_pattern, edge_pattern, target_pattern, result_source, result_target,
            path_alias, *from, where, *shape, projects, runtime_group, need_match_number,
            with_list, select, composed_chain == nullptr ? nullptr : &composed_actual,
            composed_chain == nullptr ? nullptr : &expr_bindings, quantified_index, opposite_pattern);
      }
      return ret;
    }
    GraphNode *rewritten_projects = nullptr;
    if (OB_SUCC(ret)
        && OB_FAIL(rewrite_graph_projects(builder, graph, database_name, projects,
                                          expr_bindings, match_number,
                                          rewritten_projects))) {
    }
    if (OB_SUCC(ret) && target_filter == nullptr && composed_chain == nullptr
        && !alternating
        && (!path_desc.any_shortest_
            || path_desc.shortest_dedup_in_feedback_)
        && path_desc.direction_ != GraphPathDirection::BOTH) {
      bool replaced = false;
      if (OB_FAIL(rewrite_graph_key_projections(builder, result_source, result_target,
                                               path_alias, rewritten_projects, replaced))) {
      } else {
        GraphNode *relation = builder.relation(CTE_NAME, path_alias);
        if (!replaced) {
          // The anchor and every step already checked these vertices under
          // the same statement snapshot. With no endpoint predicate, these
          // joins only fetch properties and cannot reject a path. LEFT JOIN
          // exposes that invariant to ordinary unique-join LIMIT pushdown:
          // rank path data first, fetch non-ranking properties for winners.
          // Keep predicates/composed/step/shortest shapes on the existing path.
          const GraphBinding *results[] = {&result_source, &result_target};
          const char *prefixes[] = {SOURCE_KEY_PREFIX, CURRENT_KEY_PREFIX};
          for (int64_t b = 0; b < ARRAYSIZEOF(results); ++b) {
            GraphNode *on = nullptr;
            for (int64_t k = 0; k < results[b]->element_->key_count_; ++k) {
              builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
                  builder.column(*results[b], results[b]->element_->key_columns_[k]),
                  make_internal_column(builder, path_alias, prefixes[b], k)), on);
            }
            relation = builder.join(relation, builder.relation(*results[b]), on, true);
          }
        }
        // Only the hop lower bound remains. Source filters ran in the anchor;
        // endpoint filters and composed/step/shortest shapes retain lookups.
        from = builder.list(peg::NodeKind::FromList);
        if (from != nullptr) { from = builder.list_set(from, 0, relation); }
        where = builder.binary(peg::BinaryOperator::GreaterEqual, builder.column(path_alias, DEPTH_NAME),
                                builder.integer(path_desc.lower_bound_));
      }
    }
    if (OB_SUCC(ret)
               && OB_ISNULL(select = builder.select())) {
      ret = builder.error();
    } else if (OB_SUCC(ret)) {
      builder.force_serial(select);
      select = builder.with(select, peg::NodeKind::WithClause, with_list);
      select = builder.with(select, peg::NodeKind::FromList, from);
      select = builder.with(select, peg::NodeKind::ProjectList, rewritten_projects);
      if (where != nullptr) {
        select = builder.with(select, peg::NodeKind::Where, where);
      }
      if (OB_SUCC(ret) && path_desc.any_shortest_
          && !path_desc.shortest_dedup_in_feedback_) {
        ret = select_shortest_matches(builder, select,
            composed_chain == nullptr ? result_source : composed_actual.at(0),
            composed_chain == nullptr ? result_target : composed_actual.at(composed_actual.count() - 1),
            builder.column(path_alias, DEPTH_NAME));
      }
    }
  }
  if (OB_SUCC(ret) && builder.error() != OB_SUCCESS) {
    ret = builder.error();
  }
  return ret;
}

int build_graph_path_branch(GraphRelationBuilder &builder,
                            const GraphSchema &graph,
                            const ObString &database_name,
                            const GraphPathDesc &path_desc,
                            const ObString *adjacency_index,
                            const GraphBinding &source_pattern,
                            const GraphBinding &edge_pattern,
                            const GraphBinding &target_pattern,
                            GraphNode *source_filter,
                            GraphNode *edge_filter,
                            GraphNode *target_filter,
                            GraphNode *shape,
                            GraphNode &projects,
                            int64_t hop,
                            int64_t step,
                            GraphNode *&select,
                            GraphNode *composed_chain = nullptr,
                            const ObIArray<GraphBinding> *composed_bindings = nullptr,
                            int64_t quantified_index = 1)
{
  int ret = OB_SUCCESS;
  ObSEArray<GraphBinding, GRAPH_PATH_MAX_HOPS + 1> vertices;
  ObSEArray<GraphBinding, GRAPH_PATH_MAX_HOPS> edges;
  const GraphElement *traversal_target = target_pattern.element_;
  const ObTableSchema *traversal_target_table = target_pattern.table_;
  const char *vertex_prefix = path_desc.direction_ == GraphPathDirection::OUTGOING
      ? "__g_walk_out_v_" : "__g_walk_in_v_";
  const char *edge_prefix = path_desc.direction_ == GraphPathDirection::OUTGOING
      ? "__g_walk_out_e_" : "__g_walk_in_e_";
  for (int64_t i = 0; OB_SUCC(ret) && i <= hop; ++i) {
    GraphBinding binding = {i == 0 ? source_pattern.element_ : traversal_target,
                            i == 0 ? source_pattern.table_ : traversal_target_table,
                            builder.internal_identifier(vertex_prefix, hop, i)};
    if (binding.element_ == nullptr || binding.table_ == nullptr || binding.variable_ == nullptr) {
      ret = builder.error() == OB_SUCCESS ? OB_ERR_UNEXPECTED : builder.error();
    } else if (OB_FAIL(vertices.push_back(binding))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < hop; ++i) {
    GraphBinding binding = {edge_pattern.element_, edge_pattern.table_,
                            builder.internal_identifier(edge_prefix, hop, i)};
    if (binding.variable_ == nullptr) {
      ret = builder.error() == OB_SUCCESS ? OB_ERR_UNEXPECTED : builder.error();
    } else if (OB_FAIL(edges.push_back(binding))) {
    }
  }
  const bool needs_separate_terminal = hop == 0
      && source_pattern.element_->id_ != target_pattern.element_->id_;
  GraphBinding separate_terminal = {target_pattern.element_, target_pattern.table_, nullptr};
  const GraphBinding *terminal = nullptr;
  if (OB_SUCC(ret)) {
    if (needs_separate_terminal) {
      separate_terminal.variable_ = builder.internal_identifier(
          path_desc.direction_ == GraphPathDirection::OUTGOING
              ? "__g_walk_out_terminal_" : "__g_walk_in_terminal_",
          hop, 0);
      terminal = &separate_terminal;
    } else {
      terminal = &vertices.at(hop);
    }
    if (terminal->element_ == nullptr || terminal->table_ == nullptr
        || terminal->variable_ == nullptr) {
      ret = builder.error() == OB_SUCCESS ? OB_ERR_UNEXPECTED : builder.error();
    }
  }
  GraphNode *from = nullptr;
  GraphNode *where = nullptr;
  if (OB_SUCC(ret)) {
    from = builder.list(peg::NodeKind::FromList);
    if (from == nullptr) {
      ret = builder.error();
    } else {
      int64_t from_index = 0;
      for (int64_t i = 0; i < vertices.count(); ++i) {
        from = builder.list_set(from, from_index++, builder.relation(vertices.at(i)));
      }
      for (int64_t i = 0; i < edges.count(); ++i) {
        from = builder.list_set(from, from_index++, builder.relation(edges.at(i), adjacency_index));
      }
      if (needs_separate_terminal) {
        from = builder.list_set(from, from_index++, builder.relation(*terminal));
      }
    }
  }
  if (OB_SUCC(ret)) {
    GraphNode *condition = nullptr;
    if (source_filter != nullptr
        && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, source_filter,
                                        *source_pattern.variable_, &vertices.at(0),
                                        &edge_pattern, &target_pattern, true,
                                        condition))) {
    } else {
      builder.append_condition(condition, where);
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < edges.count(); ++i) {
      condition = nullptr;
      if (edge_filter != nullptr
          && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, edge_filter,
                                          *edge_pattern.variable_, &edges.at(i),
                                          &source_pattern, &target_pattern, false,
                                          condition))) {
      } else {
        builder.append_condition(condition, where);
      }
    }
    condition = nullptr;
      if (OB_SUCC(ret) && target_filter != nullptr
        && OB_FAIL(rewrite_graph_filter(builder, graph, database_name, target_filter,
                                        *target_pattern.variable_, terminal,
                                        &source_pattern, &edge_pattern, false,
                                        condition))) {
    } else if (OB_SUCC(ret)) {
      builder.append_condition(condition, where);
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < edges.count(); ++i) {
    const GraphBinding &current = vertices.at(i);
    const GraphBinding &edge = edges.at(i);
    const GraphBinding &next = vertices.at(i + 1);
    const bool reverse = path_desc.direction_ == GraphPathDirection::INCOMING;
    const uint64_t expected_current = reverse ? edge.element_->destination_id_ : edge.element_->source_id_;
    const uint64_t expected_next = reverse ? edge.element_->source_id_ : edge.element_->destination_id_;
    if (current.element_->id_ != expected_current || next.element_->id_ != expected_next) {
      builder.append_condition(builder.false_value(), where);
    } else {
      const uint64_t *current_columns = reverse ? edge.element_->destination_columns_
                                                : edge.element_->source_columns_;
      const uint64_t *next_columns = reverse ? edge.element_->source_columns_
                                             : edge.element_->destination_columns_;
      for (int64_t k = 0; k < current.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, current_columns[k]),
            builder.column(current, current.element_->key_columns_[k])), where);
      }
      for (int64_t k = 0; k < next.element_->key_count_; ++k) {
        builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
            builder.column(edge, next_columns[k]),
            builder.column(next, next.element_->key_columns_[k])), where);
      }
    }
  }
  if (OB_SUCC(ret) && path_desc.path_mode_ == GraphPathMode::TRAIL
      && OB_FAIL(append_distinct_element_conditions(builder, edges, where))) {
  }
  if (OB_SUCC(ret) && path_desc.path_mode_ == GraphPathMode::ACYCLIC
      && OB_FAIL(append_distinct_element_conditions(builder, vertices, where))) {
  }
  if (OB_SUCC(ret) && needs_separate_terminal) {
    builder.append_condition(builder.false_value(), where);
  }
  if (OB_SUCC(ret) && (hop < path_desc.lower_bound_ || hop > path_desc.upper_bound_)) {
    builder.append_condition(builder.false_value(), where);
  }
  ObSEArray<GraphExprBinding, 8> expr_bindings;
  GraphNode *match_number = nullptr;
  if (OB_SUCC(ret)) {
    match_number = make_match_number(builder, vertices, edges, hop,
                                     path_desc.lower_bound_, path_desc.upper_bound_);
    if (path_desc.row_shape_ == GraphPathRowShape::PER_MATCH) {
      if (OB_FAIL(add_expr_binding(expr_bindings, *source_pattern.variable_,
                                   GraphExprBindingKind::SCALAR, &vertices.at(0), nullptr,
                                   -1, false))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, *edge_pattern.variable_,
                                          GraphExprBindingKind::GROUP, &edge_pattern, &edges,
                                          -1, true))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, *target_pattern.variable_,
                                          GraphExprBindingKind::SCALAR, terminal, nullptr,
                                          -1, false))) {
      }
    } else if (shape == nullptr || peg::graph_shape_iterators(*shape).size() != 3 || step < 0
               || step > hop + (composed_chain == nullptr ? 0 : (graph_children(*composed_chain).size() - 3) / 2)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const bool zero_hop = hop == 0;
      // Composed iteration bindings are replaced below using whole-path step
      // positions. Use a valid temporary segment binding while constructing
      // the common source/group/target expression namespace.
      const int64_t segment_step = composed_chain == nullptr ? step : (zero_hop ? 0 : 1);
      const GraphExprBindingKind edge_kind = zero_hop ? GraphExprBindingKind::NULL_SCALAR
                                                       : GraphExprBindingKind::SCALAR;
      const GraphExprBindingKind target_kind = zero_hop ? GraphExprBindingKind::NULL_SCALAR
                                                         : GraphExprBindingKind::SCALAR;
      if (OB_FAIL(add_expr_binding(expr_bindings, peg::graph_shape_iterators(*shape)[0],
                                   GraphExprBindingKind::SCALAR,
                                   &vertices.at(zero_hop ? 0 : segment_step - 1), nullptr,
                                   zero_hop ? 1 : 2 * step - 1, false))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, peg::graph_shape_iterators(*shape)[1], edge_kind,
                                          zero_hop ? nullptr : &edges.at(segment_step - 1), nullptr,
                                          zero_hop ? -1 : 2 * step, true))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, peg::graph_shape_iterators(*shape)[2], target_kind,
                                          zero_hop ? nullptr : &vertices.at(segment_step), nullptr,
                                          zero_hop ? -1 : 2 * step + 1, false))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, *source_pattern.variable_,
                                          GraphExprBindingKind::SCALAR, &vertices.at(0), nullptr,
                                          -1, false))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, *target_pattern.variable_,
                                          GraphExprBindingKind::SCALAR, terminal, nullptr,
                                          -1, false))) {
      } else if (OB_FAIL(add_expr_binding(expr_bindings, *edge_pattern.variable_,
                                          GraphExprBindingKind::GROUP, &edge_pattern, &edges,
                                          -1, true))) {
      }
    }
  }
  ObArray<GraphBinding> composed_actual;
  if (OB_SUCC(ret) && composed_chain != nullptr) {
    ret = append_fixed_path_segments(builder, graph, database_name,
        *composed_chain, *composed_bindings, quantified_index,
        vertices.at(0), *terminal, path_desc, nullptr,
        composed_actual, expr_bindings, from, where, &edges, &vertices);
  }
  ObArray<GraphConditionalBinding> from_alternatives;
  ObArray<GraphConditionalBinding> edge_alternatives;
  ObArray<GraphConditionalBinding> to_alternatives;
  GraphNode *qualified_base_from = nullptr;
  GraphNode *qualified_base_relation = nullptr;
  if (OB_SUCC(ret) && composed_chain != nullptr
      && path_desc.row_shape_ == GraphPathRowShape::PER_STEP) {
    // Enumerate steps after qualifying the one heterogeneous path, rather
    // than copying the path query (and its volatile filters) into each step.
    qualified_base_from = builder.clone(*from);
    qualified_base_relation = graph_child(*from, 0);
    for (int64_t i = 1; i < graph_children(*from).size(); ++i) {
      qualified_base_relation = builder.join(
          qualified_base_relation, graph_child(*from, i), builder.integer(1));
    }
    const int64_t step_count = hop + (graph_children(*composed_chain).size() - 3) / 2;
    const ObString step_name = ObString::make_string("__g_step");
    GraphNode *step_alias = builder.identifier(ObString::make_string("__g_steps"));
    GraphNode *step_number = builder.column(step_alias, step_name);
    ObArray<GraphNodeRef> step_branches;
    for (int64_t i = 0; OB_SUCC(ret) && i < step_count; ++i) {
      GraphNode *projection = builder.list(peg::NodeKind::ProjectList,
          {builder.project(builder.integer(i + 1), builder.identifier(step_name))});
      ret = step_branches.push_back({builder.select(projection, nullptr, nullptr, nullptr, nullptr, true)});
    }
    if (OB_SUCC(ret) && builder.error() == OB_SUCCESS) {
      GraphNode *step_query = step_count == 1 ? step_branches.at(0).node_
          : builder.select(nullptr, nullptr, nullptr, nullptr, builder.union_all(step_branches), true);
      GraphNode *step_relation = builder.derived(step_query, step_alias);
      from = builder.list(peg::NodeKind::FromList,
          {builder.join(qualified_base_relation, step_relation, builder.integer(1))});
    }
    ObArray<GraphNodeRef> ordering;
    int64_t position = 1;
    for (int64_t i = 1; OB_SUCC(ret) && i < composed_actual.count(); i += 2) {
      const int64_t edge_count = i == quantified_index ? edges.count() : 1;
      for (int64_t j = 0; OB_SUCC(ret) && j < edge_count; ++j, ++position) {
        const GraphBinding &left = i == quantified_index ? vertices.at(j) : composed_actual.at(i - 1);
        const GraphBinding &edge = i == quantified_index ? edges.at(j) : composed_actual.at(i);
        const GraphBinding &right = i == quantified_index ? vertices.at(j + 1) : composed_actual.at(i + 1);
        GraphNode *condition = builder.binary(peg::BinaryOperator::Equal, step_number, builder.integer(position));
        if (OB_FAIL(from_alternatives.push_back(GraphConditionalBinding{left, condition}))) {
        } else if (OB_FAIL(edge_alternatives.push_back(GraphConditionalBinding{edge, condition}))) {
        } else if (OB_FAIL(to_alternatives.push_back(GraphConditionalBinding{right, condition}))) {
        }
        for (int64_t k = 0; OB_SUCC(ret) && k < edge.element_->key_count_; ++k) {
          ret = ordering.push_back(GraphNodeRef{
              builder.column(edge, edge.element_->key_columns_[k])});
        }
      }
    }
    if (OB_SUCC(ret)) {
      expr_bindings.at(0).conditional_ = &from_alternatives;
      expr_bindings.at(1).conditional_ = &edge_alternatives;
      expr_bindings.at(2).conditional_ = &to_alternatives;
      for (int64_t i = 0; i < 3; ++i) {
        expr_bindings.at(i).kind_ = GraphExprBindingKind::SCALAR;
        expr_bindings.at(i).element_number_expr_ = builder.binary(peg::BinaryOperator::Add,
            builder.binary(peg::BinaryOperator::Multiply, step_number, builder.integer(2)), builder.integer(i - 1));
      }
      // All step copies order the complete edge sequence, including fixed
      // edges. A dense rank therefore names the same path in every copy.
      match_number = builder.binary(peg::BinaryOperator::Add,
          builder.binary(peg::BinaryOperator::Multiply,
              builder.binary(peg::BinaryOperator::Subtract, make_row_number(builder, ordering, nullptr, true),
                             builder.integer(1)),
              builder.integer(path_desc.upper_bound_ - path_desc.lower_bound_ + 1)),
          builder.integer(hop - path_desc.lower_bound_ + 1));
    }
  }
  GraphNode *rewritten_projects = nullptr;
  if (OB_SUCC(ret) && OB_FAIL(rewrite_graph_projects(builder, graph, database_name,
                                                      projects, expr_bindings,
                                                      match_number, rewritten_projects))) {
  } else if (OB_SUCC(ret)) {
    select = builder.select();
    if (select == nullptr) {
      ret = builder.error();
    } else {
      builder.force_serial(select);
      select = builder.with(select, peg::NodeKind::FromList, from);
      select = builder.with(select, peg::NodeKind::ProjectList, rewritten_projects);
      if (qualified_base_from != nullptr) {
        ret = qualify_paths_before_steps(builder, *qualified_base_from, where,
            qualified_base_relation, select,
            path_desc.any_shortest_ ? &composed_actual.at(0) : nullptr,
            path_desc.any_shortest_ ? &composed_actual.at(composed_actual.count() - 1) : nullptr,
            builder.integer(hop));
      } else if (where != nullptr) {
        select = builder.with(select, peg::NodeKind::Where, where);
      }
      if (OB_SUCC(ret) && path_desc.any_shortest_ && qualified_base_from == nullptr) {
        ret = select_shortest_matches(builder, select,
            composed_chain == nullptr ? vertices.at(0) : composed_actual.at(0),
            composed_chain == nullptr ? *terminal : composed_actual.at(composed_actual.count() - 1),
            builder.integer(hop));
      }
    }
  }
  if (OB_SUCC(ret) && builder.error() != OB_SUCCESS) {
    ret = builder.error();
  }
  return ret;
}
// The generated frontier has exactly one consumer, including PER_STEP (steps
// share that consumer). Inline that internal relation once before generic CTE
// rewrites: unlike duplicating a user CTE, this cannot multiply volatile seed
// evaluations, and it keeps correlated seed parameters in their rescan scope.
int inline_graph_frontier(ObSelectStmt &query, ObSQLSessionInfo &session,
                          ObRawExprFactory &expr_factory)
{
  int ret = OB_SUCCESS;
  ObArray<ObDMLStmt::TempTableInfo> tables;
  if (OB_FAIL(query.collect_temp_table_infos(tables))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); ++i) {
    ObDMLStmt::TempTableInfo &info = tables.at(i);
    if (info.temp_table_query_ == nullptr || !info.temp_table_query_->is_recursive_union()) {
      continue;
    } else if (OB_UNLIKELY(info.table_items_.count() != 1 || info.upper_stmts_.count() != 1)
               || OB_ISNULL(info.table_items_.at(0)) || OB_ISNULL(info.upper_stmts_.at(0))) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("generated graph frontier must have one consumer", K(ret));
    } else {
      info.table_items_.at(0)->type_ = TableItem::GENERATED_TABLE;
      if (OB_FAIL(info.temp_table_query_->formalize_stmt(&session, false))) {
      } else if (OB_FAIL(info.temp_table_query_->formalize_stmt_expr_reference(&expr_factory, &session))) {
      } else if (OB_FAIL(info.upper_stmts_.at(0)->formalize_stmt_expr_reference(&expr_factory, &session))) {
      }
    }
  }
  return ret;
}
} // namespace

namespace {
int64_t graph_bound_value(const peg::Node &node)
{
  // The PEG numeric parser keeps values beyond uint64_t as Number syntax.
  // Such a bound exceeds the supported path range; its integer slot is not
  // meaningful and must never be interpreted as zero hops.
  if (node.kind() != peg::NodeKind::Int && node.kind() != peg::NodeKind::Uint) {
    return INT64_MAX;
  }
  const uint64_t value = peg::integer_literal_value(node);
  return value > static_cast<uint64_t>(INT64_MAX) ? INT64_MAX : static_cast<int64_t>(value);
}

class GraphSchemaSessionScope final
{
public:
  explicit GraphSchemaSessionScope(ObSchemaGetterGuard &guard)
      : guard_(guard), previous_(guard.get_session_id()) { guard_.set_session_id(0); }
  ~GraphSchemaSessionScope() { guard_.set_session_id(previous_); }
private:
  ObSchemaGetterGuard &guard_;
  int64_t previous_;
};

class GraphPathDescriptionScope final
{
public:
  GraphPathDescriptionScope(const GraphPathDesc *&slot, const GraphPathDesc *description)
      : slot_(slot), previous_(slot) { slot_ = description; }
  ~GraphPathDescriptionScope() { slot_ = previous_; }
private:
  const GraphPathDesc *&slot_;
  const GraphPathDesc *previous_;
};
} // namespace

int ObDMLResolver::resolve_graph_table(const peg::Node &table_wrapper, TableItem *&table_item)
{
  int ret = OB_SUCCESS;
  GraphNode &node = peg::table_source(table_wrapper);
  GraphNode &graph_name = peg::graph_table_graph(node);
  table_item = nullptr;
  ObString name;
  ObString database_name;
  uint64_t database_id = OB_INVALID_ID;
  const GraphSchema *graph = nullptr;
  GraphPathMode path_mode = GraphPathMode::WALK;
  ObSEArray<GraphBinding, 8> bindings;
  if (params_.resolver_scope_stmt_type_ == T_CREATE_VIEW || params_.is_in_view_) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "GRAPH_TABLE in persistent views");
  } else if (!get_stmt()->is_select_stmt()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "GRAPH_TABLE as a DML target");
  } else if (node.kind() != peg::NodeKind::GraphTable) {
    ret = OB_ERR_UNEXPECTED;
  } else if (peg::graph_table_mode(node) == static_cast<uint8_t>(GraphPathMode::SIMPLE)) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "SIMPLE graph path mode");
  } else if (OB_FAIL(resolve_table_relation_node(&graph_name, name, database_name))) {
  } else if (OB_FAIL(schema_checker_->get_database_id(database_name, database_id))) {
  } else if (database_id != session_info_->get_database_id()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "cross-database GRAPH_TABLE");
  } else if (OB_FAIL(schema_checker_->get_schema_guard()->get_graph_schema(database_id, name, graph))) {
  } else if (graph == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
    ObCStringHelper helper;
    LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database_name), helper.convert(name));
  } else {
    path_mode = static_cast<GraphPathMode>(peg::graph_table_mode(node));
    GraphNode &chain = peg::graph_table_pattern_node(node);
    GraphNode *shape = graph_optional(peg::graph_table_shape(node));
    GraphNode &projects = peg::graph_table_projects_node(node);
    const bool any_shortest = peg::graph_table_any_shortest(node);
    int64_t quantified_segments = 0;
    int64_t quantified_index = 1;
    GraphNode *quantifier = nullptr;
    if (graph_children(chain).size() < 1 || graph_children(chain).size() > 33 || (graph_children(chain).size() % 2) == 0) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "graph chains longer than 16 edges");
    }
    for (int64_t i = 1; OB_SUCC(ret) && i < graph_children(chain).size(); i += 2) {
      GraphNode *candidate = graph_optional(peg::graph_pattern_quantifier(*graph_child(chain, i)));
      if (candidate != nullptr) {
        ++quantified_segments;
        quantifier = candidate;
        quantified_index = i;
      }
    }
    if (OB_SUCC(ret) && quantified_segments > 1) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "multiple or nested quantified graph path segments");
    } else if (OB_SUCC(ret) && shape != nullptr && peg::graph_shape_kind(*shape) == 2) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "ONE ROW PER VERTEX graph results");
    } else if (OB_SUCC(ret) && quantified_segments == 0
               && shape != nullptr && peg::graph_shape_kind(*shape) != 0) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "path row shapes without a quantified graph segment");
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(chain).size(); ++i) {
      GraphNode &pattern = *graph_child(chain, i);
      GraphBinding binding = {nullptr, nullptr, &peg::graph_pattern_variable(pattern)};
      if ((i % 2) == 1 && peg::graph_pattern_direction(pattern) != 0 && peg::graph_pattern_direction(pattern) != 1
          && !(peg::graph_pattern_direction(pattern) == 2 && quantifier != nullptr && i == quantified_index)) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "unquantified undirected graph path segments");
      } else {
        binding.element_ = graph->get_element(graph_node_name(peg::graph_pattern_label(pattern)));
      }
      if (OB_FAIL(ret)) {
      } else if (binding.element_ == nullptr
                 || binding.element_->is_vertex() != ((i % 2) == 0)) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "unknown graph labels or labels used for the wrong element kind");
      }
      for (int64_t j = 0; OB_SUCC(ret) && j < bindings.count(); ++j) {
        if (ObSchemaNameComparator().compare(
                graph_node_name(*binding.variable_),
                graph_node_name(*bindings.at(j).variable_)) == 0) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "redeclaring a graph variable or cyclic graph patterns");
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(schema_checker_->get_schema_guard()->get_table_schema(
                     binding.element_->table_id_, binding.table_))) {
      } else if (binding.table_ == nullptr) {
        ret = OB_TABLE_NOT_EXIST;
      } else if (OB_FAIL(bindings.push_back(binding))) {
      }
    }
    if (OB_SUCC(ret) && quantified_segments == 0) {
      if (any_shortest) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "ANY SHORTEST without a bounded quantified graph segment");
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < graph_children(chain).size(); ++i) {
        GraphNode *filter = graph_optional(peg::graph_pattern_filter(*graph_child(chain, i)));
        if (filter != nullptr) {
          // Normal derived-table resolution enforces LATERAL visibility and
          // binds outer values as rescan parameters; fixed chains remain JOINs.
          ret = check_graph_expression(*filter, *graph, bindings, true);
        }
      }
      if (OB_SUCC(ret)) { ret = check_graph_expression(projects, *graph, bindings); }
    }
    if (OB_SUCC(ret) && quantified_segments == 0) {
      GraphRelationBuilder builder(*allocator_, database_name);
      GraphNode *select = builder.select();
      GraphNode *from = builder.list(peg::NodeKind::FromList);
      GraphNode *where = nullptr;
      if (select != nullptr && from != nullptr) {
        for (int64_t i = 0; i < bindings.count(); ++i) {
          from = builder.list_set(from, i, builder.relation(bindings.at(i)));
          builder.append_condition(graph_optional(peg::graph_pattern_filter(*graph_child(chain, i))), where);
        }
        for (int64_t i = 1; i < bindings.count(); i += 2) {
          const GraphBinding &edge = bindings.at(i);
          const bool reverse = peg::graph_pattern_direction(*graph_child(chain, i)) == 1;
          const GraphBinding &source = bindings.at(reverse ? i + 1 : i - 1);
          const GraphBinding &destination = bindings.at(reverse ? i - 1 : i + 1);
          if (edge.element_->source_id_ != source.element_->id_
              || edge.element_->destination_id_ != destination.element_->id_) {
            GraphNode *false_node = builder.false_value();
            builder.append_condition(false_node, where);
          } else {
            for (int64_t k = 0; k < source.element_->key_count_; ++k) {
              builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
                  builder.column(edge, edge.element_->source_columns_[k]),
                  builder.column(source, source.element_->key_columns_[k])), where);
            }
            for (int64_t k = 0; k < destination.element_->key_count_; ++k) {
              builder.append_condition(builder.binary(peg::BinaryOperator::Equal,
                  builder.column(edge, edge.element_->destination_columns_[k]),
                  builder.column(destination, destination.element_->key_columns_[k])), where);
            }
          }
        }
        if (OB_SUCC(ret) && path_mode == GraphPathMode::TRAIL) {
          ObSEArray<GraphBinding, GRAPH_PATH_MAX_HOPS> edges;
          for (int64_t i = 1; OB_SUCC(ret) && i < bindings.count(); i += 2) {
            ret = edges.push_back(bindings.at(i));
          }
          if (OB_SUCC(ret)) {
            ret = append_distinct_element_conditions(builder, edges, where);
          }
        }
        if (OB_SUCC(ret) && path_mode == GraphPathMode::ACYCLIC) {
          ObArray<GraphBinding> vertices;
          for (int64_t i = 0; OB_SUCC(ret) && i < bindings.count(); i += 2) {
            ret = vertices.push_back(bindings.at(i));
          }
          if (OB_SUCC(ret)) { ret = append_distinct_element_conditions(builder, vertices, where); }
        }
        select = builder.with(select, peg::NodeKind::FromList, from);
        select = builder.with(select, peg::NodeKind::ProjectList, &projects);
        if (where != nullptr) {
          select = builder.with(select, peg::NodeKind::Where, where);
        }
      }
      if (OB_FAIL(builder.error())) {
      } else {
        // Like persistent views, graph mappings never resolve session-local
        // temporary tables in place of their bound persistent table IDs.
        ObSchemaGetterGuard &guard = *schema_checker_->get_schema_guard();
        {
          GraphSchemaSessionScope session_scope(guard);
          ret = resolve_generated_query(*select, table_wrapper, table_item);
        }
        if (OB_SUCC(ret)) {
          ObSchemaObjVersion dependency(graph->get_graph_id(), graph->get_schema_version(), DEPENDENCY_PROPERTY_GRAPH);
          dependency.is_db_explicit_ = peg::relation_has_database(graph_name);
          ret = get_stmt()->add_global_dependency_table(dependency);
        }
      }
    } else if (OB_SUCC(ret)) {
      GraphPathDesc path_desc;
      if (quantifier == nullptr || quantifier->kind() != peg::NodeKind::GraphQuantifier) {
        ret = OB_ERR_UNEXPECTED;
      } else if (peg::graph_quantifier_kind(*quantifier) == 2 || peg::graph_quantifier_kind(*quantifier) == 3
                 || (peg::graph_quantifier_kind(*quantifier) == 1 && graph_optional(peg::graph_quantifier_upper(*quantifier)) == nullptr)) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "unbounded graph path quantifiers (*, + or {n,})");
      } else {
        path_desc.graph_id_ = graph->get_graph_id();
        path_desc.graph_version_ = graph->get_schema_version();
        path_desc.source_element_id_ = bindings.at(quantified_index - 1).element_->id_;
        path_desc.edge_element_id_ = bindings.at(quantified_index).element_->id_;
        path_desc.target_element_id_ = bindings.at(quantified_index + 1).element_->id_;
        path_desc.lower_bound_ = graph_optional(peg::graph_quantifier_lower(*quantifier)) == nullptr
            ? 0 : graph_bound_value(peg::graph_quantifier_lower(*quantifier));
        path_desc.upper_bound_ = peg::graph_quantifier_kind(*quantifier) == 0
            ? path_desc.lower_bound_ : graph_bound_value(peg::graph_quantifier_upper(*quantifier));
        path_desc.direction_ = static_cast<GraphPathDirection>(peg::graph_pattern_direction(*graph_child(chain, quantified_index)));
        path_desc.path_mode_ = path_mode;
        path_desc.any_shortest_ = any_shortest;
        path_desc.shortest_single_segment_ = any_shortest && graph_children(chain).size() == 3;
        path_desc.shortest_goal_key_filter_ = path_desc.shortest_single_segment_
            && is_exact_shortest_goal_filter(
                   graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index + 1))), *graph,
                                             bindings.at(quantified_index + 1));
        path_desc.row_shape_ = shape != nullptr && peg::graph_shape_kind(*shape) == 1
            ? GraphPathRowShape::PER_STEP : GraphPathRowShape::PER_MATCH;
        path_desc.need_path_ = path_desc.path_mode_ == GraphPathMode::TRAIL
            || path_desc.path_mode_ == GraphPathMode::ACYCLIC
            || path_desc.row_shape_ == GraphPathRowShape::PER_STEP
            || contains_item_type(projects, peg::NodeKind::JsonArrayAgg)
            || has_nullable_group_count(projects, *graph, bindings.at(quantified_index));
        const bool shortest_feedback_candidate = path_desc.any_shortest_
            && path_desc.shortest_single_segment_
            && path_desc.path_mode_ == GraphPathMode::WALK
            && path_desc.row_shape_ == GraphPathRowShape::PER_MATCH
            && !path_desc.need_path_
            && path_desc.direction_ != GraphPathDirection::BOTH
            && path_desc.source_element_id_ == path_desc.target_element_id_
            && graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index))) == nullptr
            && graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index + 1))) == nullptr;
        if (shortest_feedback_candidate) {
          bool can_project_feedback_keys = false;
          if (OB_FAIL(can_project_shortest_feedback_keys(
                  bindings.at(quantified_index - 1),
                  bindings.at(quantified_index + 1),
                  projects, can_project_feedback_keys))) {
            LOG_WARN("failed to verify shortest feedback projections", K(ret));
          } else {
            path_desc.shortest_dedup_in_feedback_ = can_project_feedback_keys;
          }
        }
        if (path_desc.lower_bound_ < 0 || path_desc.upper_bound_ < 0
            || path_desc.lower_bound_ > path_desc.upper_bound_) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "graph path bounds with lower greater than upper");
        } else if (path_desc.upper_bound_ > GRAPH_PATH_MAX_HOPS) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "graph path upper bounds greater than 16");
        } else if (path_desc.upper_bound_ + (graph_children(chain).size() - 3) / 2 > GRAPH_PATH_MAX_HOPS) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "composed graph paths longer than 16 edges");
        } else if (!path_desc.is_valid()) {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      if (OB_SUCC(ret) && shape != nullptr && peg::graph_shape_kind(*shape) == 1) {
        if (peg::graph_shape_iterators(*shape).size() != 3) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          for (int64_t i = 0; OB_SUCC(ret) && i < peg::graph_shape_iterators(*shape).size(); ++i) {
            for (int64_t j = i + 1; OB_SUCC(ret) && j < peg::graph_shape_iterators(*shape).size(); ++j) {
              if (graph_name_equal(graph_node_name(peg::graph_shape_iterators(*shape)[i]),
                                   graph_node_name(peg::graph_shape_iterators(*shape)[j]))) {
                ret = OB_NOT_SUPPORTED;
                LOG_USER_ERROR(OB_NOT_SUPPORTED, "duplicate ONE ROW PER STEP iteration variables");
              }
            }
            for (int64_t j = 0; OB_SUCC(ret) && j < bindings.count(); ++j) {
              if (graph_name_equal(graph_node_name(peg::graph_shape_iterators(*shape)[i]),
                                   graph_node_name(*bindings.at(j).variable_))) {
                ret = OB_NOT_SUPPORTED;
                LOG_USER_ERROR(OB_NOT_SUPPORTED,
                               "an iterator variable redeclared from the graph pattern");
              }
            }
          }
        }
      }
      GraphRelationBuilder builder(*allocator_, database_name);
      GraphNode *select = nullptr;
      // Validate against the complete graph-variable namespace before lowering
      // the quantified segment. Otherwise a prefix variable could accidentally
      // be interpreted as a same-named outer LATERAL alias inside its filter.
      if (graph_children(chain).size() != 3 || path_desc.direction_ == GraphPathDirection::BOTH) {
        for (int64_t i = 0; OB_SUCC(ret) && i < bindings.count(); ++i) {
          GraphNode *filter = graph_optional(peg::graph_pattern_filter(*graph_child(chain, i)));
          if (filter == nullptr) { continue; }
          ObArray<GraphExprBinding> filter_bindings;
          for (int64_t j = 0; OB_SUCC(ret) && j < bindings.count(); ++j) {
            ret = add_expr_binding(filter_bindings, *bindings.at(j).variable_,
                i == j ? GraphExprBindingKind::SCALAR : GraphExprBindingKind::FORBIDDEN,
                &bindings.at(j), nullptr, -1, j % 2 == 1);
          }
          GraphNode *validated = nullptr;
          GraphExprRewriter rewriter(builder, *graph, database_name,
                                    filter_bindings, nullptr, true,
                                    graph_children(chain).size() == 3 && i == quantified_index - 1);
          if (OB_SUCC(ret)) { ret = rewriter.rewrite(*filter, validated); }
        }
      }
      ObString adjacency_index;
      if (OB_SUCC(ret) && path_desc.direction_ != GraphPathDirection::BOTH && OB_FAIL(find_adjacency_index(
              bindings.at(quantified_index), path_desc.direction_,
              path_desc.need_path_,
              *schema_checker_->get_schema_guard(), adjacency_index))) {
        LOG_WARN("failed to select graph adjacency index", K(ret), K(path_desc));
      }
      bool use_feedback_loop =
          bindings.at(quantified_index - 1).element_->id_
              == bindings.at(quantified_index + 1).element_->id_;
      const bool composed = graph_children(chain).size() != 3;
      GraphBinding opposite;
      if (OB_SUCC(ret) && path_desc.direction_ == GraphPathDirection::BOTH) {
        const GraphElement &edge = *bindings.at(quantified_index).element_;
        const uint64_t source_id = bindings.at(quantified_index - 1).element_->id_;
        if (source_id == edge.source_id_ || source_id == edge.destination_id_) {
          if (edge.source_id_ != edge.destination_id_) {
            use_feedback_loop = true;
            opposite.element_ = graph->get_element(source_id == edge.source_id_
                                                   ? edge.destination_id_ : edge.source_id_);
            if (OB_ISNULL(opposite.element_)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(schema_checker_->get_schema_guard()->get_table_schema(
                                  opposite.element_->table_id_, opposite.table_))) {
            } else if (OB_ISNULL(opposite.table_)) {
              ret = OB_TABLE_NOT_EXIST;
            }
          }
        } else {
          // No positive-length path can leave this mapping. The zero-hop
          // branch still has normal source/terminal and fixed-segment semantics.
          use_feedback_loop = false;
        }
      }
      if (OB_SUCC(ret) && use_feedback_loop && adjacency_index.empty()) {
        // The native fallback requires a base-table scan. Graph element keys
        // are the complete base-table primary key, so PRIMARY is always valid.
        // Do not force this hint on unrolled plans, where a selective ordinary
        // index remains a legitimate access path.
        adjacency_index = ObString::make_string("PRIMARY");
      }
      const ObString *adjacency_index_ptr = adjacency_index.empty()
          ? nullptr : &adjacency_index;
      if (OB_SUCC(ret) && use_feedback_loop) {
        ret = build_recursive_graph_match(builder, *graph, database_name, path_desc,
                                           adjacency_index_ptr,
                                           bindings.at(quantified_index - 1),
                                           bindings.at(quantified_index),
                                           bindings.at(quantified_index + 1),
                                           graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index - 1))),
                                           graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index))),
                                           graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index + 1))),
                                           shape, projects, select,
                                           composed ? &chain : nullptr,
                                           composed ? &bindings : nullptr, quantified_index,
                                           opposite.element_ == nullptr ? nullptr : &opposite);
      } else if (OB_SUCC(ret)) {
        ObSEArray<GraphNodeRef, 32> branches;
        // With different source/target element mappings the same quantified
        // edge cannot be traversed twice, and zero hops cannot change mapping.
        // A typed one-hop branch also describes an empty result when bounds
        // exclude one. Keep the legacy single-segment lowering unchanged.
        const bool composed_steps = composed && path_desc.row_shape_ == GraphPathRowShape::PER_STEP;
        const bool zero_only = path_desc.direction_ == GraphPathDirection::BOTH;
        for (int64_t hop = zero_only ? 0 : composed_steps ? 1 : path_desc.lower_bound_;
             OB_SUCC(ret) && hop <= (zero_only ? 0 : composed_steps ? 1 : path_desc.upper_bound_);
             ++hop) {
          const int64_t first_step = path_desc.row_shape_ == GraphPathRowShape::PER_STEP
              ? (composed ? 1 : (hop == 0 ? 0 : 1)) : -1;
          const int64_t last_step = composed_steps ? first_step : path_desc.row_shape_ == GraphPathRowShape::PER_STEP
              ? hop + (composed ? (graph_children(chain).size() - 3) / 2 : 0) : -1;
          for (int64_t step = first_step; OB_SUCC(ret) && step <= last_step; ++step) {
            GraphNode *branch = nullptr;
            if (OB_FAIL(build_graph_path_branch(builder, *graph, database_name, path_desc,
                                                 adjacency_index_ptr,
                                                 bindings.at(quantified_index - 1),
                                                 bindings.at(quantified_index),
                                                 bindings.at(quantified_index + 1),
                                                 graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index - 1))),
                                                 graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index))),
                                                 graph_optional(peg::graph_pattern_filter(*graph_child(chain, quantified_index + 1))),
                                                 shape, projects, hop, step, branch,
                                                 composed ? &chain : nullptr,
                                                 composed ? &bindings : nullptr, quantified_index))) {
            } else if (OB_FAIL(branches.push_back(GraphNodeRef{branch}))) {
            }
          }
        }
        if (OB_SUCC(ret) && branches.count() == 1) {
          select = branches.at(0).node_;
        } else if (OB_SUCC(ret)) {
          select = builder.select(nullptr, nullptr, nullptr, nullptr, builder.union_all(branches), true);
          if (select == nullptr) { ret = builder.error(); }
        }
      }
      if (OB_SUCC(ret) && builder.error() != OB_SUCCESS) {
        ret = builder.error();
      }
      if (OB_SUCC(ret)) {
        ObSchemaGetterGuard &guard = *schema_checker_->get_schema_guard();
        {
          GraphSchemaSessionScope session_scope(guard);
          GraphPathDescriptionScope path_scope(params_.internal_graph_path_desc_,
              use_feedback_loop ? &path_desc : params_.internal_graph_path_desc_);
          // The feedback syntax owns its relational children. The scoped typed
          // descriptor supplies mapping identities while resolving that syntax.
          ret = resolve_generated_query(*select, table_wrapper, table_item);
        }
        if (OB_SUCC(ret) && use_feedback_loop) {
          if (OB_ISNULL(table_item) || OB_ISNULL(table_item->ref_query_)
              || OB_ISNULL(params_.expr_factory_)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            ret = inline_graph_frontier(*table_item->ref_query_, *session_info_, *params_.expr_factory_);
          }
        }
        if (OB_SUCC(ret)) {
          ObSchemaObjVersion dependency(graph->get_graph_id(), graph->get_schema_version(),
                                        DEPENDENCY_PROPERTY_GRAPH);
          dependency.is_db_explicit_ = peg::relation_has_database(graph_name);
          ret = get_stmt()->add_global_dependency_table(dependency);
        }
      }
    }
  }
  return ret;
}
} // namespace sql
} // namespace oceanbase

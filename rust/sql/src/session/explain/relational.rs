// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Keep only the SQL terms needed to label physical joins and grouping sets.
use super::{Access, Expr, Function, Predicate, select};
use crate::rows::BindingId;
use executor::plan::{
    self, Inner, InnerReuse, PhysicalNode, PrimaryKeySelection, PrimaryScan, ScanAccess,
    SubqueryTest,
};
use query::{Query, RangeTableEntry, Source};
use sql_types::postgres::identifier::quote;

pub(super) type Node = PhysicalNode<BindingId, catalog::Oid>;

pub(super) struct Range {
    schema: String,
    alias: String,
}

impl Range {
    pub(super) fn new(entry: &RangeTableEntry<'_>) -> Option<Self> {
        let RangeTableEntry::Table(table) = entry else {
            return None;
        };
        Some(Self {
            schema: quote(String::from_utf8(table.schema.clone()).ok()?),
            alias: std::str::from_utf8(entry.visible_name()).ok()?.to_owned(),
        })
    }

    pub(super) fn with_alias(mut self, alias: String) -> Self {
        self.alias = alias;
        self
    }

    pub(super) fn scan(&self, access: &Access<'_>, binding: &BindingId, verbose: bool) -> Option<String> {
        Some(format!("Seq Scan on {}", self.relation(access, binding, verbose)?))
    }

    pub(super) fn relation(&self, access: &Access<'_>, binding: &BindingId, verbose: bool) -> Option<String> {
        let binding = access.binding(binding).ok()?;
        let mut leaves = binding.leaves();
        let (_, leaf) = leaves.next()?;
        if leaves.next().is_some() {
            return None;
        }
        let mut name = quote(leaf.name.clone());
        if verbose {
            let schema = if leaf.is_temporary() { "pg_temp" } else { self.schema.as_str() };
            name = format!("{schema}.{name}");
        }
        if leaf.name != self.alias {
            name.push(' ');
            name.push_str(&quote(self.alias.clone()));
        }
        Some(name)
    }
}

fn base(mut node: &Node) -> Option<&BindingId> {
    while let Node::Projection { input, .. } = node {
        node = input
    }
    match node {
        Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } => Some(table),
        _ => None,
    }
}

// Relation names are needed above a subquery boundary. Preserve the
// typed, folded record constant on either side of that boundary.
fn predicate_label(
    resolver: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    predicate: &Predicate,
    qualified: bool,
) -> Option<String> {
    if predicate.any_child(|expr| expr.sql_type().is_some_and(|ty| ty.is_composite())
        || matches!(expr, Expr::Call { operands, .. }
            if operands.iter().any(|e| e.sql_type().is_some_and(|ty| ty.is_composite()))))
    {
        return super::render_filter(resolver, q, None, predicate, qualified).ok();
    }
    resolver.plan_term(None, q, &Expr::Predicate(Box::new(predicate.clone())), qualified).ok()
}

fn integer(expr: &Expr) -> Option<String> {
    matches!(
        expr.sql_type()?.builtin()?,
        catalog::Oid::INT2 | catalog::Oid::INT4 | catalog::Oid::INT8
    )
    .then_some(())?;
    Some(select::constant_value(expr)?.as_i64().ok()??.to_string())
}

struct Tree {
    lines: Vec<String>,
    pad: String,
    verbose: bool,
}

impl Tree {
    fn node(&mut self, name: &str, output: &[String]) {
        if self.lines.is_empty() {
            self.lines.push(name.to_owned());
        } else {
            self.lines.push(format!("{}  ->  {name}", self.pad));
            self.pad.push_str("      ");
        }
        if self.verbose && !output.is_empty() {
            self.attr("Output", &output.join(", "));
        }
    }
    fn attr(&mut self, name: &str, value: &str) {
        self.lines.push(format!("{}  {name}: {value}", self.pad));
    }
    fn filter(&mut self, name: &str, values: &[String]) {
        match values {
            [] => {}
            [value] => self.attr(name, value),
            items => self.attr(name, &format!("({})", items.join(" AND "))),
        }
    }
}

mod functions;
mod function_group;
mod extrema;
pub(super) mod joins;
mod ordered;
pub(super) use ordered::index_kind;
mod lateral_join;
mod whole_row;
mod unique_pairs;
pub(super) mod partial;
pub(super) mod partition_groups;
mod sets;
pub(super) mod page;
mod row_compare;
mod group_join;
mod recursive_join;
mod scalar_values;
mod values_join;
mod lateral_membership;
mod lateral_result;
mod catalog_loop;
mod group_probe;
mod group_keys;
mod quantified;
mod derived;
pub(super) use derived::Pruned;
mod membership;
mod computed_semi;
mod joined_membership;
mod pair_membership;
mod exists;
mod window;
mod exists_probe;
mod ancestor_membership;

// Keep the query-specific labels private. The caller needs a single
// captured description and an early rendering attempt for set plans.
pub(super) struct Terms(Description);

impl Terms {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>, query: &Query<'_>, verbose: bool, joined: bool,
    ) -> Option<Self> {
        let mut description = Description::capture(resolver, query, verbose)?;
        if let Description::PlainAggregate { qualify_keys, .. } = &mut description {
            *qualify_keys = joined;
        }
        Some(Self(description))
    }

    pub(super) fn render_set(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        match &self.0 {
            Description::Sets(labels) => labels.render(access, node),
            _ => None,
        }
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        self.0.render(access, node)
    }
}

enum Description {
    Window(window::Labels),
    ExistsProbe(exists_probe::Labels),
    AncestorMembership(ancestor_membership::Labels),
    Expanded(derived::Expanded),
    LateralJoin(lateral_join::Labels),
    WholeRow(whole_row::Labels),
    RecordRollup(joins::rollup::Labels),
    LateralRecord(whole_row::lateral::Lateral),
    FunctionRecord(whole_row::functions::Joined),
    PairWitness(unique_pairs::Witness),
    UniquePairs(unique_pairs::Labels),
    Branches(lateral_result::Branches),
    RowCompare(row_compare::Labels),
    GroupedJoin(group_join::Labels),
    RecursiveJoin(recursive_join::Labels),
    ScalarValues(scalar_values::Labels),
    ValuesJoin(values_join::Labels),
    LateralMembership(lateral_membership::Labels),
    ProbeFilter(values_join::ProbeFilter),
    LateralResult(lateral_result::Labels),
    CatalogLoop(catalog_loop::Labels),
    ExtremumProbe(extrema::Probe),
    GroupProbe(group_probe::Labels),
    GroupKeys(group_keys::Labels),
    Quantified(quantified::Labels),
    AggregateProbe(Range),
    ScalarAggregate(quantified::ScalarAggregate),
    Derived(derived::Labels),
    Ordered(ordered::Labels),
    Sets(sets::Labels),
    ConstantLists(Vec<String>),
    Functions(functions::Labels),
    FunctionGroup(function_group::Labels),
    ValueRows(quantified::ValueRows),
    Records(super::records::Records),
    FunctionScan { name: String, alias: String, output: String, call: String },
    CompositeScan { name: String, output: String, ty: String, call: String },
    Append(Vec<Range>),
    FullHash { left: Range, right: Range, keys: [String; 2], filters: Vec<String> },
    Left {
        left: Range,
        right: Range,
        condition: String,
        probe: Option<membership::OnProbe>,
        local_condition: Option<String>,
        filters: String,
        partition: String,
        order: String,
        output: Vec<String>,
        outer: Vec<String>,
        inner: Vec<String>,
    },
    GroupedInput {
        source: Range,
        output: Vec<String>,
        input: Vec<String>,
        verbose: bool,
    },
    ValuesAggregate,
    PlainAggregate {
        qualify_keys: bool,
        source: Range,
        detail: Option<(Vec<String>, Vec<String>)>,
        filters: Vec<String>,
        extrema: Option<extrema::Labels>,
    },
    Groups {
        source: Range,
        keys: Vec<String>,
        output: Vec<String>,
        input: Vec<String>,
        having: String,
    },
    Semi {
        left: Range,
        right: Range,
        condition: String,
        filters: String,
    },
    RowFilter(quantified::RowFilter),
    Exists(exists::Labels),
    Exclusion(joins::Exclusion),
    JoinedExists(joins::JoinedExists),
    GroupedProduct(joins::grouped::Labels),
    ArrayJoin(joins::array::Labels),
    InheritedLookup(joins::coalesced::Labels),
    SingletonInputs(joins::single_row::Full),
    FullGroup(joins::full_values::Group),
    FullValues(joins::full_values::Labels),
    FixedProbe(joins::full_constant::Probe),
    FullConstant(joins::full_constant::Labels),
    PostFilter(joins::post_filter::Labels),
    LookupOrder(joins::lookup_order::Labels),
    Movable(joins::movable::Labels),
    Disjunction(joins::disjunction::Labels),
    ProjectedHash(joins::projected::Labels),
    SharedAppend(joins::append::shared::Labels),
    DriverScan(joins::injected::Labels),
    JoinAliases(joins::aliases::Labels),
    NestedParameters(joins::nested::Parameters),
    NestedOuter(joins::nested::Labels),
    OuterValues(joins::singleton::OuterValues),
    ConstantGroup,
    EmptyJoin(joins::empty::Labels),
    MarkerJoin(joins::scope::Marker),
    DependentJoin(joins::dependent::Labels),
    BranchJoin(joins::branch::Labels),
    SeekJoin(joins::seek::Labels),
    CompositeProbe(joins::probe_chain::Composite),
    ProbeChainJoin(joins::probe_chain::Labels),
    NullableAnyJoin(joins::nullable_any::Labels),
    DerivedSetJoin(joins::derived_set::Labels),
    LateralFunction(joins::series_filter::Lateral),
    ParameterScan(joins::series_filter::ParameterScan),
    SeriesGroup(joins::series_filter::Group),
    SeriesFilterJoin(joins::series_filter::Labels),
    FilteredProbeJoin(joins::filtered_probe::Labels),
    FixedExistsJoin(joins::fixed_exists::Labels),
    ProjectedKey(joins::projected_key::Labels),
    FilteredExtensionJoin(joins::filtered_extension::Labels),
    SampledJoin(joins::sampled::Labels),
    CorrelatedAppend(joins::append::correlated::Labels),
    ValueProbeJoin(joins::value_probe::Labels),
    ArmsJoin(joins::arms::Labels),
    GatesJoin(joins::gates::Labels),
    PartialJoin(joins::partial::Labels),
    AlternativesJoin(joins::alternatives::Labels),
    AntiProbeJoin(joins::anti_probe::Labels),
    SortedGroup(joins::grouped::Sorted),
    ReverseProbe(joins::derived_probe::Reverse),
    ForeignJoin(joins::foreign_join::Labels),
    ScalarGateJoin(joins::scalar_gate::Labels),
    IndexedBranchJoin(joins::indexed_branch::Labels),
    PairedJoin(joins::paired::Labels),
    SemiFilterJoin(joins::semi_filter::Labels),
    ProbeHashJoin(joins::probe_hash::Labels),
    AggregateLookupJoin(joins::aggregate_lookup::Labels),
    LocalLateralJoin(joins::local_lateral::Labels),
    ScopeJoin(joins::scope::Labels),
    MergeKeyJoin(joins::merge_key::Labels),
    RestrictedJoin(joins::restricted::Labels),
    PulledJoin(joins::pulled::Labels),
    LimitedJoin(joins::limited::Labels),
    OptionalProduct(joins::optional::Labels),
    DerivedProbe(joins::derived_probe::Labels),
    SingleRow(joins::single_row::Labels),
    Singleton(joins::singleton::Labels),
    GatedProduct(joins::preserved::Gate),
    Extension(joins::extension::Labels),
    Factored(joins::factored::Labels),
    SkippedInput(joins::singleton::Skipped),
    PreservedInput(joins::preserved::Labels),
    LateralEmpty(joins::empty::Lateral),
    Qualification(joins::qualification::Labels),
    IndexedAny(joins::indexed_any::Labels),
    RowAny(joins::row_any::Labels),
    Binary(joins::binary::Labels),
    Partitioned(joins::partitioned::Labels),
    Computed(joins::computed::Labels),
    Unit(joins::unit::Labels),
    ConstantScan(joins::constant_scan::Labels),
    Forwarded(joins::forwarded::Labels),
    FilteredSemi(joins::filtered_semi::Labels),
    DriverChain(joins::driver_chain::Labels),
    Forward(joins::forward::Labels),
    ForwardUsing(joins::forward::Using),
    ProjectedRange(joins::projected_range::Labels),
    Restriction(joins::restriction::Labels),
    AppendLookup(joins::append_lookup::Labels),
    ParameterGate(joins::parameter_gate::Labels),
    Propagated(joins::propagated::Labels),
    Parameterized(joins::parameterized::Labels),
    AppendJoin(joins::append::Labels),
    ForwardAppend(joins::append::forward::Labels),
    ConstantKeys(joins::constants::Labels),
    Dimensions(joins::dimensions::Labels),
    LateralProduct(joins::product::Labels),
    Witness(joins::witness::Labels),
    Guard(joins::guard::Guard),
    NestedExists([Range; 2], membership::OnProbe),
    PairMembership(pair_membership::Labels),
    JoinedMembership(joined_membership::Labels),
    ComputedSemi(computed_semi::Labels),
    Membership(membership::Labels),
    GroupedMembership([Range; 2]),
    SplitMembership([Range; 3], Vec<String>),
}

impl Description {
    fn function_scan(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if let [RangeTableEntry::Generator { alias, argument, columns, .. }] = q.relations.as_slice() {
            let Expr::Call { sql: Some(def), .. } = argument else { return None };
            if def.result_fields.is_empty() { return None; }
            let mut name = resolver.function_label(def.oid).ok()?;
            let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
            if alias != name { name = format!("{name} {alias}"); }
            let output = q.projection.iter().map(|target| {
                let Expr::Column(query::ColumnRef::Column(v)) = &target.expression else { return None };
                let query::ColumnIdentity::Output(slot) = v.identity else { return None };
                Some(quote(String::from_utf8(columns.get(slot.0)?.clone()).ok()?))
            }).collect::<Option<Vec<_>>>()?;
            return Some(Self::CompositeScan {
                name, output: output.join(", "), ty: resolver.format_type(def.result.oid(), None).ok()?,
                call: resolver.plan_term(None, q, argument, true).ok()?,
            });
        }
        let [RangeTableEntry::View { query, .. }] = q.relations.as_slice() else { return None };
        let [RangeTableEntry::Generator { argument, alias, columns, .. }] = query.relations.as_slice() else { return None };
        let Expr::Call { function: Function::Sql { oid, .. }, .. } = argument else { return None };
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let mut output = Vec::new();
        for target in &q.projection {
            let Expr::Column(query::ColumnRef::Column(var)) = &target.expression else { return None };
            let i = usize::try_from(var.catalog_id()?.0).ok()?.checked_sub(1)?;
            let field = query.projection.get(i)?;
            let Expr::Column(query::ColumnRef::Column(attr)) = &field.expression else { return None };
            let label = match attr.identity {
                query::ColumnIdentity::Output(slot) => columns.get(slot.0)?.as_slice(),
                query::ColumnIdentity::Stale { .. } => field.display_name.as_ref(),
                _ => return None,
            };
            output.push(format!("{}.{}", alias, quote(String::from_utf8(label.to_vec()).ok()?)));
        }
        Some(Self::FunctionScan {
            name: resolver.qualified_function_label(*oid).ok()?, alias, output: output.join(", "),
            call: resolver.plan_term(None, query, argument, true).ok()?,
        })
    }

    fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose {
            if let Some(labels) = joins::series_filter::ParameterScan::capture(resolver, q) {
                return Some(Self::ParameterScan(labels));
            }
            if let Some(labels) = joins::series_filter::Lateral::capture(resolver, q) {
                return Some(Self::LateralFunction(labels));
            }
            if let Some(labels)=joins::factored::Labels::capture(resolver,q) {
                return Some(Self::Factored(labels));
            }
            if let Some(labels)=joins::singleton::OuterValues::capture(resolver,q) {
                return Some(Self::OuterValues(labels));
            }
        }
        if !verbose && q.grouping.as_ref().is_some_and(|g|
            g.keys.is_empty() && matches!(g.sets.as_slice(), [set] if set.is_empty()))
            && q.having.is_empty() && q.projection.iter().all(|p| !p.expression.contains_aggregate()) {
            return Some(Self::ConstantGroup);
        }
        if let Some(labels) = joins::projected_key::Labels::capture(resolver,q,verbose) {
            return Some(Self::ProjectedKey(labels));
        }
        if let Some(labels) = joins::extension::Labels::capture(resolver, q, verbose) {
            return Some(Self::Extension(labels));
        }
        if let Some(labels)=joins::injected::Labels::capture(resolver,q,verbose) {
            return Some(Self::DriverScan(labels));
        }
        if let Some(labels) = joins::empty::Labels::capture(resolver, q, verbose) {
            return Some(Self::EmptyJoin(labels));
        }
        if let Some(labels) = joins::single_row::Labels::capture(resolver, q, verbose) {
            return Some(Self::SingleRow(labels));
        }
        if !verbose {
            if let Some(labels) = joins::scope::Marker::capture(resolver, q) {
                return Some(Self::MarkerJoin(labels));
            }
            if let Some(labels) = joins::dependent::Labels::capture(resolver, q) {
                return Some(Self::DependentJoin(labels));
            }
            if let Some(labels) = joins::branch::Labels::capture(resolver, q) {
                return Some(Self::BranchJoin(labels));
            }
            if let Some(labels) = joins::seek::Labels::capture(resolver, q) {
                return Some(Self::SeekJoin(labels));
            }
            if let Some(labels) = joins::probe_chain::Composite::capture(resolver, q) {
                return Some(Self::CompositeProbe(labels));
            }
            if let Some(labels) = joins::probe_chain::Labels::capture(resolver, q) {
                return Some(Self::ProbeChainJoin(labels));
            }
            if let Some(labels) = joins::nullable_any::Labels::capture(resolver, q) {
                return Some(Self::NullableAnyJoin(labels));
            }
            if let Some(labels) = joins::derived_set::Labels::capture(resolver, q) {
                return Some(Self::DerivedSetJoin(labels));
            }
            if let Some(labels) = joins::series_filter::Group::capture(resolver, q) {
                return Some(Self::SeriesGroup(labels));
            }
            if let Some(labels) = joins::series_filter::Labels::capture(resolver, q) {
                return Some(Self::SeriesFilterJoin(labels));
            }
            if let Some(labels) = joins::filtered_probe::Labels::capture(resolver, q) {
                return Some(Self::FilteredProbeJoin(labels));
            }
            if let Some(labels) = joins::fixed_exists::Labels::capture(resolver, q) {
                return Some(Self::FixedExistsJoin(labels));
            }
            if let Some(labels) = joins::filtered_extension::Labels::capture(resolver, q) {
                return Some(Self::FilteredExtensionJoin(labels));
            }
            if let Some(labels) = joins::sampled::Labels::capture(resolver, q) {
                return Some(Self::SampledJoin(labels));
            }
            if let Some(labels) = joins::append::correlated::Labels::capture(resolver, q) {
                return Some(Self::CorrelatedAppend(labels));
            }
            if let Some(labels) = joins::value_probe::Labels::capture(resolver, q) {
                return Some(Self::ValueProbeJoin(labels));
            }
            if let Some(labels) = joins::arms::Labels::capture(resolver, q) {
                return Some(Self::ArmsJoin(labels));
            }
            if let Some(labels) = joins::gates::Labels::capture(resolver, q) {
                return Some(Self::GatesJoin(labels));
            }
            if let Some(labels) = joins::partial::Labels::capture(resolver, q) {
                return Some(Self::PartialJoin(labels));
            }
            if let Some(labels) = joins::alternatives::Labels::capture(resolver, q) {
                return Some(Self::AlternativesJoin(labels));
            }
            if let Some(labels) = joins::anti_probe::Labels::capture(resolver, q) {
                return Some(Self::AntiProbeJoin(labels));
            }
            if let Some(labels) = joins::grouped::Sorted::capture(resolver, q) {
                return Some(Self::SortedGroup(labels));
            }
            if let Some(labels) = joins::derived_probe::Reverse::capture(resolver, q) {
                return Some(Self::ReverseProbe(labels));
            }
            if let Some(labels) = joins::foreign_join::Labels::capture(resolver, q) {
                return Some(Self::ForeignJoin(labels));
            }
            if let Some(labels) = joins::scalar_gate::Labels::capture(resolver, q) {
                return Some(Self::ScalarGateJoin(labels));
            }
            if let Some(labels) = joins::indexed_branch::Labels::capture(resolver, q) {
                return Some(Self::IndexedBranchJoin(labels));
            }
            if let Some(labels) = joins::paired::Labels::capture(resolver, q) {
                return Some(Self::PairedJoin(labels));
            }
            if let Some(labels) = joins::semi_filter::Labels::capture(resolver, q) {
                return Some(Self::SemiFilterJoin(labels));
            }
            if let Some(labels) = joins::probe_hash::Labels::capture(resolver, q) {
                return Some(Self::ProbeHashJoin(labels));
            }
            if let Some(labels) = joins::aggregate_lookup::Labels::capture(resolver, q) {
                return Some(Self::AggregateLookupJoin(labels));
            }
            if let Some(labels) = joins::local_lateral::Labels::capture(resolver, q) {
                return Some(Self::LocalLateralJoin(labels));
            }
            if let Some(labels) = joins::scope::Labels::capture(resolver, q) {
                return Some(Self::ScopeJoin(labels));
            }
            if let Some(labels) = joins::single_row::Full::capture(resolver, q) {
                return Some(Self::SingletonInputs(labels));
            }
            if let Some(labels) = joins::full_values::Group::capture(resolver, q) {
                return Some(Self::FullGroup(labels));
            }
            if let Some(labels) = joins::full_values::Labels::capture(resolver, q) {
                return Some(Self::FullValues(labels));
            }
            if let Some(labels) = joins::full_constant::Probe::capture(resolver, q) {
                return Some(Self::FixedProbe(labels));
            }
            if let Some(labels) = joins::full_constant::Labels::capture(resolver, q) {
                return Some(Self::FullConstant(labels));
            }
            if let Some(labels) = joins::preserved::Labels::capture(resolver, q) {
                return Some(Self::PreservedInput(labels));
            }
            if let Some(labels) = joins::preserved::Gate::capture(resolver,q) {
                return Some(Self::GatedProduct(labels));
            }
            if let Some(labels) = joins::singleton::Skipped::capture(q) {
                return Some(Self::SkippedInput(labels));
            }
            if let Some(labels) = joins::coalesced::Labels::capture(resolver, q) {
                return Some(Self::InheritedLookup(labels));
            }
            if let Some(labels) = joins::array::Labels::capture(resolver, q) {
                return Some(Self::ArrayJoin(labels));
            }
            if let Some(labels) = joins::post_filter::Labels::capture(resolver, q) {
                return Some(Self::PostFilter(labels));
            }
            if let Some(labels) = joins::lookup_order::Labels::capture(resolver, q) {
                return Some(Self::LookupOrder(labels));
            }
            if let Some(labels) = joins::movable::Labels::capture(resolver, q) {
                return Some(Self::Movable(labels));
            }
            if let Some(labels) = joins::disjunction::Labels::capture(resolver, q) {
                return Some(Self::Disjunction(labels));
            }
            if let Some(labels) = joins::derived_probe::Labels::capture(resolver, q) {
                return Some(Self::DerivedProbe(labels));
            }
            if let Some(labels) = joins::grouped::Labels::capture(resolver, q) { return Some(Self::GroupedProduct(labels)); }
            if let Some(labels) = joins::constants::Labels::capture(resolver, q) { return Some(Self::ConstantKeys(labels)); }
            if let Some(labels) = joins::dimensions::Labels::capture(resolver, q) { return Some(Self::Dimensions(labels)); }
            if let Some(labels) = joins::product::Labels::capture(resolver, q) { return Some(Self::LateralProduct(labels)); }
            if let Some(labels) = joins::witness::Labels::capture(resolver, q) { return Some(Self::Witness(labels)); }
            if let Some(labels) = joins::guard::Guard::capture(resolver, q) { return Some(Self::Guard(labels)); }
            if let Some(labels) = joins::JoinedExists::capture(resolver, q) {
                return Some(Self::JoinedExists(labels));
            }
            if let Some(labels) = joins::Exclusion::capture(resolver, q) {
                return Some(Self::Exclusion(labels));
            }
        }
        if let Some(labels) = quantified::ScalarAggregate::capture(resolver, q, verbose) {
            return Some(Self::ScalarAggregate(labels));
        }
        if !verbose && q.filter.is_empty() && q.having.is_empty() && q.order.is_empty()
            && !q.options.distinct && q.subqueries.is_empty() && q.limit.is_none()
            && q.projection.iter().all(|t| matches!(t.expression, Expr::Aggregate(_)))
            && q.grouping.as_ref().is_none_or(|g| g.keys.is_empty())
            && (matches!(&q.relations[..], [RangeTableEntry::Values { .. }])
                || matches!(&q.relations[..], [RangeTableEntry::Derived { query, .. }] if query.options.values_list))
        {
            return Some(Self::ValuesAggregate);
        }
        if verbose {
            if let Some(labels) = joins::merge_key::Labels::capture(resolver, q) {
                return Some(Self::MergeKeyJoin(labels));
            }
            if let Some(labels) = joins::restricted::Labels::capture(resolver, q) {
                return Some(Self::RestrictedJoin(labels));
            }
            if let Some(labels) = joins::pulled::Labels::capture(resolver, q) {
                return Some(Self::PulledJoin(labels));
            }
            if let Some(labels) = joins::limited::Labels::capture(resolver, q) {
                return Some(Self::LimitedJoin(labels));
            }
            if let Some(labels) = joins::optional::Labels::capture(resolver, q) {
                return Some(Self::OptionalProduct(labels));
            }
            if let Some(labels) = joins::nested::Parameters::capture(resolver, q) {
                return Some(Self::NestedParameters(labels));
            }
            if let Some(labels) = joins::nested::Labels::capture(resolver, q) {
                return Some(Self::NestedOuter(labels));
            }
            if let Some(labels) = joins::append::shared::Labels::capture(resolver,q) {
                return Some(Self::SharedAppend(labels));
            }
            if let Some(labels) = joins::aliases::Labels::capture(q) {
                return Some(Self::JoinAliases(labels));
            }
            if let Some(labels) = joins::projected::Labels::capture(resolver, q) {
                return Some(Self::ProjectedHash(labels));
            }
            if let Some(labels) = joins::append::forward::Labels::capture(resolver, q) { return Some(Self::ForwardAppend(labels)); }
            if let Some(labels) = joins::append::Labels::capture(resolver, q) { return Some(Self::AppendJoin(labels)); }
            if let Some(labels) = joins::empty::Lateral::capture(resolver, q) {
                return Some(Self::LateralEmpty(labels));
            }
            if let Some(labels) = joins::qualification::Labels::capture(resolver, q) {
                return Some(Self::Qualification(labels));
            }
            if let Some(labels) = joins::indexed_any::Labels::capture(resolver, q) {
                return Some(Self::IndexedAny(labels));
            }
            if let Some(labels) = joins::row_any::Labels::capture(resolver, q) {
                return Some(Self::RowAny(labels));
            }
            if let Some(labels) = joins::binary::Labels::capture(resolver, q) {
                return Some(Self::Binary(labels));
            }
            if let Some(labels) = joins::partitioned::Labels::capture(resolver, q) {
                return Some(Self::Partitioned(labels));
            }
            if let Some(labels) = joins::computed::Labels::capture(resolver, q) {
                return Some(Self::Computed(labels));
            }
            if let Some(labels) = joins::unit::Labels::capture(resolver, q) {
                return Some(Self::Unit(labels));
            }
            if let Some(labels) = joins::constant_scan::Labels::capture(resolver, q) {
                return Some(Self::ConstantScan(labels));
            }
            if let Some(labels) = joins::forwarded::Labels::capture(resolver, q) {
                return Some(Self::Forwarded(labels));
            }
            if let Some(labels) = joins::filtered_semi::Labels::capture(resolver, q) {
                return Some(Self::FilteredSemi(labels));
            }
            if let Some(labels) = joins::driver_chain::Labels::capture(resolver, q) {
                return Some(Self::DriverChain(labels));
            }
            if let Some(labels) = joins::forward::Using::capture(resolver, q) {
                return Some(Self::ForwardUsing(labels));
            }
            if let Some(labels) = joins::forward::Labels::capture(resolver, q) {
                return Some(Self::Forward(labels));
            }
            if let Some(labels) = joins::projected_range::Labels::capture(resolver, q) {
                return Some(Self::ProjectedRange(labels));
            }
            if let Some(labels) = joins::restriction::Labels::capture(resolver, q) {
                return Some(Self::Restriction(labels));
            }
            if let Some(labels) = joins::append_lookup::Labels::capture(resolver, q) {
                return Some(Self::AppendLookup(labels));
            }
            if let Some(labels) = joins::parameter_gate::Labels::capture(resolver, q) {
                return Some(Self::ParameterGate(labels));
            }
            if let Some(labels) = joins::propagated::Labels::capture(resolver, q) {
                return Some(Self::Propagated(labels));
            }
            if let Some(labels) = joins::parameterized::Labels::capture(resolver, q) { return Some(Self::Parameterized(labels)); }
            if let Some(labels) = joins::singleton::Labels::capture(resolver, q) { return Some(Self::Singleton(labels)); }
            if let Some(labels) = whole_row::functions::Joined::capture(resolver, q) { return Some(Self::FunctionRecord(labels)); }
            if let Some(labels) = joins::rollup::Labels::capture(resolver,q) { return Some(Self::RecordRollup(labels)); }
            if let Some(labels) = whole_row::lateral::Lateral::capture(resolver, q) { return Some(Self::LateralRecord(labels)); }
            if let Some(labels) = whole_row::Labels::capture(resolver, q) { return Some(Self::WholeRow(labels)); }
        }
        if let Some(labels) = lateral_join::Labels::capture(resolver, q, verbose) {
            return Some(Self::LateralJoin(labels));
        }
        if let Some(labels) = unique_pairs::Witness::capture(resolver, q, verbose) {
            return Some(Self::PairWitness(labels));
        }
        if let Some(labels) = unique_pairs::Labels::capture(resolver, q, verbose) {
            return Some(Self::UniquePairs(labels));
        }
        if let Some(labels) = lateral_result::Branches::capture(resolver, q, verbose) {
            return Some(Self::Branches(labels));
        }
        if let Some(labels) = derived::Expanded::capture(resolver, q, verbose) {
            return Some(Self::Expanded(labels));
        }
        if let Some(labels) = ancestor_membership::Labels::capture(resolver, q, verbose) {
            return Some(Self::AncestorMembership(labels));
        }
        if let Some(labels) = exists_probe::Labels::capture(resolver, q, verbose) {
            return Some(Self::ExistsProbe(labels));
        }
        if let Some(labels) = window::Labels::capture(resolver, q, verbose) {
            return Some(Self::Window(labels));
        }
        if let Some(labels) = function_group::Labels::capture(resolver, q, verbose) {
            return Some(Self::FunctionGroup(labels));
        }
        if let Some(labels) = derived::Labels::capture(resolver, q, verbose) {
            return Some(Self::Derived(labels));
        }
        if let Some(labels) = quantified::RowFilter::capture(resolver, q, verbose) {
            return Some(Self::RowFilter(labels));
        }
        if !verbose {
            if let Some(labels) = lateral_membership::Labels::capture(resolver, q) {
                return Some(Self::LateralMembership(labels));
            }
            if let Some(labels) = values_join::ProbeFilter::capture(resolver, q) {
                return Some(Self::ProbeFilter(labels));
            }
            if let Some(labels) = values_join::Labels::capture(resolver, q) {
                return Some(Self::ValuesJoin(labels));
            }
        }
        if let Some(labels) = pair_membership::Labels::capture(resolver, q, verbose) {
            return Some(Self::PairMembership(labels));
        }
        if let Some(labels) = joined_membership::Labels::capture(resolver, q, verbose) {
            return Some(Self::JoinedMembership(labels));
        }
        if let Some(labels) = computed_semi::Labels::capture(q, verbose) {
            return Some(Self::ComputedSemi(labels));
        }
        if let Some(values) = quantified::ValueRows::capture(q, verbose) {
            return Some(Self::ValueRows(values));
        }
        if !verbose {
            if let Some(range) = quantified::aggregate_input(q) {
                return Some(Self::AggregateProbe(range));
            }
        }
        if let Some(labels) = quantified::Labels::capture(q, verbose) {
            return Some(Self::Quantified(labels));
        }
        if let Some(probe) = extrema::Probe::capture(resolver, q, verbose) {
            return Some(Self::ExtremumProbe(probe));
        }
        if let Some(labels) = group_probe::Labels::capture(resolver, q, verbose) {
            return Some(Self::GroupProbe(labels));
        }
        if let Some(labels) = group_keys::Labels::capture(resolver, q, verbose) {
            return Some(Self::GroupKeys(labels));
        }
        if let Some(labels) = catalog_loop::Labels::capture(q, verbose) {
            return Some(Self::CatalogLoop(labels));
        }
        if let Some(labels) = lateral_result::Labels::capture(resolver, q, verbose) {
            return Some(Self::LateralResult(labels));
        }
        if let Some(labels) = scalar_values::Labels::capture(resolver, q, verbose) {
            return Some(Self::ScalarValues(labels));
        }
        if let Some(labels) = recursive_join::Labels::capture(resolver, q, verbose) {
            return Some(Self::RecursiveJoin(labels));
        }
        if let Some(labels) = group_join::Labels::capture(resolver, q, verbose) {
            return Some(Self::GroupedJoin(labels));
        }
        if let Some(labels) = row_compare::Labels::capture(resolver, q, verbose) {
            return Some(Self::RowCompare(labels));
        }
        if verbose {
            if q.relations.is_empty() && q.filter.is_empty() && !q.projection.is_empty() {
                let subjects = q.projection.iter().map(|target| {
                    let Expr::Predicate(predicate) = &target.expression else { return None };
                    let Predicate::Membership { subject, values, operator, .. } = predicate.as_ref() else { return None };
                    if !matches!(codegen::key_comparison(*operator), Some(query::Comparison::Eq | query::Comparison::Ne))
                        || !values.iter().all(|v| v.is_immutable() && !v.depends_on_row() && !v.uses_parameter())
                    {
                        return None;
                    }
                    resolver.plan_term(None, q, subject, false).ok()
                }).collect::<Option<Vec<_>>>();
                if let Some(subjects) = subjects { return Some(Self::ConstantLists(subjects)); }
            }
            if let Some(scan) = Self::function_scan(resolver, q) { return Some(scan); }
            if let Some(r) = super::records::Records::capture(resolver, q) { return Some(Self::Records(r)); }
        }
        if let Some(labels) = sets::Labels::capture(resolver, q, verbose) { return Some(Self::Sets(labels)); }
        if !verbose {
            if let Some(labels) = ordered::Labels::capture(resolver, q) { return Some(Self::Ordered(labels)); }
            if let Some(labels) = functions::Labels::capture(resolver, q) {
                return Some(Self::Functions(labels));
            }
            let mut source = q;
            while let [RangeTableEntry::View { query, .. }] = source.relations.as_slice() {
                source = query;
            }
            if let Some(query::SetOperation {
                operator: sql_types::query::SetOperator::UnionAll,
                input: query::SetInput::Compound(branches),
            }) = source.set.as_deref() {
                let mut used = std::collections::BTreeSet::new();
                let mut ranges = Vec::new();
                for branch in branches {
                    let [entry] = branch.query.relations.as_slice() else { return None };
                    let mut range = Range::new(entry)?;
                    range.alias = sql_types::postgres::identifier::unique(&range.alias, &mut used);
                    ranges.push(range);
                }
                return Some(Self::Append(ranges));
            }
        }
        let term = |e: &Expr, qualified| {
            integer(e).or_else(|| resolver.plan_term(None, q, e, qualified).ok())
        };
        let predicate = |p: &Predicate| term(&Expr::Predicate(Box::new(p.clone())), true);
        match q.relations.as_slice() {
            [l, r] => {
                if let Source::Join { kind: query::JoinKind::Full, conditions, .. } = q.sources.single_root()? {
                    if verbose || !q.filter.is_empty() { return None; }
                    let mut keys = None;
                    let mut filters = Vec::new();
                    for p in conditions {
                        if let Predicate::Compare {
                            operator, left: a @ Expr::Column(query::ColumnRef::Column(x)),
                            right: b @ Expr::Column(query::ColumnRef::Column(y)), ..
                        } = p {
                            if keys.is_none() && x.relation != y.relation
                                && codegen::key_comparison(*operator) == Some(query::Comparison::Eq)
                            {
                                let mut pair = [term(a, true)?, term(b, true)?];
                                if x.relation.0 != 0 { pair.swap(0, 1); }
                                keys = Some(pair);
                                continue;
                            }
                        }
                        filters.push(predicate(p)?);
                    }
                    return Some(Self::FullHash { left: Range::new(l)?, right: Range::new(r)?, keys: keys?, filters });
                }
                if let Source::Join { kind: query::JoinKind::Inner, conditions, .. } = q.sources.single_root()? {
                    if !verbose && matches!(conditions.as_slice(),
                        [Predicate::Compare { right: Expr::Quantified { any: true, .. }, .. }])
                    {
                        let [child] = q.subqueries.as_slice() else { return None };
                        let [c] = child.relations.as_slice() else { return None };
                        let filters = q.filter.iter().map(|p| resolver.plan_term(None, q,
                            &Expr::Predicate(Box::new(p.clone())), false).ok()).collect::<Option<_>>()?;
                        return Some(Self::SplitMembership([Range::new(l)?, Range::new(r)?, Range::new(c)?], filters));
                    }
                }
                let Source::Join {
                    kind: query::JoinKind::Left,
                    conditions,
                    ..
                } = q.sources.single_root()?
                else {
                    return None;
                };
                let left = Range::new(l)?;
                let (right, derived) = match r {
                    RangeTableEntry::Derived { query: child, lateral: false, .. }
                        if matches!(conditions.as_slice(), [Predicate::Truth(Expr::Boolean(false))]) => {
                        let [source] = child.relations.as_slice() else { return None };
                        (Range::new(source)?, Some(child.as_ref()))
                    }
                    _ => (Range::new(r)?, None),
                };
                let condition = joins::conjunction(
                    &conditions.iter().map(predicate).collect::<Option<Vec<_>>>()?,
                );
                let filters = q
                    .filter
                    .iter()
                    .map(predicate)
                    .collect::<Option<Vec<_>>>()?
                    .join(" AND ");
                let mut partition = String::new();
                for item in &q.projection {
                    if let Expr::Window(window) = &item.expression {
                        if !window.specification.order.is_empty() {
                            return None;
                        }
                        let keys = window
                            .specification
                            .partition
                            .iter()
                            .map(|e| term(e, true))
                            .collect::<Option<Vec<_>>>()?
                            .join(", ");
                        if !partition.is_empty() && partition != keys {
                            return None;
                        }
                        partition = keys;
                    }
                }
                let order = q
                    .order
                    .iter()
                    .map(|k| {
                        let e = match &k.expression {
                            Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                            expr => expr,
                        };
                        let mut s = term(e, true)?;
                        if k.descending {
                            s.push_str(" DESC")
                        }
                        if k.nulls_first != k.descending {
                            s.push_str(if k.nulls_first {
                                " NULLS FIRST"
                            } else {
                                " NULLS LAST"
                            })
                        }
                        Some(s)
                    })
                    .collect::<Option<Vec<_>>>()?
                    .join(", ");
                let (mut outer, mut inner, mut output) = (vec![], vec![], vec![]);
                if verbose {
                    let alias = quote(left.alias.clone());
                    outer = resolver
                        .plan_attributes(l.named_table()?.id)
                        .ok()?
                        .into_iter()
                        .map(|s| format!("{alias}.{s}"))
                        .collect();
                    let mut extra = vec![];
                    for target in &q.projection {
                        let e = &target.expression;
                        if let Expr::Call {
                            function: Function::NullExtend,
                            operands,
                            ..
                        } = e
                        {
                            let value = operands.get(1)?;
                            let text = term(value, true)?;
                            if !value.depends_on_row() || matches!(value, Expr::Coalesce { .. }) {
                                extra.push(text.clone());
                                output.push(format!("({text})"));
                            } else {
                                output.push(text);
                            }
                        } else {
                            let Expr::Column(query::ColumnRef::Column(var)) = e else {
                                return None;
                            };
                            if var.relation.0 == 0 {
                                output.push(term(e, true)?);
                                continue;
                            }
                            if var.relation.0 != 1 { return None; }
                            if let Some(child) = derived {
                                let query::ColumnIdentity::Output(slot) = var.identity else { return None };
                                let expr = &child.projection.get(slot.0)?.expression;
                                let text = resolver.plan_term(None, child, expr, true).ok()?;
                                if matches!(expr, Expr::Column(_)) {
                                    output.push(text.clone());
                                } else {
                                    output.push(format!("({text})"));
                                }
                                inner.push(text);
                                continue;
                            }
                            let text = term(e, true)?;
                            inner.push(text.clone());
                            output.push(text);
                        }
                    }
                    inner.extend(extra);
                }
                Some(Self::Left {
                    probe: membership::OnProbe::capture(resolver, None, q, conditions),
                    local_condition: match conditions.as_slice() {
                        [p] => resolver.local_plan_term(q, 1, &Expr::Predicate(Box::new(p.clone()))).ok(),
                        _ => None,
                    },
                    left,
                    right,
                    condition,
                    filters,
                    partition,
                    order,
                    output,
                    outer,
                    inner,
                })
            }
            [RangeTableEntry::Derived { query: child, .. }]
                if child.options.distinct && child.filter.is_empty() && q.filter.is_empty()
                    && q.grouping.is_none() && q.having.is_empty() && q.projection.iter().all(|t|
                        matches!(t.expression, Expr::Aggregate(_))) => {
                let [entry] = child.relations.as_slice() else { return None };
                let source = Range::new(entry)?;
                let output = q.projection.iter().map(|t| term(&t.expression, verbose)).collect::<Option<_>>()?;
                let input = child.projection.iter().map(|t|
                    resolver.plan_term(None, child, &t.expression, verbose).ok()).collect::<Option<_>>()?;
                Some(Self::GroupedInput { source, input, output, verbose })
            }
            [entry] if (!verbose || q.grouping.as_ref().is_none_or(|g| g.keys.is_empty()))
                && q.having.is_empty() && q.subqueries.is_empty()
                && q.projection.iter().any(|item| item.expression.contains_aggregate()) => {
                let source = Range::new(entry)?;
                let filters = q.filter.iter()
                    .map(|p| term(&Expr::Predicate(Box::new(p.clone())), false))
                    .collect::<Option<_>>()?;
                let detail = if verbose {
                    let targets = q.projection.iter().map(|item| term(&item.expression, false)).collect::<Option<_>>()?;
                    let attributes = resolver.plan_attributes(entry.named_table()?.id).ok()?;
                    Some((targets, attributes))
                } else { None };
                Some(Self::PlainAggregate { qualify_keys:false, source, filters, detail, extrema: extrema::Labels::capture(resolver,q) })
            }
            [l] if q.grouping.is_some() && verbose && q.filter.is_empty() => {
                let g = q.grouping.as_ref()?;
                let source = Range::new(l)?;
                let keys = g
                    .sets
                    .iter()
                    .map(|s| {
                        let [slot] = s.as_slice() else { return None };
                        term(&g.keys.get(*slot)?.expression, true)
                    })
                    .collect::<Option<Vec<_>>>()?;
                let input = g
                    .keys
                    .iter()
                    .map(|k| term(&k.expression, false))
                    .collect::<Option<Vec<_>>>()?;
                let group = |e: &Expr| {
                    let i = g.keys.iter().position(|k| k.expression == *e)?;
                    let text = input.get(i)?;
                    Some(if matches!(e, Expr::Column(_)) {
                        text.clone()
                    } else {
                        format!("({text})")
                    })
                };
                let output = q
                    .projection
                    .iter()
                    .map(|t| group(&t.expression))
                    .collect::<Option<Vec<_>>>()?;
                let having = q
                    .having
                    .iter()
                    .map(|p| {
                        let Predicate::Compare {
                            left,
                            right,
                            operator,
                            ..
                        } = p
                        else {
                            return None;
                        };
                        let arg = |e: &Expr| group(e).or_else(|| term(e, false));
                        Some(format!(
                            "({} {} {})",
                            arg(left)?,
                            codegen::key_comparison(*operator)?.symbol(),
                            arg(right)?
                        ))
                    })
                    .collect::<Option<Vec<_>>>()?
                    .join(" AND ");
                Some(Self::Groups {
                    source,
                    keys,
                    input,
                    output,
                    having,
                })
            }
            [l] if !verbose => {
                let [child] = q.subqueries.as_slice() else {
                    return None;
                };
                let [r] = child.relations.as_slice() else {
                    return None;
                };
                let left = Range::new(l)?;
                let mut right = Range::new(r)?;
                if left.alias == right.alias {
                    right.alias.push_str("_1")
                }
                match q.filter.as_slice() {
                    [Predicate::Exists { negated,.. }, Predicate::Compare{..}]
                    | [Predicate::Compare{..}, Predicate::Exists { negated,.. }] =>
                        exists::Labels::capture(resolver,q,child,*negated).map(Self::Exists),
                    [Predicate::Exists { negated, .. }] => {
                        if !negated {
                            if let Some(probe) = membership::OnProbe::capture(resolver, Some(q), child, &child.filter) {
                                return Some(Self::NestedExists([left, right], probe));
                            }
                        }
                        if let Some(labels) = exists::Labels::capture(resolver,q,child,*negated) {
                            return Some(Self::Exists(labels));
                        }
                        if *negated {return None}
                        let (mut join, mut local) = (vec![], vec![]);
                        for p in &child.filter {
                            let correlated = p.any_child(Expr::references_outer);
                            let text = resolver
                                .plan_term(
                                    Some(q),
                                    child,
                                    &Expr::Predicate(Box::new(p.clone())),
                                    correlated,
                                )
                                .ok()?;
                            if correlated {
                                join.push(text)
                            } else {
                                local.push(text)
                            }
                        }
                        if join.is_empty() {
                            return None;
                        }
                        Some(Self::Semi {
                            left,
                            right,
                            condition: joins::conjunction(&join),
                            filters: if local.is_empty() { String::new() } else { joins::conjunction(&local) },
                        })
                    }
                    [Predicate::Compare { right: Expr::Quantified { any: true, .. }, .. }]
                        if !child.filter.is_empty() && child.filter.iter().all(|p| p.any_child(Expr::references_outer)) =>
                        Some(Self::GroupedMembership([left, right])),
                    _ => membership::Labels::capture(resolver,q,child,left,right).map(Self::Membership),
                }
            }
            _ => None,
        }
    }

    fn render(self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        let mut lines = vec![];
        let root = node;
        while let Node::Projection { input, .. } = node {
            node = input
        }
        match self {
            Self::OuterValues(labels) => return labels.render(access, node),
            Self::ConstantGroup => return matches!(node, Node::OneRow)
                .then(|| vec!["Result".into(), "  Replaces: Aggregate".into()]),
            Self::ValuesJoin(labels) => return labels.render(access, node),
            Self::LateralMembership(labels) => return labels.render(access, node),
            Self::ProbeFilter(labels) => return labels.render(access, node),
            Self::Branches(labels) => return labels.render(access, node),
            Self::PairWitness(labels) => return labels.render(access, node),
            Self::UniquePairs(labels) => return labels.render(access, node),
            Self::LateralJoin(labels) => return labels.render(access, node),
            Self::WholeRow(labels) => return labels.render(access, root),
            Self::GroupedProduct(labels) => return labels.render(access, node),
            Self::ArrayJoin(labels) => return labels.render(node),
            Self::InheritedLookup(labels) => return labels.render(access, node),
            Self::SingletonInputs(labels) => return labels.render(access,node),
            Self::FullGroup(labels) => return labels.render(access,node),
            Self::FullValues(labels) => return labels.render(node),
            Self::FixedProbe(labels) => return labels.render(access, node),
            Self::FullConstant(labels) => return labels.render(access, node),
            Self::PostFilter(labels) => return labels.render(access, node),
            Self::LookupOrder(labels) => return labels.render(access, node),
            Self::Movable(labels) => return labels.render(access, node),
            Self::Disjunction(labels) => return labels.render(access, root),
            Self::ProjectedHash(labels) => return labels.render(access, node),
            Self::SharedAppend(labels) => return labels.render(access, root),
            Self::DriverScan(labels) => return labels.render(access, node),
            Self::JoinAliases(labels) => return labels.render(access, root),
            Self::NestedParameters(labels) => return labels.render(access, node),
            Self::NestedOuter(labels) => return labels.render(access, node),
            Self::EmptyJoin(labels) => return labels.render(node),
            Self::MarkerJoin(labels) => return labels.render(access, node),
            Self::DependentJoin(labels) => return labels.render(access, node),
            Self::BranchJoin(labels) => return labels.render(access, node),
            Self::SeekJoin(labels) => return labels.render(access, node),
            Self::CompositeProbe(labels) => return labels.render(access, node),
            Self::ProbeChainJoin(labels) => return labels.render(access, node),
            Self::NullableAnyJoin(labels) => return labels.render(access, node),
            Self::DerivedSetJoin(labels) => return labels.render(access, node),
            Self::ParameterScan(labels) => return labels.render(access, node),
            Self::LateralFunction(labels) => return labels.render(access, node),
            Self::SeriesGroup(labels) => return labels.render(access, node),
            Self::SeriesFilterJoin(labels) => return labels.render(access, node),
            Self::FilteredProbeJoin(labels) => return labels.render(access, node),
            Self::FixedExistsJoin(labels) => return labels.render(access, node),
            Self::ProjectedKey(labels) => return labels.render(access,node),
            Self::FilteredExtensionJoin(labels) => return labels.render(access, node),
            Self::SampledJoin(labels) => return labels.render(access, node),
            Self::CorrelatedAppend(labels) => return labels.render(access, node),
            Self::ValueProbeJoin(labels) => return labels.render(access, node),
            Self::ArmsJoin(labels) => return labels.render(access, node),
            Self::GatesJoin(labels) => return labels.render(access, node),
            Self::PartialJoin(labels) => return labels.render(access, node),
            Self::AlternativesJoin(labels) => return labels.render(access, node),
            Self::AntiProbeJoin(labels) => return labels.render(access, node),
            Self::SortedGroup(labels) => return labels.render(access, node),
            Self::ReverseProbe(labels) => return labels.render(access, node),
            Self::ForeignJoin(labels) => return labels.render(access, node),
            Self::ScalarGateJoin(labels) => return labels.render(access, node),
            Self::IndexedBranchJoin(labels) => return labels.render(access, node),
            Self::PairedJoin(labels) => return labels.render(access, node),
            Self::SemiFilterJoin(labels) => return labels.render(access, node),
            Self::ProbeHashJoin(labels) => return labels.render(access, node),
            Self::AggregateLookupJoin(labels) => return labels.render(access, node),
            Self::LocalLateralJoin(labels) => return labels.render(access, node),
            Self::ScopeJoin(labels) => return labels.render(access, node),
            Self::MergeKeyJoin(labels) => return labels.render(access, node),
            Self::RestrictedJoin(labels) => return labels.render(access, node),
            Self::PulledJoin(labels) => return labels.render(access, node),
            Self::LimitedJoin(labels) => return labels.render(access, node),
            Self::OptionalProduct(labels) => return labels.render(access, node),
            Self::DerivedProbe(labels) => return labels.render(access, node),
            Self::SingleRow(labels) => return labels.render(access, root),
            Self::Singleton(labels) => return labels.render(access, root),
            Self::GatedProduct(labels) => return labels.render(access,node),
            Self::Extension(labels) => return labels.render(access,node),
            Self::Factored(labels) => return labels.render(access,node),
            Self::SkippedInput(labels) => return labels.render(access,node),
            Self::PreservedInput(labels) => return labels.render(access, node),
            Self::LateralEmpty(labels) => return labels.render(access, node),
            Self::Qualification(labels) => return labels.render(access, node),
            Self::IndexedAny(labels) => return labels.render(access, node),
            Self::RowAny(labels) => return labels.render(access, node),
            Self::Binary(labels) => return labels.render(access, node),
            Self::Partitioned(labels) => return labels.render(access, node),
            Self::Computed(labels) => return labels.render(access, node),
            Self::Unit(labels) => return labels.render(access, node),
            Self::ConstantScan(labels) => return labels.render(access, node),
            Self::Forwarded(labels) => return labels.render(access, node),
            Self::FilteredSemi(labels) => return labels.render(access, node),
            Self::DriverChain(labels) => return labels.render(access, node),
            Self::ForwardUsing(labels) => return labels.render(access, node),
            Self::Forward(labels) => return labels.render(access, node),
            Self::ProjectedRange(labels) => return labels.render(access, node),
            Self::Restriction(labels) => return labels.render(access, node),
            Self::AppendLookup(labels) => return labels.render(access, node),
            Self::ParameterGate(labels) => return labels.render(access, node),
            Self::Propagated(labels) => return labels.render(access, node),
            Self::Parameterized(labels) => return labels.render(access, root),
            Self::AppendJoin(labels) => return labels.render(access, root),
            Self::ForwardAppend(labels) => return labels.render(access, root),
            Self::ConstantKeys(labels) => return labels.render(access, node),
            Self::Dimensions(labels) => return labels.render(access, root),
            Self::LateralProduct(labels) => return labels.render(access, node),
            Self::Witness(labels) => return labels.render(access, node),
            Self::Guard(labels) => return labels.render(access, node),
            Self::RecordRollup(labels) => return labels.render(access, node),
            Self::LateralRecord(labels) => return labels.render(access, root),
            Self::FunctionRecord(labels) => return labels.render(access, root),
            Self::Expanded(labels) => return labels.render(access, node),
            Self::AncestorMembership(labels) => return labels.render(access, node),
            Self::ExistsProbe(labels) => return labels.render(access, node),
            Self::Window(labels) => return labels.render(access, root),
            Self::RowCompare(labels) => return labels.render(access, root),
            Self::GroupedJoin(labels) => return labels.render(access, root),
            Self::RecursiveJoin(labels) => return labels.render(access, node),
            Self::ScalarValues(labels) => return labels.render(root),
            Self::LateralResult(labels) => return labels.render(access, node),
            Self::CatalogLoop(labels) => return labels.render(access, node),
            Self::ExtremumProbe(probe) => return probe.render(access, node),
            Self::GroupProbe(labels) => return labels.render(access, node),
            Self::GroupKeys(labels) => return labels.render(access, node),
            Self::ValueRows(values) => return values.render(node),
            Self::ScalarAggregate(labels) => return labels.render(access, node),
            Self::AggregateProbe(range) => return quantified::render_aggregate(range, access, node),
            Self::Quantified(labels) => return labels.render(root, node),
            Self::Derived(labels) => return labels.render(access, root),
            Self::Sets(labels) => return labels.render(access, root),
            Self::ConstantLists(subjects) => {
                let Node::Projection { expressions: plan::Projection::Expressions { items, .. }, input } = root
                    else { return None };
                if !matches!(input.as_ref(), Node::OneRow) || items.len() != subjects.len() { return None; }
                let mut output = Vec::new();
                for (item, subject) in items.iter().zip(subjects) {
                    let plan::ProjectionItem::Compute { expr, .. } = item else { return None };
                    let scalar::PhysicalExprKind::In { input, members, all, .. } = expr.kind() else { return None };
                    let ty = input.result_type().builtin()?;
                    ty.array_type()?;
                    // Report the post-coercion values of the actual physical operands.
                    let elements = members.iter().map(|member| {
                        let value = member.evaluate(&[]).ok()?;
                        if value.is_null() { return Some(None); }
                        if member.result_type().builtin()? != ty { return None; }
                        Some(Some(scalar::type_output(&value, ty).ok()?))
                    }).collect::<Option<Vec<_>>>()?;
                    let array = sql_types::postgres::Array::vector(1, elements).to_string().replace(char::from(39), "''");
                    let op = if *all { "<> ALL" } else { "= ANY" };
                    output.push(format!("({subject} {op} ('{array}'::{}[]))", ty.display_name()));
                }
                lines.push("Result".into());
                lines.push(format!("  Output: {}", output.join(", ")));
            }
            Self::Ordered(labels) => return labels.render(access, node),
            Self::Functions(labels) => return labels.render(node),
            Self::FunctionGroup(labels) => return labels.render(node),
            Self::Records(records) => return records.render(node),
            Self::CompositeScan { name, output, ty, call } => {
                let Node::FunctionScan { function, input: None, .. } = node else { return None };
                let term = match function.kind() {
                    scalar::PhysicalExprKind::Constant(value) if value.is_null() => format!("NULL::{ty}"),
                    scalar::PhysicalExprKind::Constant(value) => {
                        let raw = std::str::from_utf8(value.as_bytes().ok()??).ok()?;
                        format!("'{}'::{ty}", raw.replace('\'', "''"))
                    }
                    _ => call,
                };
                lines.push(format!("Function Scan on {name}"));
                lines.push(format!("  Output: {output}"));
                lines.push(format!("  Function Call: {term}"));
            }
            Self::FunctionScan { name, alias, output, call } => {
                if !matches!(node, Node::FunctionScan { .. }) { return None; }
                lines.push(format!("Function Scan on {name} {alias}"));
                lines.push(format!("  Output: {output}"));
                lines.push(format!("  Function Call: {call}"));
            }
            Self::GroupedInput { source, input: labels, output, verbose } => {
                let Node::Aggregate { input, keys, sets, .. } = node else { return None };
                if !keys.is_empty() || !sets.is_empty() { return None; }
                node = input;
                while let Node::Projection { input, .. } = node { node = input; }
                let Node::Aggregate { input, input_layout, keys, sets, expressions, .. } = node else { return None };
                if !plan::hash_group_keys(sets, input_layout, expressions) || sets.len() != 1 { return None; }
                let groups = keys.iter().map(|k| labels.get(k.slot.0).map(String::as_str))
                    .collect::<Option<Vec<_>>>()?;
                let scan = source.scan(access, base(input)?, verbose)?;
                lines.push("Aggregate".into());
                if verbose { lines.push(format!("  Output: {}", output.join(", "))); }
                lines.push("  ->  HashAggregate".into());
                if verbose { lines.push(format!("        Output: {}", labels.join(", "))); }
                lines.push(format!("        Group Key: {}", groups.join(", ")));
                lines.push(format!("        ->  {scan}"));
                if verbose { lines.push(format!("              Output: {}", labels.join(", "))); }
            }
            Self::Append(ranges) => {
                let Node::Append { children } = node else { return None };
                if children.len() != ranges.len() {
                    return None;
                }
                lines.push("Append".to_owned());
                for (range, input) in ranges.iter().zip(children) {
                    let scan = range.scan(access, base(input)?, false)?;
                    lines.push(format!("  ->  {scan}"));
                }
            }
            Self::FullHash { left, right, mut keys, filters } => {
                let Node::Join { outer, inner: Inner::Table(rhs),
                    method: plan::JoinMethod::HashPairs { build_left, .. }, .. } = node else { return None };
                let mut scans = [left.scan(access, base(outer)?, false)?, right.scan(access, rhs, false)?];
                if *build_left {
                    keys.swap(0, 1);
                    scans.swap(0, 1);
                }
                lines.push("Hash Full Join".into());
                lines.push(format!("  Hash Cond: ({} = {})", keys[0], keys[1]));
                if !filters.is_empty() {
                    lines.push(format!("  Join Filter: {}", filters.join(" AND ")));
                }
                lines.push(format!("  ->  {}", scans[0]));
                lines.push("  ->  Hash".into());
                lines.push(format!("        ->  {}", scans[1]));
            }
            Self::Left {
                probe,
                local_condition,
                left,
                right,
                condition,
                filters,
                partition,
                order,
                output,
                outer,
                inner,
            } => {
                let mut prefix = String::new();
                let mut pad = String::from("  ");
                if !order.is_empty() {
                    let Node::Sort { input, .. } = node else {
                        return None;
                    };
                    node = input;
                    lines.push("Sort".into());
                    lines.push(format!("  Sort Key: {order}"));
                    prefix = "  ->  ".into();
                    pad = "        ".into();
                }
                if !partition.is_empty() {
                    let Node::WindowAggregates { input, .. } = node else {
                        return None;
                    };
                    let Node::Sort { input, .. } = input.as_ref() else {
                        return None;
                    };
                    node = input;
                    lines.push(format!("{prefix}WindowAgg"));
                    lines.push(format!("{pad}Window: w1 AS (PARTITION BY {partition})"));
                    lines.push(format!("{pad}->  Sort"));
                    lines.push(format!("{pad}      Sort Key: {partition}"));
                    prefix = format!("{pad}      ->  ");
                    pad.push_str("            ");
                }
                while let Node::Projection { input, .. } | Node::Filter { input, .. } = node {
                    node = input
                }
                let Node::Join {
                    outer: lhs,
                    inner: input,
                    method,
                    condition: join,
                } = node
                else {
                    return None;
                };
                let hash = match method {
                    executor::plan::JoinMethod::Hash { .. } => true,
                    executor::plan::JoinMethod::NestedLoop { probe: None } => false,
                    _ => return None,
                };
                if let Inner::Query(plan) = input {
                    if !hash && join.reuse == InnerReuse::Materialize && output.is_empty()
                        && partition.is_empty() && order.is_empty()
                        && (bitmap_scan(&plan.root) || join.output == plan::JoinOutput::Anti)
                    {
                        let anti = join.output == plan::JoinOutput::Anti;
                        let mut subplan = Vec::new();
                        let mut rows = if anti {
                            vec!["Nested Loop Anti Join".into()]
                        } else {
                            let condition = probe?.render(access, join, &mut subplan)?;
                            vec!["Nested Loop Left Join".into(), format!("  Join Filter: {condition}")]
                        };
                        let first = loop_scan(access, &left, lhs)?;
                        let test = if anti { Some(local_condition.as_deref()?) } else { None };
                        let second = if bitmap_scan(&plan.root) {
                            bitmap_path(access, &right, &plan.root, test)?
                        } else if matches!(&plan.root, Node::Scan {access:ScanAccess::Secondary {
                            key: plan::IndexSearch::Point(_), .. },..}) {
                            vec![right.scan_path(access, &plan.root, false, true)?,
                                format!("  Index Cond: {}", test?)]
                        } else {
                            return None;
                        };
                        joins::child(&mut rows, first);
                        let mut buffer = vec!["Materialize".into()];
                        joins::child(&mut buffer, second);
                        joins::child(&mut rows, buffer);
                        rows.extend(subplan.into_iter().map(|s|format!("  {s}")));
                        return Some(rows);
                    }
                }
                if let (Inner::Query(plan), Some(on)) = (input, &probe) {
                    if !hash && join.reuse == InnerReuse::Materialize && join.predicates.is_empty()
                        && join.on_probes.is_empty() && output.is_empty() && filters.is_empty()
                    {
                        lines.push(format!("{prefix}Nested Loop Left Join"));
                        lines.push(format!("{pad}->  {}", left.path(access, lhs, false)?));
                        lines.push(format!("{pad}->  Materialize"));
                        on.render_right(access, &right, &plan.root, &pad, &mut lines)?;
                        return Some(lines);
                    }
                }
                if let (Inner::Table(table), Some(on)) = (input, probe.as_ref()) {
                    if !hash && join.reuse == InnerReuse::Materialize && output.is_empty()
                        && partition.is_empty() && order.is_empty() && filters.is_empty()
                        && !select::ReadCatalog::seqscan_enabled(&access)
                    {
                        let mut subplan = Vec::new();
                        let test = on.render(access, join, &mut subplan)?;
                        let mut rows = vec!["Nested Loop Left Join".into(), format!("  Join Filter: {test}")];
                        joins::child(&mut rows, loop_scan(access, &left, lhs)?);
                        let mut buffer = vec!["Materialize".into()];
                        joins::child(&mut buffer, vec![right.scan(access, table, false)?, "  Disabled: true".into()]);
                        joins::child(&mut rows, buffer);
                        rows.extend(subplan.into_iter().map(|s|format!("  {s}")));
                        return Some(rows);
                    }
                }
                let empty = join.reuse == InnerReuse::Empty;
                let rhs = match input {
                    Inner::Table(table) => table,
                    Inner::Query(plan) if empty => base(&plan.root)?,
                    _ => return None,
                };
                let verbose = !output.is_empty();
                if verbose && !empty || !hash && join.reuse == InnerReuse::Scan {
                    return None;
                }
                let name = if hash { "Hash" } else { "Nested Loop" };
                lines.push(format!("{prefix}{name} Left Join"));
                if verbose {
                    lines.push(format!("{pad}Output: {}", output.join(", ")))
                }
                let label = if hash { "Hash Cond" } else { "Join Filter" };
                let mut subplan = Vec::new();
                let condition = if let Some(probe) = probe {
                    probe.render(access, join, &mut subplan)?
                } else {
                    condition
                };
                if hash || !join.predicates.is_empty() || !join.on_probes.is_empty() {
                    lines.push(format!("{pad}{label}: {condition}"));
                }
                if !filters.is_empty() {
                    lines.push(format!("{pad}Filter: {filters}"))
                }
                lines.push(format!(
                    "{pad}->  {}",
                    left.scan(access, base(lhs)?, verbose)?
                ));
                if verbose {
                    lines.push(format!("{pad}      Output: {}", outer.join(", ")))
                }
                if empty {
                    lines.push(format!("{pad}->  Result"));
                    if verbose {
                        lines.push(format!("{pad}      Output: {}", inner.join(", ")));
                        lines.push(format!(
                            "{pad}      Replaces: Scan on {}",
                            quote(right.alias)
                        ));
                    }
                    lines.push(format!("{pad}      One-Time Filter: false"));
                } else {
                    lines.push(format!(
                        "{pad}->  {}",
                        if hash { "Hash" } else { "Materialize" }
                    ));
                    lines.push(format!(
                        "{pad}      ->  {}",
                        right.scan(access, rhs, verbose)?
                    ));
                }
                lines.extend(subplan.into_iter().map(|line| format!("{pad}{line}")));
            }
            Self::ValuesAggregate => {
                let Node::Aggregate { input, keys, sets, .. } = node else {return None};
                if !keys.is_empty() || sets.len()>1 {return None;}
                let mut child=&**input;
                while let Node::Projection {input,..}=child {child=input;}
                if !matches!(child,Node::Values{..}){return None;}
                lines.push("Aggregate".into());
                lines.push(r#"  ->  Values Scan on "*VALUES*""#.into());
            }
            Self::PlainAggregate { qualify_keys, source, filters, detail, extrema } => {
                if let Some(labels) = extrema {
                    if let Some(plan) = labels.render(access, &source, node, &filters) {return Some(plan);}
                }
                let Node::Aggregate { input, keys, sets, hashed, .. } = node else { return None };
                if sets.len() > 1 { return None; }
                if let Node::Sort { input: sorted, keys: order, presorted: 0, .. } = input.as_ref() {
                    if *hashed || !sets.is_empty() || !filters.is_empty() { return None; }
                    let labels = ordered::input_names(access, sorted, order)?;
                    let scan = source.scan(access, base(sorted)?, detail.is_some())?;
                    if keys.is_empty() {
                        lines.push("Aggregate".into());
                    } else {
                        lines.push("GroupAggregate".into());
                        lines.push(format!("  Group Key: {}", ordered::Labels::keys(&labels, keys)?));
                    }
                    let scan_output = if let Some((targets, _)) = &detail {
                        lines.push(format!("  Output: {}", targets.join(", ")));
                        Some(ordered::projection_names(access, sorted)?.join(", "))
                    } else { None };
                    lines.push("  ->  Sort".into());
                    let mut sort_names = labels;
                    if let Some(output) = &scan_output {
                        lines.push(format!("        Output: {output}"));
                    }
                    if qualify_keys || scan_output.is_some() {
                        for name in &mut sort_names {
                            *name = format!("{}.{}", quote(source.alias.clone()), name);
                        }
                    }
                    lines.push(format!("        Sort Key: {}", ordered::Labels::keys(&sort_names, order)?));
                    lines.push(format!("        ->  {scan}"));
                    if let Some(output) = scan_output { lines.push(format!("              Output: {output}")); }
                    return Some(lines);
                }
                if !keys.is_empty() { return None; }
                let mut child = input.as_ref();
                while let Node::Projection { input, .. } = child {
                    child = input;
                }
                if let Node::Filter { input, .. } = child {
                    if filters.is_empty() { return None; }
                    child = input;
                } else if !filters.is_empty() {
                    return None;
                }
                let scan = source.scan(access, base(child)?, detail.is_some())?;
                lines.push("Aggregate".into());
                if let Some((output, _)) = &detail { lines.push(format!("  Output: {}", output.join(", "))); }
                lines.push(format!("  ->  {scan}"));
                if let Some((_, columns)) = &detail {
                    if !columns.is_empty() { lines.push(format!("        Output: {}", columns.join(", "))); }
                }
                match filters.as_slice() {
                    [] => {}
                    [term] => lines.push(format!("        Filter: {term}")),
                    _ => lines.push(format!("        Filter: ({})", filters.join(" AND "))),
                }
            }
            Self::Groups {
                source,
                keys,
                input,
                output,
                having,
            } => {
                if let Node::Filter { input, .. } = node {
                    node = input
                }
                let Node::Aggregate {
                    input: child,
                    sets,
                    input_layout,
                    expressions,
                    ..
                } = node
                else {
                    return None;
                };
                if !plan::hash_group_keys(sets, input_layout, expressions) {
                    return None;
                }
                let empty = sets.iter().filter(|set| set.key_count == 0).count();
                lines.push(if empty == 0 { "HashAggregate" } else { "MixedAggregate" }.into());
                lines.push(format!("  Output: {}", output.join(", ")));
                lines.extend(keys.into_iter().map(|key| format!("  Hash Key: {key}")));
                lines.extend((0..empty).map(|_| "  Group Key: ()".to_owned()));
                if !having.is_empty() {
                    lines.push(format!("  Filter: {having}"))
                }
                lines.push(format!(
                    "  ->  {}",
                    source.scan(access, base(child)?, true)?
                ));
                lines.push(format!("        Output: {}", input.join(", ")));
            }
            Self::Semi {
                left,
                right,
                condition,
                filters,
            } => {
                if let Node::IndexNestedLoopJoin(probe) = node {
                    let table = &probe.inner.table;
                    let (index, key) = joins::movable::index(access, table, probe.inner.index)?;
                    let outer = ordered::input_name(access, &probe.outer, probe.outer_slot.0)?;
                    lines.push("Nested Loop".into());
                    lines.push(format!("  ->  {}", left.scan(access, base(&probe.outer)?, false)?));
                    lines.push(format!("  ->  Index Scan using {index} on {}", right.relation(access, table, false)?));
                    lines.push(format!("        Index Cond: ({key} = {}.{outer})", quote(left.alias)));
                    if !filters.is_empty() {
                        lines.push(format!("        Filter: {filters}"));
                    }
                    return Some(lines);
                }
                let Node::SubqueryFilter {
                    outer,
                    inner: Inner::Table(inner),
                    test:
                        SubqueryTest::Exists {
                            membership: None, ..
                        },
                    ..
                } = node
                else {
                    return None;
                };
                lines.push("Nested Loop Semi Join".into());
                lines.push(format!("  Join Filter: {condition}"));
                lines.push(format!("  ->  {}", left.scan(access, base(outer)?, false)?));
                lines.push("  ->  Materialize".into());
                lines.push(format!("        ->  {}", right.scan(access, inner, false)?));
                if !filters.is_empty() {
                    lines.push(format!("              Filter: {filters}"))
                }
            }
            Self::RowFilter(labels) => return labels.render(access,node),
            Self::NestedExists([left, right], probe) => {
                let Node::Join { outer, inner: Inner::Table(rhs), condition,
                    method: plan::JoinMethod::NestedLoop { probe: None } } = node else { return None };
                if condition.output != plan::JoinOutput::Semi || condition.reuse != InnerReuse::Materialize
                    || condition.predicates.len() != 1 { return None; }
                let mut subplan = Vec::new();
                let filter = probe.render(access, condition, &mut subplan)?;
                lines.push("Nested Loop Semi Join".into());
                lines.push(format!("  Join Filter: {filter}"));
                lines.push(format!("  ->  {}", left.path(access, outer, false)?));
                lines.push("  ->  Materialize".into());
                lines.push(format!("        ->  {}", right.scan(access, rhs, false)?));
                lines.extend(subplan.into_iter().map(|s| format!("  {s}")));
            }
            Self::Exists(labels) => return labels.render(access, node),
            Self::Exclusion(labels) => return labels.render(access, node),
            Self::JoinedExists(labels) => return labels.render(access, node),
            Self::PairMembership(labels) => return labels.render(access, node),
            Self::JoinedMembership(labels) => return labels.render(access, node),
            Self::ComputedSemi(labels) => return labels.render(access,root,node),
            Self::GroupedMembership([left, right]) =>
                return membership::grouped(access, &left, &right, node, "", "", &[]),
            Self::SplitMembership(ranges, filters) => return membership::split(access, ranges, node, filters),
            Self::Membership(labels) => return labels.render(access,node),
        }
        Some(lines)
    }
}

fn loop_scan(access: &Access<'_>, range: &Range, node: &Node) -> Option<Vec<String>> {
    if bitmap_scan(node) {
        return bitmap_path(access, range, node, None);
    }
    let mut lines = vec![range.path(access, node, false)?];
    if base(node).is_some() && !select::ReadCatalog::seqscan_enabled(&access) {
        lines.push("  Disabled: true".into());
    }
    Some(lines)
}

fn bitmap_scan(node: &Node) -> bool {
    matches!(node,Node::Scan {access:ScanAccess::Secondary {key:plan::IndexSearch::Tuple(search),..},..} if search.bitmap)
}

fn bitmap_path(
    access: &Access<'_>,
    range: &Range,
    node: &Node,
    test: Option<&str>,
) -> Option<Vec<String>> {
    let Node::Scan {
        table,
        access:
            ScanAccess::Secondary {
                index,
                key: plan::IndexSearch::Tuple(search),
            },
    } = node
    else {
        return None;
    };
    if !search.bitmap || search.bound.len() != usize::from(test.is_some()) {
        return None;
    }
    let relation = range.relation(access, table, false)?;
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
    let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
    let mut lines = vec![format!("Bitmap Heap Scan on {relation}")];
    let mut probe = vec![format!("Bitmap Index Scan on {name}")];
    if let Some(test) = test {
        lines.push(format!("  Recheck Cond: {test}"));
        probe.push(format!("  Index Cond: {test}"));
    }
    joins::child(&mut lines, probe);
    Some(lines)
}

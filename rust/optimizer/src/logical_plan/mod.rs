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

//! Build the relational tree and preserve range identities across query scopes.

pub(crate) mod scope;
pub use scope::Scope;
mod nodes;
mod output;
pub use output::key_output;
pub(crate) use output::{final_outputs, row_limit, needs_row};
pub(crate) mod join;
pub use nodes::{JoinScope, LogicalOperator, RecursiveAnchor, RowLimit, RowProbe, ScalarProbe, SetBranchExecution,
    SubqueryTest, Unsupported, WorkTable};

/// Statement-local occurrence, independent of join order and SQL aliases.
/// A scope transformation must move or discard this value exactly once.
pub struct ScanBinding<'sql> {
    instance: usize,
    relation: query::RelationRef<'sql>,
}

impl ScanBinding<'_> {
    pub fn instance(&self) -> usize { self.instance }
}

impl<'sql> std::ops::Deref for ScanBinding<'sql> {
    type Target = query::RelationRef<'sql>;
    fn deref(&self) -> &Self::Target { &self.relation }
}

impl std::ops::DerefMut for ScanBinding<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.relation }
}

/// Metadata needed to associate one authorization record with one scan.
/// The index in the root statement's list is stable across subplans.
pub struct SourceIdentity {
    pub table: sql_types::Oid,
    pub version: std::num::NonZeroU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SourceAction { Insert, Update, Delete }

/// A direct mutation has one target. Keep the target column identities
/// in assignments and tests until the write builder knows their layout.
pub enum Modification {
    Insert(query::InsertValues),
    Update {
        rows: query::UpdateRows,
        /// An additional restriction in the joined view driver's namespace.
        driver_filter: Option<Box<query::Predicate>>,
    },
    Delete(query::DeleteRows),
}

pub fn build_write(statement:query::BoundWrite)->LogicalPlan<'static>{
    let command=match statement{
        query::BoundWrite::Insert(insert)=>Modification::Insert(insert),
        query::BoundWrite::Update(rows) => Modification::Update {
            rows,
            driver_filter: None,
        },
        query::BoundWrite::Delete(delete)=>Modification::Delete(delete),
    };
    LogicalPlan::new(LogicalOperator::Modify{command:Box::new(command),strategy:None})
}

/// The initial scope owns all bindings. No lookup, elimination, folding or
/// subquery planning is performed while importing the operator graph.
pub fn build(query: query::BoundQuery<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    debug_assert!(query.has_valid_conditions());
    let parameters=output::parameters(&query);
    let mut sources = Vec::new();
    let scope = Scope::build(query, &mut sources);
    let mut plan = LogicalPlan::scoped(scope);
    plan.sources = sources;
    plan.parameters=parameters;
    Ok(plan)
}
/// Pull-based definitions whose last live consumer was removed. Retain
/// their original ordinals for EXPLAIN without opening their scans.
pub struct Initializers<'sql, Bindings=()> {
    pub names: Vec<String>,
    pub definitions: Vec<(usize, LogicalPlan<'sql, Bindings>)>,
}

/// Own the relational tree and the authorized inputs that became unused
/// during CTE localization. The latter must still be accounted for once.
pub struct LogicalPlan<'sql, Bindings=()> {
    bindings:Bindings,
    parameters:std::collections::BTreeMap<usize,sql_types::SqlType>,
    sources: Vec<SourceIdentity>,
    pub(crate) retained: Option<Box<Initializers<'sql,Bindings>>>,
    pub(crate) scan_cost: Option<f64>,
    pub(crate) startup: Vec<query::Expr>,
    pub(crate) empty: bool,
    pub(crate) action: Option<SourceAction>,
    pub(crate) action_filter: bool,
    pub(crate) statement: crate::physical_planner::Statement,
    pub(crate) root: LogicalOperator<'sql>,
    pub(crate) discarded: Vec<ScanBinding<'sql>>,
}

impl<'sql> LogicalPlan<'sql> {
    pub(crate) fn scoped(scope: Scope<'sql>) -> Self {
        Self::new(LogicalOperator::Scope(Box::new(scope)))
    }

    fn new(root:LogicalOperator<'sql>)->Self{
        Self {
            root, bindings:(), parameters:Default::default(), action:None, action_filter:false,
            sources: Vec::new(), retained: None, discarded: Vec::new(), scan_cost: None, startup: Vec::new(), empty: false, statement: Default::default(),
        }
    }


    /// Move each authorized input once after the path arena is gone.
    /// Initializers keep their original statement-wide scan identities.
    pub(crate) fn bind<C:crate::Statistics>(
        mut self,catalog:&mut C,initializer:bool,
    )->Result<LogicalPlan<'sql,C::Bindings>,C::Error>{
        let retained=if let Some(plans)=self.take_initializers(){
            let mut definitions=Vec::with_capacity(plans.definitions.len());
            for (ordinal,init) in plans.definitions {
                definitions.push((ordinal,init.bind(catalog,true)?));
            }
            Some(Box::new(Initializers{names:plans.names,definitions}))
        }else{None};
        let bindings=if initializer {
            let mut instances=self.discarded.iter().map(ScanBinding::instance).collect::<Vec<_>>();
            self.root.walk(crate::logical_optimizer::Traversal::TopDown,&mut |node|{
                use LogicalOperator::*;
                match node{
                    Scan{table,..}|Sample{table,..}|Recursive{joined:Some((_,table)),..}=>instances.push(table.instance()),
                    _=>(),
                }
                Ok::<_,C::Error>(())
            })?;
            catalog.take_bindings(Some(instances))?
        }else{
            catalog.take_bindings(None)?
        };
        Ok(LogicalPlan{root:self.root,sources:self.sources,retained,bindings,discarded:self.discarded,parameters:self.parameters,
            scan_cost:self.scan_cost,startup:self.startup,empty:self.empty,action:self.action,
            action_filter:self.action_filter,statement:self.statement})
    }
}

impl<'sql> LogicalOperator<'sql> {
    pub(crate) fn output(&self) -> Option<&[query::TargetEntry<'sql>]> {
        use LogicalOperator::*;
        let mut node=self;
        loop {
            match node{
                Scope(scope)=>return Some(&scope.output.columns),
                Recursive{traversal:Some((_,targets)),..}=>return Some(targets),
                Recursive{projection,..}=>return Some(projection),
                Project{columns,..}|Aggregate{columns,..}|Window{columns,..}=>return Some(columns),
                Filter{input,..}|Page{input,..}|Limit{input,..}|Order{input,..}|Distinct{input,..}=>node=input,
                _=>return None,
            }
        }
    }
}

impl<'sql,Bindings> LogicalPlan<'sql,Bindings>{
    pub fn take_initializers(&mut self) -> Option<Initializers<'sql,Bindings>> {
        self.retained.take().map(|plans| *plans)
    }

    pub fn for_action(mut self, action: Option<SourceAction>) -> Self {
        self.action=action;
        self
    }

    pub fn action_filter(&self) -> bool {self.action_filter}

    pub fn sources(&self) -> &[SourceIdentity] {
        &self.sources
    }

    /// The outer projection owns target names, source identities and ordinals.
    /// Pass-through operators do not need a second copy of those expressions.
    pub fn output(&self) -> Option<&[query::TargetEntry<'sql>]> {
        self.root.output()
    }

    pub fn take_parameters(&mut self)->std::collections::BTreeMap<usize,sql_types::SqlType>{
        std::mem::take(&mut self.parameters)
    }

    pub fn root(&self) -> &LogicalOperator<'sql> {
        &self.root
    }

    /// Policy for producing the selected statement result.
    pub fn statement(&self) -> crate::physical_planner::Statement {
        self.statement
    }

    /// Tests evaluated once by the write command, before opening its source.
    pub fn startup(&self) -> &[query::Expr] {
        &self.startup
    }

    /// Estimated cost for the prepared statement cache, when sampled.
    pub fn scan_cost(&self) -> Option<f64> {
        self.scan_cost
    }

    /// Consume the plan once, accounting for references removed during planning.
    pub fn into_parts(self) -> (LogicalOperator<'sql>, Vec<ScanBinding<'sql>>, Bindings) {
        (self.root, self.discarded,self.bindings)
    }
}

/// An unlocked logical scan without TABLESAMPLE or index hints.
/// Rules requiring a particular snapshot, partition set or ONLY check those separately.
pub fn logical_scan<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
) -> Option<(query::RelationIndex, &'a query::RelationRef<'sql>)> {
    match node {
        LogicalOperator::Scan {
            table,
            relation,
            lock: None, ..
        } if table.sampling.is_none() && table.index_hints.is_none() => Some((*relation, table)),
        _ => None,
    }
}

pub fn scan_at(node: &LogicalOperator<'_>, index: usize) -> bool {
    logical_scan(node).is_some_and(|(relation, _)| relation.0 == index)
}

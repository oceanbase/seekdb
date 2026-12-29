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

//! Construct, rewrite and cost logical plans over bound SQL expressions.

mod evaluation;
pub mod logical_optimizer;
pub mod logical_plan;
mod path;
pub mod physical_planner;

pub use evaluation::ExpressionEvaluator;
pub use logical_optimizer::{Optimizer, scopes::fixed_exists};
pub use logical_plan::{
    JoinScope, LogicalOperator, LogicalPlan, RecursiveAnchor, RowLimit, RowProbe, ScalarProbe,
    ScanBinding, SetBranchExecution, SourceIdentity, SubqueryTest, Unsupported, WorkTable,
    key_output,
};
pub use physical_planner::{Statistics, scan::access};

/// The consumer determines which statement-level transformations are legal.
/// Initialization plans inherit neither a write guard nor a statement gate.
#[derive(Clone, Copy)]
pub enum Purpose<'a> {
    Read {
        parameters: Option<logical_optimizer::Parameters<'a>>,
        allow_worker: bool,
    },
    WriteSource {
        guard: bool,
    },
    Init,
}

/// Apply logical rules without binding physical input slots.
pub fn optimize<'sql, C: Statistics>(
    mut plan: LogicalPlan<'sql>,
    catalog: &mut C,
    optimizer: &Optimizer,
    purpose: Purpose<'_>,
) -> Result<LogicalPlan<'sql,C::Bindings>, C::Error> {
    rewrite(&mut plan, catalog, optimizer, purpose)?;
    select(&mut plan, catalog, purpose, None)?;
    plan.bind(catalog,false)
}

/// Jointly plan one materialized read and its IN consumer. A singleton
/// INSERT RETURNING has a write plan with no independent producer scan.
pub fn optimize_membership<'p,'c,P:Statistics<Error=C::Error>,C:Statistics>(
    mut producer:Option<(LogicalPlan<'p>,&mut P,Purpose<'_>)>,
    consumer:(LogicalPlan<'c>,&mut C,Purpose<'_>),
    optimizer:&Optimizer,
)->Result<(Option<LogicalPlan<'p,P::Bindings>>,LogicalPlan<'c,C::Bindings>),C::Error>{
    if let Some((plan,catalog,purpose))=producer.as_mut(){
        rewrite(plan,*catalog,optimizer,*purpose)?;
    }
    let (mut main,catalog,purpose)=consumer;
    rewrite(&mut main,catalog,optimizer,purpose)?;
    let source=producer.as_mut().map(|(plan,inputs,_)|(&*plan,&mut **inputs));
    let (read,member)=physical_planner::cte::choose(source,&main,catalog)?;
    let first=if let Some((mut plan,inputs,context))=producer{
        select(&mut plan,inputs,context,read)?;
        Some(plan.bind(inputs,false)?)
    }else{None};
    select(&mut main,catalog,purpose,member)?;
    Ok((first,main.bind(catalog,false)?))
}

fn rewrite<C: Statistics>(
    plan: &mut LogicalPlan<'_>,
    catalog: &mut C,
    optimizer: &Optimizer,
    purpose: Purpose<'_>,
) -> Result<(), C::Error> {
    optimizer.rewrite(plan, catalog, purpose)?;
    if let Some(retained) = &mut plan.retained {
        for (_, init) in &mut retained.definitions {
            optimizer.rewrite(init, catalog, Purpose::Init)?;
            select(init, catalog, Purpose::Init, None)?;
        }
    }
    Ok(())
}

fn select<C: Statistics>(
    plan: &mut LogicalPlan<'_>,
    catalog: &mut C,
    purpose: Purpose<'_>,
    linked: Option<physical_planner::search::Alternatives>,
) -> Result<(), C::Error> {
    plan.root
        .walk(logical_optimizer::Traversal::BottomUp, &mut |node| {
            physical_planner::set::select(catalog, node)?;
            physical_planner::join::reorder(catalog, node)
        })?;
    let sample = matches!(
        purpose,
        Purpose::Read {
            parameters: Some(_),
            ..
        }
    );
    let partition_delete = plan.action == Some(logical_plan::SourceAction::Delete);
    let allow_worker = plan.retained.is_none()
        && matches!(
            purpose,
            Purpose::Read {
                allow_worker: true,
                ..
            }
        );
    let (cost, statement) = physical_planner::search::select(
        catalog,
        &mut plan.root,
        linked,
        sample,
        partition_delete,
        plan.empty,
        allow_worker,
    )?;
    plan.scan_cost = cost.or(plan.scan_cost);
    plan.statement = statement;
    Ok(())
}

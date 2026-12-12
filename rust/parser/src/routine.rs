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

use crate::node::{Kind, Node};

pub struct IntegerFunction<'a> {
    pub name: &'a [u8],
    pub parameter: Option<&'a [u8]>,
    pub body: Option<&'a Node>,
    pub returns_set: bool,
}

impl IntegerFunction<'_> {
    pub fn instantiate(&self, arguments: &[Node]) -> Option<Node> {
        let mut result = self.body?.copy_subtree();
        if arguments.len() != usize::from(self.parameter.is_some()) { return None; }
        let mut stack = vec![&mut result];
        while let Some(term) = stack.pop() {
            if term.kind == Kind::Column {
                let [column] = term.column_path()? else { return None };
                if self.parameter? != column.as_text() { return None; }
                *term = arguments.first()?.copy_subtree();
            } else {
                stack.extend(term.children.iter_mut());
            }
        }
        Some(result)
    }
}

pub fn integer_function(node: &Node) -> Option<IntegerFunction<'_>> {
    match node.kind {
        Kind::SqlIntegerFunction => Some(IntegerFunction {
            name: node.children[0].as_text(),
            parameter: (node.children[1].kind != Kind::Missing).then(||node.children[1].as_text()),
            body: Some(&node.children[2]),
            returns_set: node.value != 0,
        }),
        Kind::DropIntegerFunction => Some(IntegerFunction {
            name: node.children[0].as_text(), parameter: (node.value != 0).then_some(b""),
            body: None, returns_set: false,
        }),
        _ => None,
    }
}

pub fn trigger_execute(node: &Node) -> Option<&[u8]> {
    if node.kind != Kind::TriggerExecute { return None; }
    Some(node.children.get(1)?.as_text())
}

pub fn record_steps(node:&Node) -> Option<impl Iterator<Item=(crate::NodeKind, &[Node], &Node)>> {
    (node.kind == Kind::RecordBlock).then(||node.children.iter().map(|step|
        (step.kind,step.children.as_slice(),step)))
}

pub fn do_expressions(node: &Node) -> &[Node] {
    &node.children
}

pub fn block_declarations(node: &Node) -> &[Node] {
    &node.children[0].children
}

pub fn block_statements(node: &Node) -> &[Node] {
    match node.kind {
        Kind::PlBlock => &node.children[1].children,
        Kind::PlStatements
        | Kind::PlDeclarations
        | Kind::PackageStatements
        | Kind::PackageBodyStatements => &node.children,
        _ => unreachable!("statement sequence"),
    }
}

pub fn labeled_body(node: &Node) -> &Node {
    &node.children[1]
}

pub fn block_label(node: &Node) -> &Node {
    &node.children[0]
}

pub fn block_has_end_label(node: &Node) -> bool {
    node.children[2].kind != Kind::Missing
}

pub fn block_end_label(node: &Node) -> &Node {
    &node.children[2]
}

pub fn declaration_names(node: &Node) -> &[Node] {
    &node.children[0].children
}

pub fn declaration_type(node: &Node) -> &Node {
    &node.children[1]
}

pub fn declaration_has_default(node: &Node) -> bool {
    node.children[2].kind != Kind::Missing
}

pub fn declaration_default(node: &Node) -> &Node {
    &node.children[2].children[0]
}

pub fn control_condition(node: &Node) -> &Node {
    match node.kind {
        Kind::PlRepeat => &node.children[1],
        Kind::PlIf | Kind::PlCase | Kind::PlWhen | Kind::PlWhile => &node.children[0],
        _ => unreachable!("conditional statement"),
    }
}

pub fn control_body(node: &Node) -> &Node {
    match node.kind {
        Kind::PlLoop | Kind::PlRepeat | Kind::PlElse => &node.children[0],
        Kind::PlIf | Kind::PlWhen | Kind::PlWhile => &node.children[1],
        _ => unreachable!("control body"),
    }
}

pub fn control_has_alternative(node: &Node) -> bool {
    node.children[2].kind != Kind::Missing
}

pub fn control_alternative(node: &Node) -> &Node {
    &node.children[2].children[0]
}

pub fn case_branches(node: &Node) -> &[Node] {
    &node.children[1].children
}

pub fn return_expression(node: &Node) -> &Node {
    &node.children[0]
}

pub fn loop_target(node: &Node) -> &Node {
    &node.children[0]
}

pub fn cursor_name(node: &Node) -> &Node {
    &node.children[0]
}

pub fn cursor_query(node: &Node) -> &Node {
    &node.children[3]
}

pub(crate) fn cursor_fetch_target(mut value: Node) -> Node {
    while value.kind == Kind::Parenthesized {
        value = value.children.pop().unwrap();
    }
    value
}

pub fn cursor_fetch_targets(node: &Node) -> &[Node] {
    &node.children[1].children[0].children
}

pub fn handler_conditions(node: &Node) -> &[Node] {
    &node.children[0].children
}

pub fn handler_body(node: &Node) -> &Node {
    &node.children[1]
}

pub fn handler_continues(node: &Node) -> bool {
    node.value == 1
}

pub fn condition_name(node: &Node) -> &Node {
    &node.children[0]
}

pub fn condition_declaration_value(node: &Node) -> &Node {
    &node.children[1]
}

pub fn condition_is_sqlstate(node: &Node) -> bool {
    match node.kind {
        Kind::SqlState => true,
        Kind::PlCondition => node.children[0].kind == Kind::SqlState,
        _ => false,
    }
}

pub fn condition_sqlstate(node: &Node) -> &[u8] {
    let state = if node.kind == Kind::PlCondition {
        &node.children[0]
    } else {
        node
    };
    state.children[0].text.as_bytes()
}

pub fn condition_error_code(node: &Node) -> u64 {
    node.children[0].value
}

pub fn signal_has_condition(node: &Node) -> bool {
    node.children[0].kind != Kind::Missing
}

pub fn signal_condition(node: &Node) -> &Node {
    &node.children[0]
}

pub fn signal_items(node: &Node) -> &[Node] {
    &node.children[1].children
}

pub fn signal_item_name(node: &Node) -> &str {
    match node.value {
        0 => "CLASS_ORIGIN",
        1 => "SUBCLASS_ORIGIN",
        2 => "CONSTRAINT_CATALOG",
        3 => "CONSTRAINT_SCHEMA",
        4 => "CONSTRAINT_NAME",
        5 => "CATALOG_NAME",
        6 => "SCHEMA_NAME",
        7 => "TABLE_NAME",
        8 => "COLUMN_NAME",
        9 => "CURSOR_NAME",
        10 => "MESSAGE_TEXT",
        11 => "MYSQL_ERRNO",
        _ => unreachable!("signal item"),
    }
}

pub fn signal_item_expression(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn routine_call_names(node: &Node) -> &[Node] {
    let names = &node.children[0].children;
    &names[names
        .iter()
        .position(|part| part.kind != Kind::Missing)
        .unwrap()..]
}

pub fn routine_call_arguments(node: &Node) -> &[Node] {
    &node.children[1].children
}

pub fn routine_calls(root: &Node) -> Vec<&Node> {
    let mut calls = Vec::new();
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind == Kind::PlCall {
            calls.push(node);
        } else {
            pending.extend(&node.children);
        }
    }
    calls
}

pub(crate) fn contains_sensitive_routine_call(root: &Node) -> bool {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind == Kind::PlCall {
            let name = routine_call_names(node).last().unwrap().as_text();
            if name.eq_ignore_ascii_case(b"create_ai_model_endpoint")
                || name.eq_ignore_ascii_case(b"alter_ai_model_endpoint")
            {
                return true;
            }
        } else {
            pending.extend(&node.children);
        }
    }
    false
}

pub fn routine_sql_statement(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn routine_characteristics(node: &Node) -> &[Node] {
    let index = match node.kind {
        Kind::CreateProcedure => 3,
        Kind::CreateFunction => 4,
        Kind::AlterProcedure | Kind::AlterFunction | Kind::Package => 1,
        _ => unreachable!("routine characteristics"),
    };
    &node.children[index].children
}

pub(crate) fn routine_invoker_rights(node: &Node) -> bool {
    node.value != 0
}

pub(crate) fn routine_data_access(node: &Node) -> crate::ast::RoutineDataAccess {
    use crate::ast::RoutineDataAccess;
    match node.value {
        0 => RoutineDataAccess::ContainsSql,
        1 => RoutineDataAccess::NoSql,
        2 => RoutineDataAccess::ReadsSqlData,
        3 => RoutineDataAccess::ModifiesSqlData,
        _ => unreachable!("routine data access"),
    }
}

pub(crate) fn routine_name(node: &Node) -> &Node {
    match node.kind {
        Kind::CreateProcedure | Kind::CreateFunction => &node.children[1],
        Kind::AlterProcedure | Kind::AlterFunction | Kind::DropProcedure | Kind::DropFunction => {
            &node.children[0]
        }
        _ => unreachable!("routine command"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandaloneRoutineKind {
    Procedure,
    Function,
}

pub struct RoutineDefinitionSyntax<'a> {
    pub parameter_list: &'a Node,
    pub has_parameters: bool,
    pub body: &'a Node,
    pub kind: StandaloneRoutineKind,
    pub name: &'a Node,
    pub definer: Option<crate::AccountIdentity<'a>>,
    pub returns: Option<&'a Node>,
    pub if_not_exists: bool,
}

impl Node {
    pub fn create_routine(&self) -> Option<RoutineDefinitionSyntax<'_>> {
        let kind = match self.kind {
            Kind::CreateProcedure => StandaloneRoutineKind::Procedure,
            Kind::CreateFunction => StandaloneRoutineKind::Function,
            _ => return None,
        };
        Some(RoutineDefinitionSyntax {
            parameter_list: &self.children[2],
            has_parameters: !self.children[2].children.is_empty(),
            body: self.children.last()?,
            kind,
            name: routine_name(self),
            definer: routine_has_definer(self).then(|| crate::access::account_identity(routine_definer(self))),
            returns: (kind == StandaloneRoutineKind::Function).then(|| routine_return_type(self)),
            if_not_exists: routine_if_not_exists(self),
        })
    }
}

pub enum RoutineCharacteristic<'a> {
    SecurityInvoker(bool),
    Comment(&'a [u8]),
    DataAccess(crate::RoutineDataAccess),
}

pub enum RoutineMutationAction<'a> {
    Drop { if_exists: bool },
    Alter { characteristics: &'a [Node] },
}

impl RoutineMutationAction<'_> {
    pub fn characteristics(&self) -> impl Iterator<Item = RoutineCharacteristic<'_>> {
        let clauses = match self {
            Self::Alter { characteristics } => *characteristics,
            Self::Drop { .. } => &[],
        };
        clauses.iter().filter_map(|clause| match clause.kind {
            Kind::InvokeRights => Some(RoutineCharacteristic::SecurityInvoker(routine_invoker_rights(clause))),
            Kind::ColumnComment => Some(RoutineCharacteristic::Comment(clause.as_text())),
            Kind::DataAccess => Some(RoutineCharacteristic::DataAccess(routine_data_access(clause))),
            _ => None,
        })
    }
}

pub struct RoutineMutationSyntax<'a> {
    pub name: &'a Node,
    pub kind: StandaloneRoutineKind,
    pub action: RoutineMutationAction<'a>,
}

impl Node {
    pub fn routine_mutation(&self) -> Option<RoutineMutationSyntax<'_>> {
        let kind = match self.kind {
            Kind::DropProcedure | Kind::AlterProcedure => StandaloneRoutineKind::Procedure,
            Kind::DropFunction | Kind::AlterFunction => StandaloneRoutineKind::Function,
            _ => return None,
        };
        let action = match self.kind {
            Kind::DropProcedure | Kind::DropFunction => RoutineMutationAction::Drop {
                if_exists: routine_if_exists(self),
            },
            _ => RoutineMutationAction::Alter {
                characteristics: routine_characteristics(self),
            },
        };
        Some(RoutineMutationSyntax { name: routine_name(self), kind, action })
    }
}

fn routine_has_definer(node: &Node) -> bool {
    node.children[0].kind != Kind::Missing
}

fn routine_definer(node: &Node) -> &Node {
    &node.children[0]
}

#[derive(Clone, Copy)]
struct VisibleQueryScope {
    index: usize,
    qualifier_count: usize,
}

struct QueryScope<'a> {
    qualifiers: Vec<&'a Node>,
    enclosing: Option<VisibleQueryScope>,
}

fn has_sql_qualifier(scopes: &[QueryScope<'_>], mut visible: Option<VisibleQueryScope>, qualifier: &[u8]) -> bool {
    while let Some(scope) = visible {
        let query = &scopes[scope.index];
        if query.qualifiers[..scope.qualifier_count].iter().any(|name| name.as_text().eq_ignore_ascii_case(qualifier)) {
            return true;
        }
        visible = query.enclosing;
    }
    false
}

/// Find uses that need access to a procedural record beyond forwarding it whole.
pub fn routine_needs_record_access(root: &Node, identifier: &[u8]) -> bool {
    use crate::ast::InsertSource;
    use crate::query::{
        cte_query, insert_on_duplicate, insert_query, insert_source, insert_target, name_parts,
        query_qualifier_names, relation_name, table_alias, table_has_alias, table_lateral, table_source,
    };
    let mut scopes = Vec::new();
    let mut pending = vec![(root, None)];
    while let Some((node, enclosing)) = pending.pop() {
        let qualifiers = match node.kind {
            Kind::Select | Kind::Update | Kind::Delete => Some(query_qualifier_names(node)),
            Kind::Insert if !insert_on_duplicate(node).is_empty() => {
                let mut names = vec![relation_name(table_source(insert_target(node)))];
                if matches!(insert_source(node), InsertSource::Query | InsertSource::AliasedRows) {
                    names.extend(query_qualifier_names(insert_query(node)));
                }
                Some(names)
            }
            _ => None,
        };
        let scope = qualifiers.map(|qualifiers| {
            let index = scopes.len();
            let qualifier_count = qualifiers.len();
            scopes.push(QueryScope { qualifiers, enclosing });
            VisibleQueryScope { index, qualifier_count }
        }).or(enclosing);
        if node.kind == Kind::Insert {
            // Only the duplicate-key assignments see both the target and the source.
            pending.extend(node.children.iter().map(|child| {
                let child_scope = if child.kind == Kind::DuplicateKeyAssignments { scope } else { enclosing };
                (child, child_scope)
            }));
            continue;
        }
        if node.kind == Kind::CommonTable {
            let enclosing = scope.and_then(|visible| scopes[visible.index].enclosing);
            pending.push((cte_query(node), enclosing));
            continue;
        }
        if node.kind == Kind::Table && table_source(node).kind == Kind::Select {
            // Ordinary derived tables see enclosing query blocks. LATERAL also sees
            // sources to the left of the derived table in its own query block.
            let enclosing = scope.and_then(|visible| scopes[visible.index].enclosing);
            let lateral = scope.filter(|_| table_lateral(node) && table_has_alias(node)).and_then(|visible| {
                scopes[visible.index].qualifiers[..visible.qualifier_count].iter()
                    .position(|name| std::ptr::eq(*name, table_alias(node)))
                    .map(|qualifier_count| VisibleQueryScope { qualifier_count, ..visible })
            });
            pending.push((table_source(node), lateral.or(enclosing)));
            pending.extend(node.children[1..].iter().map(|child| (child, scope)));
            continue;
        }
        if matches!(node.kind, Kind::InsertTarget | Kind::InsertColumns)
            || (scope.is_some() && node.kind == Kind::Relation)
        {
            continue;
        }
        if node.kind == Kind::Column
            && matches!(name_parts(node), [qualifier, _] if has_sql_qualifier(&scopes, scope, qualifier.as_text()))
        {
            // SQL owns names qualified by a visible source.
            continue;
        }
        if node.kind == Kind::PlCall {
            pending.extend(routine_call_names(node).iter().map(|name| (name, scope)));
            for argument in routine_call_arguments(node) {
                let value = if argument.kind == Kind::PlNamedArgument {
                    crate::expression::named_argument_value(argument)
                } else {
                    argument
                }.unparenthesized();
                if matches!(value.kind, Kind::Ident | Kind::Column)
                    && matches!(name_parts(value), [name] if name.as_text().eq_ignore_ascii_case(identifier))
                {
                    continue;
                }
                pending.push((value, scope));
            }
            continue;
        }
        if node.kind == Kind::Ident && node.as_text().eq_ignore_ascii_case(identifier)
            && !scope.is_some_and(|visible| {
                scopes[visible.index].qualifiers[..visible.qualifier_count].iter().any(|name| std::ptr::eq(*name, node))
            })
        {
            return true;
        }
        pending.extend(node.children.iter().map(|child| (child, scope)));
    }
    false
}

pub(crate) fn routine_return_type(node: &Node) -> &Node {
    &node.children[3]
}

fn routine_if_not_exists(node: &Node) -> bool {
    node.value != 0
}

fn routine_if_exists(node: &Node) -> bool {
    node.value != 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackagePart {
    Specification,
    Body,
}

pub enum PackageAction<'a> {
    Create {
        replace: bool,
        end_name: Option<&'a [u8]>,
        invoker_rights: bool,
    },
    Drop,
}

pub struct PackageCommandSyntax<'a> {
    pub name: &'a Node,
    pub part: PackagePart,
    pub action: PackageAction<'a>,
}

impl Node {
    pub fn package_command(&self) -> Option<PackageCommandSyntax<'_>> {
        match self.kind {
            Kind::CreatePackage | Kind::CreatePackageBody => {
                let definition = package_definition(self);
                let body = self.kind == Kind::CreatePackageBody;
                Some(PackageCommandSyntax {
                    name: package_name(definition),
                    part: if body { PackagePart::Body } else { PackagePart::Specification },
                    action: PackageAction::Create {
                        replace: package_replace(self),
                        end_name: package_has_end_name(definition).then(|| package_end_name(definition).as_text()),
                        invoker_rights: !body
                            && routine_characteristics(definition)
                                .first()
                                .is_some_and(routine_invoker_rights),
                    },
                })
            }
            Kind::DropPackage => Some(PackageCommandSyntax {
                name: package_name(self),
                part: if package_drop_body(self) { PackagePart::Body } else { PackagePart::Specification },
                action: PackageAction::Drop,
            }),
            _ => None,
        }
    }
}

pub(crate) fn package_definition(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn package_name(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn package_has_end_name(node: &Node) -> bool {
    node.children[3].kind != Kind::Missing
}

pub(crate) fn package_end_name(node: &Node) -> &Node {
    &node.children[3]
}

pub(crate) fn package_drop_body(node: &Node) -> bool {
    node.value != 0
}

pub(crate) fn package_replace(node: &Node) -> bool {
    node.value != 0
}

#[derive(Clone, Copy)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

pub struct TriggerOrderSyntax<'a> {
    pub follows: bool,
    pub reference: &'a Node,
}

pub struct CreateTriggerSyntax<'a> {
    pub name: &'a Node,
    pub table: &'a Node,
    pub definition: &'a Node,
    pub body: &'a Node,
    pub definer: Option<crate::AccountIdentity<'a>>,
    pub order: Option<TriggerOrderSyntax<'a>>,
    pub after: bool,
    pub event: TriggerEvent,
    pub if_not_exists: bool,
}

pub enum TriggerSyntax<'a> {
    Create(CreateTriggerSyntax<'a>),
    Drop { name: &'a Node, if_exists: bool },
}

impl Node {
    /// Table identifier and executable body in a catalog's stored TRIGGER source.
    pub fn stored_trigger_spans(&self) -> Option<(crate::Span, crate::Span)> {
        if self.kind != Kind::TriggerSource {
            return None;
        }
        let definition = trigger_definition(self);
        let table = crate::name_parts(trigger_table(definition)).last()?;
        Some((table.span(), trigger_body(definition).span()))
    }

    pub fn trigger_command(&self) -> Option<TriggerSyntax<'_>> {
        match self.kind {
            Kind::CreateTrigger => {
                let source = trigger_source(self);
                let definition = trigger_definition(source);
                let event = match trigger_event(definition) {
                    Kind::Insert => TriggerEvent::Insert,
                    Kind::Update => TriggerEvent::Update,
                    Kind::Delete => TriggerEvent::Delete,
                    _ => unreachable!("validated trigger event"),
                };
                Some(TriggerSyntax::Create(CreateTriggerSyntax {
                    name: trigger_name(source),
                    table: trigger_table(definition),
                    definition,
                    body: trigger_body(definition),
                    definer: trigger_has_definer(self)
                        .then(|| crate::access::account_identity(trigger_definer(self))),
                    order: trigger_has_order(definition).then(|| TriggerOrderSyntax {
                        follows: trigger_order_follows(definition),
                        reference: trigger_order_name(definition),
                    }),
                    after: trigger_after(definition),
                    event,
                    if_not_exists: trigger_if_not_exists(source),
                }))
            }
            Kind::DropTrigger => Some(TriggerSyntax::Drop {
                name: trigger_name(self),
                if_exists: trigger_if_exists(self),
            }),
            _ => None,
        }
    }
}

pub(crate) fn trigger_source(node: &Node) -> &Node {
    &node.children[1]
}

pub(crate) fn trigger_has_definer(node: &Node) -> bool {
    node.children[0].kind != Kind::Missing
}

pub(crate) fn trigger_definer(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn trigger_name(node: &Node) -> &Node {
    &node.children[0]
}

pub(crate) fn trigger_definition(node: &Node) -> &Node {
    &node.children[1]
}

pub(crate) fn trigger_table(node: &Node) -> &Node {
    &node.children[1]
}

pub(crate) fn trigger_body(node: &Node) -> &Node {
    &node.children[3]
}

pub(crate) fn trigger_after(node: &Node) -> bool {
    node.value != 0
}

pub(crate) fn trigger_event(node: &Node) -> crate::ast::NodeKind {
    node.children[0].kind
}

pub(crate) fn trigger_has_order(node: &Node) -> bool {
    node.children[2].kind != Kind::Missing
}

pub(crate) fn trigger_order_name(node: &Node) -> &Node {
    &node.children[2].children[0]
}

pub(crate) fn trigger_order_follows(node: &Node) -> bool {
    node.children[2].value == 1
}

pub(crate) fn trigger_if_not_exists(node: &Node) -> bool {
    node.value != 0
}

pub(crate) fn trigger_if_exists(node: &Node) -> bool {
    node.value != 0
}

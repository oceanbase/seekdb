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

use crate::{Instruction, Program, Slot};
use sql_decimal::{Decimal, DecimalType, DeclarationError};
use sql_parser::{
    embedded_sql_symbols,
    expression::{parenthesized_expression, type_syntax},
    query::{
        assignment_target, assignment_value, name_is_wildcard, name_parts, query_into_variables,
    },
    rewrite_routine_select,
    routine::{
        block_declarations, block_statements, control_alternative, control_body, control_condition,
        control_has_alternative, declaration_default, declaration_has_default, declaration_names,
        declaration_type, return_expression, routine_body, routine_sql_statement,
    },
    setting_assignments, BinaryOperator, LiteralKind, Node, NodeKind, SqlSymbolBinding, TypeName,
    UnaryOperator,
};
use sql_scalar::{
    BinaryOp, Comparison, Node as Expr, NodeId, OverflowPolicy, Program as Expressions, Value,
};
use std::{collections::HashMap, sync::Arc};

pub struct Parameter<'a> {
    pub name: &'a [u8],
    pub ty: DecimalType,
    pub output: bool,
}

#[derive(Debug)]
pub enum CompileError {
    Declaration {
        name: Vec<u8>,
        precision: u64,
        scale: u64,
        error: DeclarationError,
    },
    DuplicateVariable(Vec<u8>),
    UnknownTarget(Vec<u8>),
    UnknownSource(Vec<u8>),
    ReturnOutsideFunction,
    UnsupportedSql,
    InvalidProgram,
}

pub struct CompiledBody {
    pub program: Program,
    pub outputs: Vec<Slot>,
    pub has_return: bool,
    pub queries: Vec<BoundQuery>,
}

pub struct BoundQuery {
    pub sql: Vec<u8>,
    pub inputs: Vec<DecimalType>,
    pub outputs: Vec<DecimalType>,
}

enum Input<'a> {
    Variable(&'a [u8]),
    Literal(Value),
}

enum Predicate<'a> {
    Truth(Input<'a>),
    Compare(Comparison, Input<'a>, Input<'a>),
}

struct Declaration<'a> {
    names: Vec<&'a [u8]>,
    precision: u64,
    scale: u64,
    default: Option<Input<'a>>,
}

enum Statement<'a> {
    Block(Block<'a>),
    Set(Vec<(&'a [u8], Input<'a>)>),
    Return(Input<'a>),
    Query {
        statement: &'a Node,
        targets: Vec<&'a [u8]>,
    },
    If {
        condition: Predicate<'a>,
        body: Vec<Statement<'a>>,
        alternative: Vec<Statement<'a>>,
    },
    While {
        condition: Predicate<'a>,
        body: Vec<Statement<'a>>,
    },
}

struct Block<'a> {
    declarations: Vec<Declaration<'a>>,
    statements: Vec<Statement<'a>>,
}

// Classify the entire body before binding it. A caller can still select the
// existing compiler when any statement is outside this compiler's coverage.
impl<'a> Block<'a> {
    fn decode(node: &'a Node, depth: usize) -> Option<Self> {
        if node.kind() != NodeKind::PlBlock || depth >= 64 {
            return None;
        }
        let declarations = block_declarations(node)
            .iter()
            .map(Declaration::decode)
            .collect::<Option<_>>()?;
        let statements = Statement::decode_list(node, depth + 1)?;
        Some(Self {
            declarations,
            statements,
        })
    }
}

impl<'a> Statement<'a> {
    fn decode_list(node: &'a Node, depth: usize) -> Option<Vec<Self>> {
        if depth >= 64 {
            return None;
        }
        block_statements(node)
            .iter()
            .map(|statement| Self::decode(statement, depth))
            .collect()
    }

    fn decode(statement: &'a Node, depth: usize) -> Option<Self> {
        match statement.kind() {
            NodeKind::PlBlock => Some(Self::Block(Block::decode(statement, depth)?)),
            NodeKind::PlReturn => Some(Self::Return(Input::decode(return_expression(statement))?)),
            NodeKind::PlSql => {
                let query = routine_sql_statement(statement);
                if query.kind() != NodeKind::Select {
                    return None;
                }
                let targets = query_into_variables(query);
                if targets.is_empty() {
                    return None;
                }
                Some(Self::Query {
                    statement,
                    targets: targets.iter().map(identifier).collect::<Option<_>>()?,
                })
            }
            NodeKind::VariableSet => {
                let assignments = setting_assignments(statement)
                    .iter()
                    .map(|assignment| {
                        Some((
                            identifier(assignment_target(assignment))?,
                            Input::decode(assignment_value(assignment))?,
                        ))
                    })
                    .collect::<Option<_>>()?;
                Some(Self::Set(assignments))
            }
            NodeKind::PlIf => {
                let alternative = if control_has_alternative(statement) {
                    Self::decode_list(control_alternative(statement), depth + 1)?
                } else {
                    Vec::new()
                };
                Some(Self::If {
                    condition: Predicate::decode(control_condition(statement))?,
                    body: Self::decode_list(control_body(statement), depth + 1)?,
                    alternative,
                })
            }
            NodeKind::PlWhile => Some(Self::While {
                condition: Predicate::decode(control_condition(statement))?,
                body: Self::decode_list(control_body(statement), depth + 1)?,
            }),
            _ => None,
        }
    }
}

impl<'a> Declaration<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        if node.kind() != NodeKind::PlDeclaration
            || declaration_type(node).kind() != NodeKind::DataType
        {
            return None;
        }
        let ty = type_syntax(declaration_type(node));
        if ty.name != TypeName::Decimal || ty.is_unsigned || ty.zerofill {
            return None;
        }
        let names = declaration_names(node)
            .iter()
            .map(identifier)
            .collect::<Option<_>>()?;
        let default = if declaration_has_default(node) {
            Some(Input::decode(declaration_default(node))?)
        } else {
            None
        };
        Some(Self {
            names,
            precision: ty.precision,
            scale: ty.scale,
            default,
        })
    }
}

fn identifier(node: &Node) -> Option<&[u8]> {
    if !matches!(node.kind(), NodeKind::Ident | NodeKind::Column) || name_is_wildcard(node) {
        return None;
    }
    let [name] = name_parts(node) else {
        return None;
    };
    let name = name.as_text();
    // Longer PL identifiers belong to the existing identifier diagnostic path.
    (!name.is_empty() && name.len() <= 64 && name.is_ascii()).then_some(name)
}

fn strip_parentheses(mut node: &Node) -> &Node {
    while node.kind() == NodeKind::Parenthesized {
        node = parenthesized_expression(node);
    }
    node
}

impl<'a> Input<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        let node = strip_parentheses(node);
        if let Some(name) = identifier(node) {
            return Some(Self::Variable(name));
        }
        let (node, sign) = match node.as_unary() {
            Some(unary) if unary.operator() == UnaryOperator::Minus => (unary.operand(), "-"),
            Some(unary) if unary.operator() == UnaryOperator::Plus => (unary.operand(), ""),
            Some(_) => return None,
            None => (node, ""),
        };
        let literal = node.as_literal()?;
        let value = match literal.kind {
            LiteralKind::Null if sign.is_empty() => Value::Null,
            LiteralKind::Decimal => {
                let value = std::str::from_utf8(literal.text).ok()?;
                Value::Decimal(Arc::new(
                    Decimal::from_sql_text(format!("{sign}{value}").as_bytes()).ok()?,
                ))
            }
            LiteralKind::Integer | LiteralKind::Unsigned => Value::Decimal(Arc::new(
                Decimal::from_sql_text(format!("{sign}{}", literal.integer).as_bytes()).ok()?,
            )),
            _ => return None,
        };
        Some(Self::Literal(value))
    }
}

impl<'a> Predicate<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        let node = strip_parentheses(node);
        let Some(binary) = node.as_binary() else {
            return Input::decode(node).map(Self::Truth);
        };
        let comparison = match binary.operator() {
            BinaryOperator::Equal => Comparison::Eq,
            BinaryOperator::NotEqual => Comparison::Ne,
            BinaryOperator::Less => Comparison::Lt,
            BinaryOperator::LessEqual => Comparison::Le,
            BinaryOperator::Greater => Comparison::Gt,
            BinaryOperator::GreaterEqual => Comparison::Ge,
            BinaryOperator::NullSafeEqual => Comparison::NullSafeEq,
            _ => return None,
        };
        Some(Self::Compare(
            comparison,
            Input::decode(binary.left())?,
            Input::decode(binary.right())?,
        ))
    }
}

#[derive(Clone, Copy)]
struct Binding {
    slot: Slot,
    ty: DecimalType,
}

struct Binder<'a> {
    scopes: Vec<HashMap<Vec<u8>, Binding>>,
    slots: usize,
    instructions: Vec<Instruction>,
    expressions: Vec<Expr>,
    overflow: OverflowPolicy,
    return_type: Option<DecimalType>,
    source: &'a [u8],
    queries: Vec<BoundQuery>,
}

impl Binder<'_> {
    fn declare(&mut self, name: &[u8], ty: DecimalType) -> Result<Binding, CompileError> {
        let scope = self.scopes.last_mut().ok_or(CompileError::InvalidProgram)?;
        let key = name.to_ascii_lowercase();
        if scope.contains_key(&key) {
            return Err(CompileError::DuplicateVariable(name.to_vec()));
        }
        let binding = Binding {
            slot: self.slots,
            ty,
        };
        scope.insert(key, binding);
        self.slots += 1;
        Ok(binding)
    }

    fn lookup(&self, name: &[u8]) -> Option<Binding> {
        let key = name.to_ascii_lowercase();
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(&key))
            .copied()
    }

    fn emit_expression(&mut self, expression: Expr) -> NodeId {
        let id = self.expressions.len();
        self.expressions.push(expression);
        id
    }

    fn bind_input(&mut self, input: &Input<'_>) -> Result<NodeId, CompileError> {
        let expression = match input {
            Input::Variable(name) => Expr::Input(
                self.lookup(name)
                    .ok_or_else(|| CompileError::UnknownSource(name.to_vec()))?
                    .slot,
            ),
            Input::Literal(value) => Expr::Constant(value.clone()),
        };
        Ok(self.emit_expression(expression))
    }

    fn coerce(&mut self, target: DecimalType, input: NodeId) -> NodeId {
        self.emit_expression(Expr::AssignDecimal {
            input,
            target,
            overflow: self.overflow,
        })
    }

    fn assign(&mut self, target: Binding, input: NodeId) {
        let expression = self.coerce(target.ty, input);
        self.instructions.push(Instruction::Assign {
            slot: target.slot,
            expression,
        });
    }

    fn bind_block(&mut self, block: Block<'_>) -> Result<(), CompileError> {
        self.scopes.push(HashMap::new());
        for declaration in block.declarations {
            let ty = DecimalType::declare(declaration.precision, declaration.scale).map_err(
                |error| CompileError::Declaration {
                    name: declaration.names[0].to_vec(),
                    precision: declaration.precision,
                    scale: declaration.scale,
                    error,
                },
            )?;
            let default = declaration
                .default
                .as_ref()
                .map(|input| self.bind_input(input))
                .transpose()?
                .unwrap_or_else(|| self.emit_expression(Expr::Constant(Value::Null)));
            for name in declaration.names {
                let binding = self.declare(name, ty)?;
                self.assign(binding, default);
            }
        }
        self.bind_statements(block.statements)?;
        self.scopes.pop();
        Ok(())
    }

    fn bind_condition(&mut self, predicate: &Predicate<'_>) -> Result<NodeId, CompileError> {
        match predicate {
            Predicate::Truth(input) => self.bind_input(input),
            Predicate::Compare(operation, left, right) => {
                let left = self.bind_input(left)?;
                let right = self.bind_input(right)?;
                Ok(self.emit_expression(Expr::Binary(BinaryOp::Compare(*operation), left, right)))
            }
        }
    }

    fn bind_statements(&mut self, statements: Vec<Statement<'_>>) -> Result<(), CompileError> {
        for statement in statements {
            match statement {
                Statement::Block(block) => self.bind_block(block)?,
                Statement::Query { statement, targets } => self.bind_query(statement, &targets)?,
                Statement::Return(input) => {
                    let target = self
                        .return_type
                        .ok_or(CompileError::ReturnOutsideFunction)?;
                    let input = self.bind_input(&input)?;
                    let result = self.coerce(target, input);
                    self.instructions.push(Instruction::Return(Some(result)));
                }
                Statement::Set(assignments) => {
                    for (name, input) in assignments {
                        let target = self
                            .lookup(name)
                            .ok_or_else(|| CompileError::UnknownTarget(name.to_vec()))?;
                        let input = self.bind_input(&input)?;
                        self.assign(target, input);
                    }
                }
                Statement::If {
                    condition,
                    body,
                    alternative,
                } => {
                    let condition = self.bind_condition(&condition)?;
                    let branch = self.instructions.len();
                    self.instructions.push(Instruction::Branch {
                        condition,
                        otherwise: 0,
                    });
                    self.bind_statements(body)?;
                    let skip_alternative = self.instructions.len();
                    self.instructions.push(Instruction::Jump(0));
                    self.instructions[branch] = Instruction::Branch {
                        condition,
                        otherwise: self.instructions.len(),
                    };
                    self.bind_statements(alternative)?;
                    self.instructions[skip_alternative] =
                        Instruction::Jump(self.instructions.len());
                }
                Statement::While { condition, body } => {
                    let condition = self.bind_condition(&condition)?;
                    let branch = self.instructions.len();
                    self.instructions.push(Instruction::Branch {
                        condition,
                        otherwise: 0,
                    });
                    self.bind_statements(body)?;
                    self.instructions.push(Instruction::Jump(branch));
                    self.instructions[branch] = Instruction::Branch {
                        condition,
                        otherwise: self.instructions.len(),
                    };
                }
            }
        }
        Ok(())
    }

    fn bind_query(&mut self, statement: &Node, targets: &[&[u8]]) -> Result<(), CompileError> {
        let span = statement.span();
        if self.source.get(span.start..span.end).is_none() {
            return Err(CompileError::UnsupportedSql);
        }
        let query = routine_sql_statement(statement);
        let symbols: Vec<_> = embedded_sql_symbols(query, self.source)
            .into_iter()
            .filter_map(|symbol| {
                self.lookup(&symbol.name).map(|binding| SqlSymbolBinding {
                    node: symbol.node,
                    parameter: binding.slot as i64,
                })
            })
            .collect();
        let rewritten = rewrite_routine_select(statement, self.source, &symbols)
            .ok_or(CompileError::UnsupportedSql)?;
        let mut bindings = Vec::with_capacity(rewritten.bindings.len());
        let mut inputs = Vec::with_capacity(rewritten.bindings.len());
        for reference in rewritten.bindings {
            let binding = identifier(reference.node)
                .and_then(|name| self.lookup(name))
                .ok_or(CompileError::UnsupportedSql)?;
            bindings.push(self.emit_expression(Expr::Input(binding.slot)));
            inputs.push(binding.ty);
        }
        let destinations = targets
            .iter()
            .map(|name| self.lookup(name).ok_or(CompileError::UnsupportedSql))
            .collect::<Result<Vec<_>, _>>()?;
        let command = self
            .queries
            .len()
            .try_into()
            .map_err(|_| CompileError::InvalidProgram)?;
        self.queries.push(BoundQuery {
            sql: rewritten.sql,
            inputs,
            outputs: destinations.iter().map(|binding| binding.ty).collect(),
        });
        self.instructions.push(Instruction::Sql {
            command,
            bindings: bindings.into_boxed_slice(),
            outputs: destinations.iter().map(|binding| binding.slot).collect(),
        });
        Ok(())
    }
}

/// Compile a routine whose formal parameters and result type are already registered.
/// Returns `None` for bodies outside the currently supported DECIMAL subset.
pub fn compile_routine(
    syntax: &Node,
    source: &[u8],
    parameters: &[Parameter<'_>],
    return_type: Option<DecimalType>,
    overflow: OverflowPolicy,
) -> Result<Option<CompiledBody>, CompileError> {
    let root = if matches!(
        syntax.kind(),
        NodeKind::CreateProcedure | NodeKind::CreateFunction
    ) {
        routine_body(syntax)
    } else {
        syntax
    };
    if !matches!(
        root.kind(),
        NodeKind::PlBlock | NodeKind::PlReturn | NodeKind::PlSql
    ) {
        return Ok(None);
    }
    let Some(statement) = Statement::decode(root, 0) else {
        return Ok(None);
    };
    if return_type.is_none()
        && matches!(&statement, Statement::Block(block)
        if block.declarations.is_empty() && block.statements.is_empty())
    {
        return Ok(None);
    }
    let mut binder = Binder {
        scopes: vec![HashMap::new()],
        slots: 0,
        instructions: Vec::new(),
        expressions: Vec::new(),
        overflow,
        return_type,
        source,
        queries: Vec::new(),
    };
    let mut outputs = Vec::new();
    for parameter in parameters {
        if parameter.name.is_empty() || !parameter.name.is_ascii() {
            return Ok(None);
        }
        let binding = binder.declare(parameter.name, parameter.ty)?;
        if parameter.output {
            outputs.push(binding.slot);
        }
    }
    match binder.bind_statements(vec![statement]) {
        Err(CompileError::UnsupportedSql) => return Ok(None),
        result => result?,
    }
    let has_return = binder
        .instructions
        .iter()
        .any(|instruction| matches!(instruction, Instruction::Return(_)));
    let expressions =
        Expressions::prepare(binder.expressions).map_err(|_| CompileError::InvalidProgram)?;
    let program = Program::prepare(
        binder.instructions,
        expressions,
        outputs.clone(),
        binder.slots,
    )
    .map_err(|_| CompileError::InvalidProgram)?;
    Ok(Some(CompiledBody {
        program,
        outputs,
        has_return,
        queries: binder.queries,
    }))
}

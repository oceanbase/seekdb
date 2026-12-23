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

//! Normalize declarations before choosing a physical layout. CREATE sees
//! all elements together. ADD COLUMN uses the same rules after the locked
//! target has passed its IF NOT EXISTS check.
use catalog::InlineIndex;
use catalog_types::{change::NotNullName, column_history::ColumnDefinition};
use parser::{IndexKind, IndexMethod, Node, TableIndexSource, TableIndexSyntax};

pub(crate) fn not_null(column: &[u8], node: &Node) -> error::Result<NotNullName> {
    Ok(NotNullName {
        validated: !node.not_null_not_valid(),
        column: column.to_vec(),
        no_inherit: node.not_null_no_inherit(),
        constraint: std::str::from_utf8(node.as_text())?.into(),
    })
}

pub(crate) struct ForeignKey<'a> {
    pub inline: Option<Vec<u8>>,
    pub key: parser::ForeignKeySyntax<'a>,
}

pub(crate) struct TableElements<'a> {
    pub exclusions: Vec<&'a Node>,
    pub foreign_keys: Vec<ForeignKey<'a>>,
    pub serials: Vec<usize>,
    pub generated: Vec<(&'a [u8], &'a parser::Node)>,
    pub checks: Vec<parser::CheckConstraintSyntax<'a>>,
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
    pub primary_name: Option<String>,
    pub not_null: Vec<NotNullName>,
}

pub(crate) fn resolve_column<'a>(
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    syntax: parser::ColumnDefinition<'_>,
    column: &mut ColumnDefinition,
    addition: Option<scalar::EvalContext<'a>>,
) -> error::Result<Option<row_store::RowTransform<'a>>> {
    super::resolve_column_declaration(resolver, syntax.data_type, syntax.attributes, column)?;
    super::defaults::declaration(resolver, context, column, syntax.attributes, addition)
}

pub(crate) fn key_timing(value: parser::ConstraintTiming) -> catalog::ConstraintTiming {
    match value {
        parser::ConstraintTiming::Immediate => catalog::ConstraintTiming::Immediate,
        parser::ConstraintTiming::Deferrable => catalog::ConstraintTiming::Deferrable,
        parser::ConstraintTiming::Deferred => catalog::ConstraintTiming::Deferred,
    }
}

fn check_properties(issue: Option<(usize, &'static str)>) -> error::Result<()> {
    if let Some((offset, message)) = issue {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR, message).at_offset(offset).into());
    }
    Ok(())
}

pub(crate) fn exclusion<'a>(table: &'a [u8], action: &'a Node) -> error::Result<Option<super::CreateIndex<'a>>> {
    let Some((method, name, keys, include, predicate)) = action.exclusion() else { return Ok(None) };
    if keys.iter().any(|k| k.prefix.is_some() || k.explicit_direction
        || (method == IndexMethod::Default && k.exclusion_operator != b"=")) {
        return Err(sql_error::unsupported());
    }
    check_properties(action.key_property_error())?;
    Ok(Some(super::CreateIndex {
        timing: action.key_timing(),
        only: false,
        concurrently: false,
        method,
        include, keys, name, predicate, schema: None, table, column: Vec::new(),
        unique: true, nulls_not_distinct: false, if_not_exists: false,
    }))
}

impl<'a> TableElements<'a> {
    /// Named types initially share a placeholder with composite columns.
    /// Check the effective storage type only after catalog lookup.
    pub(crate) fn validate_index_types(&self) -> error::Result<()> {
        for name in self.indexes.iter().flat_map(|index| &index.columns) {
            let column = self.columns.iter().find(|column| column.name == *name)
                .ok_or_else(crate::diagnostic::unknown_column)?;
            if !column.data_type.supports_index_key() {
                return Err(sql_error::unsupported());
            }
        }
        Ok(())
    }

    pub(crate) fn bind(table: &[u8], elements: &'a [Node]) -> error::Result<Self> {
        Self::bind_expanded(table, elements, Vec::new(), std::iter::empty())
    }

    pub(crate) fn bind_expanded(
        table: &[u8],
        elements: &'a [Node],
        inherited: Vec<ColumnDefinition>,
        sources: impl Iterator<Item = Vec<ColumnDefinition>>,
    ) -> error::Result<Self> {
        let mut declarations = Vec::new();
        let mut table_checks = Vec::new();
        let mut required = Vec::new();
        let mut foreign_keys = Vec::new();
        let mut table_keys = Vec::new();
        let mut exclusions = Vec::new();
        for node in elements {
            if let Some(column) = node.not_null_column() {
                required.push((column, node));
            } else if node.kind() == parser::NodeKind::PgExclusion {
                exclusions.push(node);
            } else if let Some(key) = node.foreign_key() {
                foreign_keys.push(ForeignKey { inline: None, key });
            } else if let Some(check) = node.check_constraint() {
                table_checks.push(check);
            } else if let Some(TableIndexSource::Explicit(index)) = node.table_index_source() {
                table_keys.push(index);
            } else {
                check_column_clauses(table, node)?;
                declarations.push(node);
            }
        }
        let mut constraints = binding::ddl::InlineConstraints::default();
        let mut columns = binding::ddl::bind_expanded_columns(declarations, &mut constraints, inherited, sources)
            .map_err(super::column_error)?;
        for (name, declaration) in required {
            let column = columns.iter_mut().find(|c| c.name == name && c.visible)
                .ok_or_else(|| catalog::Error::MissingKeyColumn(String::from_utf8_lossy(name).into_owned()))?;
            let spec = not_null(name, declaration)?;
            let previous = constraints.not_null.iter_mut().find(|n| n.column == name);
            if !column.nullable && previous.as_ref().is_some_and(|n| n.no_inherit) != spec.no_inherit {
                return Err(super::column_error(binding::ddl::ColumnError::NotNullInheritance {
                    column: name.to_vec(), inline: false,
                }));
            }
            column.nullable = false;
            if let Some(old) = previous {
                merge_not_null_name(old, spec.constraint)?;
            } else {
                constraints.not_null.push(spec);
            }
        }
        foreign_keys.extend(constraints.foreign_keys.into_iter().map(|(slot,key)| ForeignKey {
            inline: Some(columns[slot].name.clone()), key,
        }));
        constraints.checks.extend(table_checks);
        let mut primary_name = constraints.primary.map(<[u8]>::to_vec);
        let mut indexes = Vec::<InlineIndex>::new();
        if !constraints.composite_primary.is_empty() {
            let mut key = primary(
                table,
                constraints.composite_primary,
                constraints.primary_include,
                primary_name.take().as_deref(),
            );
            key.timing = key_timing(constraints.primary_timing);
            indexes.push(key);
        }
        let inline = constraints
            .unique
            .into_iter()
            .map(|(slot, name, nnd, timing)| {
                let mut key = unique(table, vec![columns[slot].name.clone()], Vec::new(), name, nnd)?;
                key.timing = key_timing(timing);
                Ok(key)
            });
        let explicit = table_keys
            .into_iter()
            .map(|index| table_index(table, index));
        for index in inline.chain(explicit) {
            let index = index?;
            let mut clustered = false;
            for key in &index.columns {
                let column = columns
                    .iter()
                    .find(|column| column.name == *key)
                    .ok_or_else(crate::diagnostic::unknown_column)?;
                clustered |= column.key_position != 0;
            }
            // Identical UNIQUE declarations collapse into one index. Prefer
            // a primary key and retain the first explicitly requested name.
            if index.unique && index.include.is_empty() && index.columns.len() == 1 && clustered && index.timing == catalog::ConstraintTiming::Immediate {
                if !index.generated {
                    primary_name.get_or_insert(index.name);
                }
                continue;
            }
            if let Some(existing) = indexes
                .iter_mut()
                .find(|other| index.unique && other.unique && index.timing == other.timing && index.nulls_not_distinct == other.nulls_not_distinct && other.include == index.include && other.columns == index.columns)
            {
                if existing.generated && !index.generated {
                    existing.name = index.name;
                    existing.generated = false;
                }
                continue;
            }
            indexes.push(index);
        }
        Ok(Self {
            exclusions,
            foreign_keys,
            serials: constraints.serials,
            generated: constraints.generated,
            checks: constraints.checks,
            columns,
            indexes,
            primary_name: primary_name
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| sql_error::unsupported())?,
            not_null: constraints.not_null,
        })
    }
}

pub(crate) fn merge_not_null_name(old: &mut NotNullName, name: String) -> error::Result<()> {
    if old.constraint.is_empty() {
        old.constraint = name;
    } else if !name.is_empty() && old.constraint != name {
        return Err(super::column_error(binding::ddl::ColumnError::NotNullNames(old.constraint.clone(), name)));
    }
    Ok(())
}

fn check_column_clauses(table: &[u8], node: &Node) -> error::Result<()> {
    use parser::NodeKind::{GeneratedColumn, IdentityColumn, ColumnDefault, SerialColumn, Nullable};
    check_properties(node.key_property_error())?;
    let Some(column) = node.as_column_definition() else { return Ok(()) };
    for attribute in column.attributes {
        if matches!(attribute.kind(), parser::NodeKind::UniqueKey | parser::NodeKind::ColumnPrimaryKey) {
            check_properties(attribute.key_property_error())?;
        }
    }
    let [name] = parser::name_parts(column.name) else { return Ok(()) };
    let mut default = None;
    let mut identity = None;
    let mut nullable = None;
    let generated = node.generation_offset();
    if let Some(offset) = generated.filter(|_| !node.generated_always()) {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
            "for a generated column, GENERATED ALWAYS must be specified").at_offset(offset).into());
    }
    let conflict = |message: &str, offset: Option<usize>| -> error::Error {
        let report = sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
            format!(r#"{message} for column "{}" of table "{}""#,
                String::from_utf8_lossy(name.as_text()), String::from_utf8_lossy(table)));
        if let Some(offset) = offset {
            return report.at_offset(offset).into();
        }
        report.into()
    };
    for attr in column.attributes {
        let offset = attr.span().start;
        match attr.kind() {
            GeneratedColumn => return Err(conflict("multiple generation clauses specified", Some(offset))),
            IdentityColumn if identity.replace(offset).is_some() =>
                return Err(conflict("multiple identity specifications", Some(offset))),
            ColumnDefault if default.replace(offset).is_some() =>
                return Err(conflict("multiple default values specified", Some(offset))),
            SerialColumn if identity.is_some() => return Err(conflict("both default and identity specified", None)),
            Nullable => nullable = Some(offset),
            _ => {}
        }
    }
    if let (Some(a), Some(b)) = (identity, nullable) {
        return Err(conflict("conflicting NULL/NOT NULL declarations", Some(a.max(b))));
    }
    for (first, second, message) in [
        (default, identity, "both default and identity specified"),
        (default, generated, "both default and generation expression specified"),
        (identity, generated, "both identity and generation expression specified"),
    ] {
        if let (Some(a), Some(b)) = (first, second) {
            return Err(conflict(message, Some(a.max(b))));
        }
    }
    Ok(())
}

pub(crate) fn primary(table: &[u8], columns: Vec<Vec<u8>>, include: Vec<Vec<u8>>, explicit: Option<&[u8]>) -> InlineIndex {
    InlineIndex {
        timing: Default::default(),
        only: false,
        include,
        name: explicit.map_or_else(|| [table, b"_pkey"].concat(), <[u8]>::to_vec),
        columns,
        generated: explicit.is_none(),
        unique: true,
        nulls_not_distinct: false,
        primary: true,
    }
}

pub(crate) fn unique(table: &[u8], columns: Vec<Vec<u8>>, include: Vec<Vec<u8>>, explicit: Option<&[u8]>, nulls_not_distinct: bool) -> error::Result<InlineIndex> {
    let name = match explicit {
        Some(name) => name.to_vec(),
        None => {
            let fields = columns.iter().chain(&include).map(|n| std::str::from_utf8(n))
                .collect::<Result<Vec<_>, _>>()?;
            catalog::unique_index_name(std::str::from_utf8(table)?, &fields).into_bytes()
        }
    };
    Ok(InlineIndex {
        timing: Default::default(),
        only: false,
        name,
        columns,
        include,
        generated: explicit.is_none(),
        unique: true,
        nulls_not_distinct,
        primary: false,
    })
}

pub(super) fn table_index(table: &[u8], index: TableIndexSyntax<'_>) -> error::Result<InlineIndex> {
    check_properties(index.property_error)?;
    if index.method != IndexMethod::Default
        || index.partition.is_some()
        || !index.options.is_empty()
        || index
            .name
            .is_some_and(|name| name.is_empty() || name.len() > 64 || name.contains(&0))
    {
        return Err(sql_error::unsupported());
    }
    let mut columns = Vec::new();
    for key in index.columns() {
        if key.prefix.is_some() || key.explicit_direction {
            return Err(sql_error::unsupported());
        }
        columns.push(key.plain_name.ok_or_else(sql_error::unsupported)?.to_vec());
    }
    match index.kind {
        IndexKind::Unique if !columns.is_empty() => unique(table, columns, index.include.iter().map(|n| n.as_text().to_vec()).collect(), index.name, index.nulls_not_distinct).map(|mut key| {
            key.timing = key_timing(index.timing);
            key
        }),
        IndexKind::Normal if columns.len() == 1 => Ok(InlineIndex {
            timing: Default::default(),
            include: Vec::new(),
            only: false,
            columns,
            name: index.name.ok_or_else(sql_error::unsupported)?.to_vec(),
            generated: false,
            unique: false,
            nulls_not_distinct: false,
            primary: false,
        }),
        _ => Err(sql_error::unsupported()),
    }
}

# DML rewrite rules in the Rust SQL server

A rule can add a write or replace the original write on a table or view.
The SQL session expands general DML rules before planning the writes. The original write and
its actions share the statement's transaction. An error in an action rolls
back the other writes in that statement.

## Example

Log both versions of a row when its amount increases.

```sql
CREATE TABLE orders (id int PRIMARY KEY, amount int);
CREATE TABLE history (id int, amount int);
INSERT INTO orders VALUES (1, 100);

CREATE OR REPLACE RULE audit_update AS
ON UPDATE TO orders WHERE NEW.amount > OLD.amount
DO ALSO INSERT INTO history VALUES (OLD.*), (NEW.*);

UPDATE orders SET amount = 130 WHERE id = 1;
UPDATE orders SET amount = 90 WHERE id = 1;
SELECT id, amount FROM history ORDER BY amount;

DROP RULE IF EXISTS audit_update ON orders;
```

The query returns `(1, 100)` and `(1, 130)`. Both updates change the order.
Only the first update satisfies the rule condition.

## Supported PostgreSQL syntax

| Clause | Supported behavior |
| --- | --- |
| `CREATE [OR REPLACE] RULE name AS ON event TO relation` | Define a rule on an ordinary table or a view. Rule names are local to that relation. |
| `ON INSERT` | Read `NEW.column`. |
| `ON UPDATE` | Read `OLD.column` and `NEW.column`. |
| `ON DELETE` | Read `OLD.column`. |
| `WHERE condition` | Actions run when the boolean condition is true. False and null preserve the original write, including for conditional `INSTEAD` rules. |
| `DO [ALSO] action` | Keep the original write and add the action. |
| `DO INSTEAD action` | Replace the matching write. Use `DO INSTEAD NOTHING` to suppress it. |
| `DO [ALSO \| INSTEAD] (action; action; ...)` | Run multiple actions. The final semicolon inside the parentheses is optional. |
| `DROP RULE [IF EXISTS] name ON relation` | A missing rule, relation or schema raises an error unless `IF EXISTS` requests a notice. Permission and dependency errors still propagate. |

Actions support single-table `UPDATE` and `DELETE`, including `UPDATE ONLY`
and `DELETE FROM ONLY` on ordinary inheritance parents. An insert can use
`VALUES` with one or more rows, `DEFAULT VALUES` or a source-free `SELECT`
with an optional `WHERE`. An insert row can mix expressions with `OLD.*` or
`NEW.*`. The images are read-only and require qualification.

For example, this rule replaces the insert for every input row. Only rows
with a positive amount are copied to the history table.

```sql
CREATE RULE archive AS ON INSERT TO orders DO INSTEAD
    INSERT INTO history SELECT NEW.* WHERE NEW.amount > 0;
```

Each action's filter applies only to that action. A false or null filter
does not restore the original write or suppress sibling actions.

An unconditional action that references neither image runs once per statement.
A rule can redirect writes from a view to a table. Its actions cannot write
to another view.

## Replacement and dependencies

A plain `CREATE RULE` fails on a duplicate name. `CREATE OR REPLACE RULE`
creates a missing rule or changes the event, condition, mode and actions of
the existing rule. Replacement preserves its `pg_rewrite.oid` and updates
dependencies in the same transaction. Rolling back restores the previous
definition. To inspect a stored definition, use `pg_get_ruledef(oid, true)`
on the matching `pg_rewrite` row. The name `"_RETURN"` is reserved for the
view definition. Use `CREATE OR REPLACE VIEW` to change that definition.

## From definition to execution

The [SQL module layout](rust-sql-module-layout.md) shows the crate boundaries.
The general DML path uses the shared event type `WriteKind` and a rule body,
[`DmlRule<A>`](../../../rust/query/src/dml_rule.rs). The body always contains
the mode, optional condition and ordered actions. The action payload changes
as names become stable identifiers and then executable targets.

| Stage | Responsibility | Result |
| --- | --- | --- |
| [Bind](../../../rust/sql/src/session/ddl/rule.rs) | Use the normal DML binder with a rule scope. Keep each target name with its action for the DDL lock check. | Target name, OID and `BoundWrite` per action |
| [Store](../../../rust/query/src/codec/rule.rs) | Validate event scopes and translate column IDs to stable attribute numbers. Record dependencies during the same walk. | `pg_rewrite.ev_qual` and `ev_action` |
| [Resolve](../../../rust/sql/src/session/write/dml/adapter.rs) | Supply metadata, load matching rules and authorize each destination under lock. | Bound actions with resolved targets |
| [Expand](../../../rust/rewrite/src/write/expand.rs) | Combine view and base rules, bind event images and record the parent of each action. Apply [ordering and replacement](../../../rust/rewrite/src/write.rs) recursively. | `write::Expansion` with actions and ordered commands |
| [Compile](../../../rust/sql/src/session/write/dml.rs) | Lower each product to one command with an input chain. Bind physical children before the first write. | `Batch` |
| [Execute](../../../rust/sql/src/session/write.rs) | Execute each command with its own trigger state, sharing the statement transaction and deferred checks. | One client result and command count |

[`Rewriter::rewrite`](../../../rust/rewrite/src/lib.rs) takes one
`rewrite::Input` and returns an ordered list of `rewrite::Product` values.
Both use `BoundStatement`. A view lookup expands the caller's query in place
and returns one select.

For a write the session calls [`Rewriter::expand_rules`](../../../rust/rewrite/src/write/expand.rs)
with the bound write, its target table and a `write::Catalog` adapter. The
rewriter uses [view definitions](../../../rust/rewrite/src/write/view.rs) to
translate event references to the base table. Action target columns retain
their own namespace. An unconditional redirect replaces the inner layers,
so they are reached only through the redirected action.

The rewriter passes the combined event through `rewrite` and keeps two orders
in the result. Actions follow their parents so the session can compile row
inputs. Commands follow execution order. A command refers to `Target::Root`
or `Target::Action(index)`. An absent expansion means no rules matched.
An expansion with zero commands means the rules suppressed the write.

In the `audit_update` example, the update expands to an insert into `history` followed
by the original update. The insert must see the old row. An insert event
instead keeps the original insert before its actions. Only the original
command reports the count. If an unconditional `INSTEAD` suppresses it,
the last eligible replacement of the same write kind can report the count.

The `pg_rewrite` schema stays the same. The general path uses the
`DML ` prefix in `ev_action`. Each action stores the `ONLY` flag and any
projection filter alongside its bound write. The rule qualification stays
in `ev_qual` because it controls replacement across the whole rule.
The catalog also recognizes the existing specialized definitions for views,
row projections and statement actions. A simple projection that targets a
table with rules must itself participate in recursive expansion. The
[catalog resolver](../../../rust/catalog/src/resolve/namespace.rs) directs
it to one path so the same action cannot run twice. When a standalone
`DO INSTEAD NOTHING` gains a sibling projection, both participate in
the same expansion regardless of creation order. There is no migration
for earlier development versions of the general rule encoding.

### Event inputs

`TARGET` identifies the action's own table. `OLD` and `NEW` identify the
event row. The rewriter chooses `ActionInput::Once` for independent actions
and `ActionInput::Rows` for actions that need the parent images or a rule
qualification. Each action has its own typed input slots. Repeated references
to an event field share one slot. The [row adapter](../../../rust/sql/src/rows/rule.rs)
evaluates conditions and captures fields from the parent write. The
[batch](../../../rust/sql/src/session/write/dml.rs) collects these values
in memory before executing the action. An unconditional
action with no event references starts an independent chain, even when the
original insert source is empty.

A conditional `INSTEAD` excludes only rows where its predicate is true.
A null result keeps the original row. Prepared parameter types come from
the original binding even when expansion discards every command.

### Extending the implementation

- Change event ordering, cycle detection or command counts in `rewrite`.
  Keep locks, user identity, function grants and row access in `sql`.
- For a new expression position, update `BoundWrite::for_each_expr_mut`
  and check the codec, dependency walk and SQL deparser. Test a definition
  across restart and after recreating it from `pg_get_ruledef`.
- Check both direct execution and a nested rule with prepared parameters.
  For a new action kind, cover suppression, rollback and result ownership.

## Limits

The general DML path covers bound writes. The server retains specialized
paths for statement actions such as `NOTIFY` and selected `SELECT` forms,
view redirects and specific `RETURNING` actions. Support for these forms
does not extend to arbitrary combinations in a multi-action rule.

- User-defined `ON SELECT` rules are unsupported.
- Rule actions cannot use an insert source requiring a query plan, such
  as `INSERT ... SELECT ... FROM`, grouping or a set operation. An ordinary
  `INSERT ... SELECT ... FROM` can still fire a rule.
- General DML actions do not support `UPDATE ... FROM`, `DELETE ... USING`, `WITH`,
  `RETURNING` or identity overrides. Writes across an inheritance tree and
  `ONLY` on a partitioned target are unsupported.
- An original write retained by `DO ALSO` can return rows. In this path, an unconditional
  replacement with `RETURNING` and positioned writes with rules are rejected.
- A rule cannot read the resulting `NEW` array for a source assignment
  that changes an individual array element. An action can itself assign
  array elements.
- The server rejects recursive rule cycles and `MERGE` on a target with
  DML rules.

## Verification

Run `cargo test --locked --offline -p rewrite -p sql --lib` from the
repository root. The [pipeline regression](../../../tests/pgtest/cases/ddl/t/rewrite_pipeline.test)
checks trigger side effects, result ownership and statement rollback.
The [action regression](../../../tests/pgtest/cases/ddl/t/rewrite_actions.test)
covers filtered projections and inheritance after restart.
The [nested action test](../../../tests/pgtest/cases/ddl/t/rewrite_action_chain.test)
checks view column mappings and rollback. The [sibling test](../../../tests/pgtest/cases/ddl/t/rewrite_siblings.test)
checks creation order and replacement. The [session tests](../../../rust/sql/src/session/tests/rewrite.rs)
cover execution, dependency changes, rollback, restart and diagnostics.
The upstream [rules.sql](../../../tests/pg_regress/upstream/regress/sql/rules.sql)
and [drop_if_exists.sql](../../../tests/pg_regress/upstream/regress/sql/drop_if_exists.sql)
include the replacement and conditional drop examples.

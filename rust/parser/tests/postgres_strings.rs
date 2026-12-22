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

use parser::{parse, scan_sql, split_sql, NodeKind, ParseMode, ScanOptions, SqlMode, StackBounds};

fn bounds() -> StackBounds {
    StackBounds {
        low: 0,
        high: usize::MAX,
    }
}

fn postgres() -> SqlMode {
    SqlMode {
        postgres: true,
        ansi_quotes: true,
        no_backslash_escapes: true,
        ..SqlMode::default()
    }
}

fn scan(sql: &[u8]) -> parser::ScanResult {
    scan_sql(
        sql,
        ScanOptions {
            mode: postgres(),
            parameterize: true,
            filter_hints: false,
            format: false,
            batch_statement: true,
            preserve_case: true,
        },
    )
}

#[test]
fn dollar_quoted_sources_survive_parsing_and_splitting() {
    let body = "begin\nexecute $ex$do $$begin raise notice 'it''s $1;'; end$$;$ex$;\n\
                /* comment; */ -- $outer_2$\n/*!12345 keep */ end;";
    let quoted = format!("$Outer_2${body}$Outer_2$");
    let command = format!("DO LANGUAGE plpgsql {quoted};");
    let parsed = parse(command.as_bytes(), postgres(), ParseMode::Sql, bounds()).unwrap();
    assert_eq!(parsed.root().kind(), NodeKind::PgDo);
    assert_eq!(parsed.root().as_text(), body.as_bytes());
    assert_eq!(parsed.parameters(), 0);
    let span = parsed.original_span(parsed.root());
    assert_eq!(&command[span.start..span.end], quoted);

    let function = format!("CREATE FUNCTION f(int) RETURNS void AS {quoted} LANGUAGE plpgsql;");
    let parsed = parse(function.as_bytes(), postgres(), ParseMode::Sql, bounds()).unwrap();
    let functions = parsed.root().sql_functions().unwrap();
    assert_eq!(functions[0].body.as_ref().unwrap().source, body.as_bytes());
    assert_eq!(parsed.parameters(), 0);

    let batch = format!("{command} {function} SELECT $1;");
    let split = split_sql(batch.as_bytes(), postgres(), false, bounds());
    assert!(!split.failed);
    assert_eq!(
        split.ends,
        [
            command.len(),
            command.len() + 1 + function.len(),
            batch.len()
        ]
    );
    let result = scan(batch.as_bytes());
    assert_eq!(result.error, "");
    assert_eq!(result.sql, b"DO LANGUAGE plpgsql ?");
    assert_eq!(result.literal_text, body.as_bytes());
    assert_eq!(result.literals.len(), 1);
}

#[test]
fn dollar_delimiters_are_exact_and_distinct_from_parameters_and_identifiers() {
    for (sql, expected) in [
        ("$$$$", ""),
        ("$x$$x$", ""),
        ("$_2$$$_2$", "$"),
        ("$外层$inside $x$外层$", "inside $x"),
        ("$tag$one $TAG$ ' $1; $$ /*$tag$", "one $TAG$ ' $1; $$ /*"),
    ] {
        let parsed = parse(sql.as_bytes(), postgres(), ParseMode::Expression, bounds()).unwrap();
        assert_eq!(parsed.root().literal().unwrap().text, expected.as_bytes());
    }
    let sql = b"SELECT $1, $a$$4$a$, col$x$, $2, $1";
    let parsed = parse(sql, postgres(), ParseMode::Sql, bounds()).unwrap();
    assert!(parsed.has_ordinal_parameters());
    assert_eq!(parsed.parameters(), 2);
    for sql in [
        "$1$abc$1$",
        "$unterminated$",
        "$tag$text$Tag$",
        "$$open",
        "$bad-tag$text$bad-tag$",
    ] {
        assert!(
            parse(sql.as_bytes(), postgres(), ParseMode::Expression, bounds()).is_err(),
            "{sql}"
        );
    }
    let malformed = b"DO $tag$BEGIN; END;$TAG$;";
    let error = parse(malformed, postgres(), ParseMode::Sql, bounds())
        .err()
        .unwrap();
    assert_eq!(error.diagnostic.span.start, 3);
    assert!(!scan(malformed).error.is_empty());
    assert!(split_sql(malformed, postgres(), false, bounds()).failed);
    let mysql = parse(
        b"$x$abc$x$",
        SqlMode::default(),
        ParseMode::Expression,
        bounds(),
    )
    .unwrap();
    assert!(mysql.root().column_path().is_some());
}

#[test]
fn escape_strings_decode_postgres_bytes_and_unicode_once() {
    for (sql, expected) in [
        (r"E'foo\\bar\041baz'", r"foo\bar!baz"),
        (
            r"e'\1\11\1111\141\78\101\501\x42f\x2b\q'",
            "\x01\tI1a\x078AABf+q",
        ),
        (
            r"E'\b\f\n\r\t\v\\\%\_\Z\xq\'ab''cd'",
            "\x08\x0c\n\r\t\x0b\\%_Zxq'ab'cd",
        ),
        (r"E'\xC3\251\u00E9\U0001F642\uD83D\uDE42'", "éé🙂🙂"),
        ("E'abc\\041' --comment\r\n  '\\101\\102'", "abc!AB"),
        ("E'\\303'\n'\\251'", "é"),
        (r"E'\\041'", r"\041"),
        (r"'foo\\bar\041baz\'", r"foo\\bar\041baz\"),
    ] {
        let parsed = parse(sql.as_bytes(), postgres(), ParseMode::Expression, bounds()).unwrap();
        assert_eq!(
            parsed.root().literal().unwrap().text,
            expected.as_bytes(),
            "{sql}"
        );
        let result = scan(sql.as_bytes());
        assert_eq!(result.error, "", "{sql}");
        assert_eq!(result.sql, b"?", "{sql}");
        assert_eq!(result.literal_text, expected.as_bytes(), "{sql}");
    }
    let mysql = parse(
        br"'\041\Z\%\_'",
        SqlMode::default(),
        ParseMode::Expression,
        bounds(),
    )
    .unwrap();
    assert_eq!(mysql.root().literal().unwrap().text, b"\x0041\x1a\\%\\_");
}

#[test]
fn escape_strings_protect_quotes_comments_and_statement_boundaries() {
    let command = br"DO E'begin raise notice \'a; $1 -- text /*!keep*/\'; end;';";
    let parsed = parse(command, postgres(), ParseMode::Sql, bounds()).unwrap();
    assert_eq!(
        parsed.root().as_text(),
        b"begin raise notice 'a; $1 -- text /*!keep*/'; end;"
    );
    assert_eq!(parsed.parameters(), 0);
    let batch = [command.as_slice(), b" SELECT $1;"].concat();
    let split = split_sql(&batch, postgres(), false, bounds());
    assert!(!split.failed);
    assert_eq!(split.ends, [command.len(), batch.len()]);
    let result = scan(&batch);
    assert_eq!(result.sql, b"DO ?");
    assert_eq!(result.literal_text, parsed.root().as_text());
}

#[test]
fn invalid_escapes_cannot_fall_back_to_a_type_cast() {
    for sql in [
        r"E'unclosed\",
        r"E'unclosed\'",
        r"E'\0'",
        r"E'\x00'",
        r"E'\400'",
        r"E'\xff'",
        r"E'\u0000'",
        r"E'\u123'",
        r"E'\U00110000'",
        r"E'\udc00'",
        r"E'\ud800'",
        r"E'\ud800\ud800'",
        r"E'\ud800\uabcd'",
        r"E'\u123z'",
        r"E'\xc3;'",
        r"E'\Uffffffff'",
    ] {
        let statement = format!("SELECT {sql}");
        assert!(
            parse(statement.as_bytes(), postgres(), ParseMode::Sql, bounds()).is_err(),
            "{sql}"
        );
        assert!(!scan(statement.as_bytes()).error.is_empty(), "{sql}");
    }
    for sql in ["SELECT E'a' 'b'", "SELECT E'a' E'b'", "SELECT $$a$$ $$b$$"] {
        assert!(
            parse(sql.as_bytes(), postgres(), ParseMode::Sql, bounds()).is_err(),
            "{sql}"
        );
    }
}

#[test]
fn postgres_literal_errors_point_to_the_offending_bytes() {
    use parser::ParseErrorKind::{InvalidEncoding, InvalidEscapeSequence, InvalidStringLiteral};
    for (sql, kind, token) in [
        (
            "DO $tag$begin; end;$TAG$",
            InvalidStringLiteral,
            "$tag$begin; end;$TAG$",
        ),
        (r"SELECT E'a\'", InvalidStringLiteral, r"E'a\'"),
        (r"SELECT E'\400'", InvalidEncoding, r"E'\400'"),
        (r"SELECT E'\uD800\u0041'", InvalidStringLiteral, r"\u0041"),
        (r"SELECT E'\uD800'", InvalidStringLiteral, "'"),
        (r"SELECT '中文', E'\u123g'", InvalidEscapeSequence, r"\u123"),
        (
            r"CREATE FUNCTION f() RETURNS int AS E'\u0000' LANGUAGE plpgsql",
            InvalidStringLiteral,
            r"\u0000",
        ),
        ("SELECT $1$tag$open", InvalidStringLiteral, "$tag$open"),
    ] {
        let error = parse(sql.as_bytes(), postgres(), ParseMode::Sql, bounds())
            .err()
            .unwrap();
        assert_eq!(error.kind, kind, "{sql}");
        let span = error.diagnostic.span;
        assert_eq!(&sql[span.start..span.end], token, "{sql}");
    }
}

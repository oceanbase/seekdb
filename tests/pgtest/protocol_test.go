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

// Run from tools/sqltest with DATABASE_URL pointing to either server:
// go test -count=1 ../../tests/pgtest/protocol_test.go
package pgtest

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"os"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgproto3"
	"github.com/jackc/pgx/v5/pgtype"
)

func connect(t *testing.T) (context.Context, *pgconn.PgConn) {
	t.Helper()
	return connectNotices(t, nil)
}

func connectNotices(t *testing.T, notice pgconn.NoticeHandler) (context.Context, *pgconn.PgConn) {
	t.Helper()
	dsn := os.Getenv("DATABASE_URL")
	if dsn == "" {
		t.Fatal("set DATABASE_URL to an isolated PostgreSQL or SeekDB database")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	t.Cleanup(cancel)
	config, err := pgconn.ParseConfig(dsn)
	if err != nil {
		t.Fatal(err)
	}
	config.OnNotice = notice
	conn, err := pgconn.ConnectConfig(ctx, config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close(ctx) })
	return ctx, conn
}

// Rebind a single statement using different parameter and column formats.
// A cached column encoding must never escape the result that selected it.
func TestMixedFormats(t *testing.T) {
	ctx, c := connect(t)
	const query = "SELECT i, $1::int4[], $2::text, repeat('z', 40960) FROM generate_series(1,3) s(i)"
	if _, err := c.Prepare(ctx, "arrays", query, nil); err != nil {
		t.Fatal(err)
	}
	// One dimension, has nulls, int4, three elements starting at zero.
	var encoded []byte
	for _, v := range []int32{1, 1, 23, 3, 0, 4, 5, -1, 4, 6} {
		encoded = binary.BigEndian.AppendUint32(encoded, uint32(v))
	}
	formats := [][]byte{[]byte("[0:2]={5,NULL,6}"), encoded}
	payload := bytes.Repeat([]byte{'z'}, 40960)
	for _, in := range []int16{0, 1} {
		for _, out := range []int16{0, 1} {
			columns := []int16{0, out, 1 - out, 0}
			r := c.ExecPrepared(ctx, "arrays", [][]byte{formats[in], nil}, []int16{in, 1 - in}, columns).Read()
			if r.Err != nil {
				t.Fatal(r.Err)
			}
			if len(r.Rows) != 3 || len(r.FieldDescriptions) != 4 || r.CommandTag.String() != "SELECT 3" {
				t.Fatalf("unexpected result shape or tag %s", r.CommandTag)
			}
			for i, f := range r.FieldDescriptions {
				if f.Format != columns[i] || f.DataTypeOID != []uint32{23, 1007, 25, 25}[i] {
					t.Fatalf("column %d metadata %+v", i, f)
				}
			}
			for i, row := range r.Rows {
				if len(row) != 4 || !bytes.Equal(row[0], []byte{byte('1' + i)}) || !bytes.Equal(row[1], formats[out]) || row[2] != nil || !bytes.Equal(row[3], payload) {
					t.Fatalf("array input %d, output %d, row %d differs", in, out, i)
				}
			}
		}
	}
}

// Exercise the actual wire boundaries. SQL PREPARE cannot split an unnamed
// Bind from Execute with a Sync, or observe discarded messages after errors.
func TestPortalLifetime(t *testing.T) {
	ctx, conn := connect(t)
	f := conn.Frontend()
	exchange := func(want string, messages ...pgproto3.FrontendMessage) {
		t.Helper()
		for _, msg := range messages {
			f.Send(msg)
		}
		if err := f.Flush(); err != nil {
			t.Fatal(err)
		}
		var got []string
		for {
			msg, err := conn.ReceiveMessage(ctx)
			if err != nil {
				t.Fatal(err)
			}
			switch m := msg.(type) {
			case *pgproto3.ReadyForQuery:
				got = append(got, string(m.TxStatus))
				if full := strings.Join(got, " "); full != want {
					t.Fatalf("expected %q, received %q", want, full)
				}
				return
			case *pgproto3.ParseComplete:
				got = append(got, "parse")
			case *pgproto3.BindComplete:
				got = append(got, "bind")
			case *pgproto3.NoticeResponse:
				got = append(got, m.Severity+"="+m.Code)
			case *pgproto3.CommandComplete:
				got = append(got, string(m.CommandTag))
			case *pgproto3.DataRow:
				if len(m.Values) != 1 {
					t.Fatalf("expected one column, got %d", len(m.Values))
				}
				got = append(got, "row="+string(m.Values[0]))
			case *pgproto3.ErrorResponse:
				got = append(got, m.Code)
			default:
				t.Fatalf("unexpected backend message %T", m)
			}
		}
	}
	sync := &pgproto3.Sync{}
	begin := &pgproto3.Query{String: "BEGIN"}
	rollback := &pgproto3.Query{String: "ROLLBACK"}
	bind := &pgproto3.Bind{PreparedStatement: "s"}
	run := &pgproto3.Execute{}
	named := &pgproto3.Bind{PreparedStatement: "s", DestinationPortal: "cursor1"}
	runNamed := &pgproto3.Execute{Portal: "cursor1"}

	exchange("BEGIN T", begin)
	exchange("parse bind T", &pgproto3.Parse{Name: "s", Query: "SELECT 7"}, bind, sync)
	exchange("row=7 SELECT 1 T", run, sync)
	exchange("bind T", named, sync)
	exchange("COMMIT I", &pgproto3.Query{String: "COMMIT"})
	exchange("34000 I", runNamed, sync)

	exchange("bind I", named, sync)
	exchange("34000 I", runNamed, sync)
	exchange("bind 42P03 I", named, named, sync)
	exchange("34000 I", &pgproto3.Describe{ObjectType: 'P', Name: "cursor1"}, sync)
	exchange("BEGIN T", begin)
	exchange("bind T", named, sync)
	exchange("row=7 SELECT 1 T", runNamed, sync)
	exchange("ROLLBACK I", rollback)
	exchange("34000 I", runNamed, sync)

	exchange("42P02 I", &pgproto3.Query{String: "SELECT $1, $2"})

	// Invalid Bind must fail without Execute and must not install the portal.
	exchange("08P01 I", &pgproto3.Bind{PreparedStatement: "s", DestinationPortal: "bad", Parameters: [][]byte{[]byte("1")}}, sync)
	exchange("34000 I", &pgproto3.Execute{Portal: "bad"}, sync)
	exchange("08P01 I", &pgproto3.Bind{PreparedStatement: "s", ParameterFormatCodes: []int16{0, 1}}, sync)
	exchange("26000 I", &pgproto3.Bind{PreparedStatement: "missing"}, sync)
	exchange("42601 I", &pgproto3.Parse{Query: "select 1; select 2"}, sync)
	exchange("bind row=7 SELECT 1 I", bind, run, sync)

	// Use a row-dependent divisor so the error occurs during execution.
	fail := &pgproto3.Parse{Query: "SELECT 1/(i-1) FROM generate_series(1,2) AS g(i)"}
	exchange("parse bind 22012 I", fail, &pgproto3.Bind{}, run, bind, run, sync)
	exchange("bind row=7 SELECT 1 I", bind, run, sync)
	exchange("BEGIN T", begin)
	exchange("SAVEPOINT T", &pgproto3.Query{String: "SAVEPOINT a"})
	exchange("parse bind 22012 E", fail, &pgproto3.Bind{}, run, sync)
	exchange("25P02 E", bind, run, sync)
	exchange("25P02 E", &pgproto3.Parse{Query: "SELECT 1"}, sync)
	exchange("parse bind ROLLBACK T", &pgproto3.Parse{Query: "ROLLBACK TO SAVEPOINT a"}, &pgproto3.Bind{}, run, sync)
	exchange("bind row=7 SELECT 1 T", bind, run, sync)
	exchange("ROLLBACK I", rollback)
	// A chain ends the portal's lifetime while keeping the connection in T.
	exchange("BEGIN T", begin)
	exchange("bind T", named, sync)
	exchange("COMMIT T", &pgproto3.Query{String: "COMMIT AND CHAIN"})
	exchange("34000 E", runNamed, sync)
	exchange("parse bind ROLLBACK T", &pgproto3.Parse{Query: "COMMIT AND CHAIN"}, &pgproto3.Bind{}, run, sync)
	exchange("bind row=7 SELECT 1 T", bind, run, sync)
	exchange("SAVEPOINT T", &pgproto3.Query{String: "SAVEPOINT s1"})
	exchange("parse bind 22012 E", fail, &pgproto3.Bind{}, run, sync)
	exchange("ROLLBACK T", &pgproto3.Query{String: "ROLLBACK AND CHAIN"})
	exchange("COMMIT I", &pgproto3.Query{String: "COMMIT AND NO CHAIN"})
	exchange("25P01 I", &pgproto3.Query{String: "ROLLBACK AND CHAIN"})
	// Each Query opens an implicit block until BEGIN promotes it or it ends.
	exchange("SET WARNING=25P01 COMMIT 25P01 I", &pgproto3.Query{String: "SET LOCAL work_mem = '1MB'; COMMIT; SAVEPOINT x"})
	exchange("SET WARNING=25P01 ROLLBACK 25P01 I", &pgproto3.Query{String: "SET LOCAL work_mem = '1MB'; ROLLBACK; RELEASE x"})
	exchange("SET BEGIN SAVEPOINT ROLLBACK COMMIT I", &pgproto3.Query{String: "SET LOCAL work_mem = '1MB'; BEGIN; SAVEPOINT x; ROLLBACK TO x; COMMIT"})
	exchange("BEGIN 3B001 E", &pgproto3.Query{String: "BEGIN; ROLLBACK TO x"})
	exchange("ROLLBACK I", rollback)
	// Both the executing unnamed portal and a previously bound named portal
	// are visible during the statement. Closing all removes the idle one.
	count := &pgproto3.Parse{Name: "live", Query: "SELECT count(*) FROM pg_cursors"}
	countBind := &pgproto3.Bind{PreparedStatement: "live"}
	exchange("BEGIN T", begin)
	exchange("parse bind T", count, named, sync)
	exchange("bind row=2 SELECT 1 T", countBind, run, sync)
	exchange("CLOSE CURSOR ALL T", &pgproto3.Query{String: "CLOSE ALL"})
	exchange("bind row=1 SELECT 1 T", countBind, run, sync)
	exchange("34000 E", runNamed, sync)
	exchange("ROLLBACK I", rollback)
	exchange("bind row=1 SELECT 1 I", countBind, run, sync)
}

// Multica's SetIssueMetadataKey uses an extended-protocol UPDATE RETURNING.
// Reuse the statement across format changes and verify the handler can tell
// a mutation from a no-op or a request scoped to another workspace.
func TestMulticaIssueMetadata(t *testing.T) {
	ctx, c := connect(t)
	const setup = `CREATE TEMP TABLE issue (
		id uuid PRIMARY KEY, workspace_id uuid, metadata jsonb, revision bigint);
		INSERT INTO issue VALUES ('00000000-0000-0000-0000-000000000001',
			'00000000-0000-0000-0000-000000000002', '{}', 7)`
	if _, err := c.Exec(ctx, setup).ReadAll(); err != nil {
		t.Fatal(err)
	}
	const update = `UPDATE issue
		SET metadata = jsonb_set(metadata, ARRAY[$3::text], $4::jsonb), revision = revision + 1
		WHERE id = $1 AND workspace_id = $2 AND metadata -> $3::text IS DISTINCT FROM $4::jsonb
		RETURNING metadata, revision`
	stmt, err := c.Prepare(ctx, "set_key", update, nil)
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(stmt.ParamOIDs, []uint32{pgtype.UUIDOID, pgtype.UUIDOID, pgtype.TextOID, pgtype.JSONBOID}) ||
		len(stmt.Fields) != 2 || stmt.Fields[0].DataTypeOID != pgtype.JSONBOID || stmt.Fields[1].DataTypeOID != pgtype.Int8OID {
		t.Fatalf("unexpected description: %+v", stmt)
	}
	types := pgtype.NewMap()
	uuid := func(id byte) pgtype.UUID {
		return pgtype.UUID{Bytes: [16]byte{15: id}, Valid: true}
	}
	for _, tc := range []struct {
		format          int16
		workspace       byte
		value, revision string
	}{
		{0, 2, `"open"`, "8"},
		{1, 2, `"open"`, ""},
		{1, 3, `"hidden"`, ""},
		{1, 2, `"done"`, "9"},
		{0, 2, `"done"`, ""},
		{0, 3, `"hidden"`, ""},
		{0, 2, `null`, "10"},
		{1, 2, `null`, ""},
	} {
		values := []any{uuid(1), uuid(tc.workspace), "state", []byte(tc.value)}
		args := make([][]byte, len(values))
		for i, value := range values {
			args[i], err = types.Encode(stmt.ParamOIDs[i], tc.format, value, nil)
			if err != nil {
				t.Fatalf("parameter %d, format %d: %v", i+1, tc.format, err)
			}
		}
		r := c.ExecPrepared(ctx, stmt.Name, args, []int16{tc.format}, nil).Read()
		if r.Err != nil {
			t.Fatalf("%+v: %v", tc, r.Err)
		}
		if tc.revision == "" {
			if len(r.Rows) != 0 || r.CommandTag.String() != "UPDATE 0" {
				t.Fatalf("%+v: expected no change, got %s %q", tc, r.CommandTag, r.Rows)
			}
			continue
		}
		if r.CommandTag.String() != "UPDATE 1" || len(r.Rows) != 1 || len(r.Rows[0]) != 2 ||
			string(r.Rows[0][0]) != `{"state": `+tc.value+"}" || string(r.Rows[0][1]) != tc.revision {
			t.Fatalf("%+v: unexpected update %s %q", tc, r.CommandTag, r.Rows)
		}
	}
}

// COPY counts every row sent to INSTEAD OF, including a row suppressed by
// the function. Verify the command tag separately from the stored rows.
func TestCopyInsteadOf(t *testing.T) {
	ctx, c := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		result, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return result
	}
	exec(`BEGIN;
CREATE TABLE copy_log(id int, note text);
CREATE VIEW copy_dispatch AS SELECT 0 AS id, 'unused'::text AS note;
ALTER VIEW copy_dispatch ALTER note SET DEFAULT 'default';
CREATE FUNCTION dispatch_copy() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_LEVEL = 'STATEMENT' THEN
    INSERT INTO copy_log VALUES (0,TG_WHEN);
    RETURN NULL;
  END IF;
  IF NEW.id = 2 THEN RETURN NULL; END IF;
  IF NEW.id = 9 THEN RAISE EXCEPTION 'bad shipment'; END IF;
  INSERT INTO copy_log VALUES (NEW.id,NEW.note);
  RETURN NEW;
END;
$$;
CREATE TRIGGER before_copy BEFORE INSERT ON copy_dispatch FOR EACH STATEMENT EXECUTE FUNCTION dispatch_copy();
CREATE TRIGGER do_copy INSTEAD OF INSERT ON copy_dispatch FOR EACH ROW EXECUTE FUNCTION dispatch_copy();
CREATE TRIGGER after_copy AFTER INSERT ON copy_dispatch FOR EACH STATEMENT EXECUTE FUNCTION dispatch_copy();`)
	copyRows := func(sql, input, want string) {
		t.Helper()
		tag, err := c.CopyFrom(ctx, strings.NewReader(input), sql)
		if err != nil || tag.String() != want {
			t.Fatalf("%s got tag %q, err %v", sql, tag, err)
		}
	}
	copyRows("COPY copy_dispatch(id) FROM STDIN WHERE id > 0", "-1\n1\n2\n3\n", "COPY 3")
	copyRows("COPY copy_dispatch FROM STDIN CSV HEADER", "id,note\n5,received\n", "COPY 1")
	exec("SAVEPOINT before_error")
	_, err := c.CopyFrom(ctx, strings.NewReader("8\n9\n"), "COPY copy_dispatch(id) FROM STDIN")
	if report, ok := err.(*pgconn.PgError); !ok || report.Code != "P0001" || !strings.Contains(report.Where, "COPY copy_dispatch, line 2") {
		t.Fatalf("unexpected trigger error %#v", err)
	}
	exec("ROLLBACK TO before_error")
	rows := exec("SELECT id,note FROM copy_log ORDER BY id,note")[0].Rows
	var got []string
	for _, row := range rows {
		got = append(got, string(row[0])+" "+string(row[1]))
	}
	want := []string{"0 AFTER", "0 AFTER", "0 BEFORE", "0 BEFORE", "1 default", "3 default", "5 received"}
	if !slices.Equal(got, want) {
		t.Fatalf("copied rows %v, want %v", got, want)
	}
	exec("ROLLBACK")
}

func TestCopyArrayDomain(t *testing.T) {
	ctx, c := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		rows, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return rows
	}
	exec("BEGIN; CREATE DOMAIN short_words AS varchar(4)[]; CREATE TEMP TABLE words (v short_words)")
	const sql = "COPY words FROM STDIN"
	tag, err := c.CopyFrom(ctx, strings.NewReader("{abcd,ef}\n"), sql)
	if err != nil || tag.String() != "COPY 1" {
		t.Fatalf("copy into domain got %q, %v", tag, err)
	}
	exec("SAVEPOINT valid_words")
	_, err = c.CopyFrom(ctx, strings.NewReader("{ok}\n{toolong}\n"), sql)
	if report, ok := err.(*pgconn.PgError); !ok || report.Code != "22001" || !strings.Contains(report.Where, "COPY words, line 2, column v") {
		t.Fatalf("unexpected array element error %#v", err)
	}
	exec("ROLLBACK TO valid_words")
	if rows := exec("SELECT v FROM words")[0].Rows; len(rows) != 1 || string(rows[0][0]) != "{abcd,ef}" {
		t.Fatalf("unexpected rows %q", rows)
	}
	exec("ROLLBACK")
}

func TestIdleInTransactionTimeout(t *testing.T) {
	const setup = "SET idle_in_transaction_session_timeout = '300ms'"
	for _, tc := range []struct{ name, query string }{
		{"idle", "BEGIN"},
		{"failed", "BEGIN; SELECT 1/0"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx, c := connect(t)
			if _, err := c.Exec(ctx, setup).ReadAll(); err != nil {
				t.Fatal(err)
			}
			_, err := c.Exec(ctx, tc.query).ReadAll()
			var pg *pgconn.PgError
			if tc.name == "failed" {
				if !errors.As(err, &pg) || pg.Code != "22012" || c.TxStatus() != 'E' {
					t.Fatalf("expected failed transaction, got %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
			defer cancel()
			_, err = c.ReceiveMessage(ctx)
			if !errors.As(err, &pg) || pg.Code != "25P03" || pg.Severity != "FATAL" {
				t.Fatalf("expected idle timeout, got %v", err)
			}
		})
	}
	t.Run("copy", func(t *testing.T) {
		ctx, c := connect(t)
		if _, err := c.Exec(ctx, "CREATE TEMP TABLE slow_copy (id int); "+setup+"; BEGIN").ReadAll(); err != nil {
			t.Fatal(err)
		}
		f := c.Frontend()
		f.Send(&pgproto3.Query{String: "COPY slow_copy FROM STDIN"})
		if err := f.Flush(); err != nil {
			t.Fatal(err)
		}
		msg, err := c.ReceiveMessage(ctx)
		if _, ok := msg.(*pgproto3.CopyInResponse); !ok || err != nil {
			t.Fatalf("expected COPY input request, got %v %v", msg, err)
		}
		time.Sleep(600 * time.Millisecond)
		f.Send(&pgproto3.CopyData{Data: []byte("1\n")})
		f.Send(&pgproto3.CopyDone{})
		if err := f.Flush(); err != nil {
			t.Fatal(err)
		}
		msg, err = c.ReceiveMessage(ctx)
		if done, ok := msg.(*pgproto3.CommandComplete); !ok || string(done.CommandTag) != "COPY 1" || err != nil {
			t.Fatalf("expected COPY 1, got %v %v", msg, err)
		}
	})
}

func TestCopyBatch(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE copy_batch (v int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	f := c.Frontend()
	exchange := func(sql, want string, input ...string) {
		t.Helper()
		f.Send(&pgproto3.Query{String: sql})
		if err := f.Flush(); err != nil {
			t.Fatal(err)
		}
		var got []string
		for {
			msg, err := c.ReceiveMessage(ctx)
			if err != nil {
				t.Fatal(err)
			}
			switch m := msg.(type) {
			case *pgproto3.CopyInResponse:
				if len(input) == 0 {
					t.Fatal("unexpected input request")
				}
				got = append(got, "in")
				if input[0] == "" {
					f.Send(&pgproto3.CopyFail{Message: "cancel"})
				} else {
					f.Send(&pgproto3.CopyData{Data: []byte(input[0])})
					f.Send(&pgproto3.CopyDone{})
				}
				input = input[1:]
				if err := f.Flush(); err != nil {
					t.Fatal(err)
				}
			case *pgproto3.CopyOutResponse:
				got = append(got, "out")
			case *pgproto3.CopyData:
				got = append(got, strings.TrimSpace(string(m.Data)))
			case *pgproto3.CopyDone:
				got = append(got, "done")
			case *pgproto3.CommandComplete:
				got = append(got, string(m.CommandTag))
			case *pgproto3.RowDescription:
			case *pgproto3.DataRow:
				got = append(got, string(m.Values[0]))
			case *pgproto3.ErrorResponse:
				got = append(got, m.Code)
			case *pgproto3.ReadyForQuery:
				got = append(got, string(m.TxStatus))
				if full := strings.Join(got, " "); full != want || len(input) != 0 {
					t.Fatalf("%s expected %q, received %q", sql, want, full)
				}
				return
			default:
				t.Fatalf("unexpected message %T", m)
			}
		}
	}
	exchange("COPY copy_batch FROM STDIN; COPY copy_batch FROM STDIN; COPY (SELECT v FROM copy_batch ORDER BY v) TO STDOUT; SELECT 9",
		"in COPY 1 in COPY 1 out 1 2 done COPY 2 9 SELECT 1 I", "2\n", "1\n")
	exchange("COPY copy_batch FROM STDIN; SELECT 1/0", "in COPY 1 22012 I", "3\n")
	exchange("INSERT INTO copy_batch VALUES(4); COPY copy_batch FROM STDIN", "INSERT 0 1 in 22P02 I", "bad\n")
	exchange("INSERT INTO copy_batch VALUES(5); COPY copy_batch FROM STDIN", "INSERT 0 1 in 57014 I", "")
	exchange("SELECT count(*) FROM copy_batch", "2 SELECT 1 I")
	exchange("BEGIN; COPY copy_batch FROM STDIN; SELECT count(*) FROM copy_batch", "BEGIN in COPY 1 3 SELECT 1 T", "6\n")
	exchange("ROLLBACK", "ROLLBACK I")
	exchange("COPY copy_batch FROM STDOUT; COPY (SELECT v FROM copy_batch ORDER BY v) TO STDIN",
		"in COPY 1 out 1 2 7 done COPY 3 I", "7\n")
}

func TestCopyEncoding(t *testing.T) {
	ctx, c := connect(t)
	var data bytes.Buffer
	tag, err := c.CopyTo(ctx, &data, "COPY (SELECT 'é' AS c) TO STDOUT (FORMAT JSON, ENCODING 'LATIN1')")
	if err != nil || tag.String() != "COPY 1" || data.String() != "{\"c\":\"\xe9\"}\n" {
		t.Fatalf("encoded JSON %q %v %v", data.Bytes(), tag, err)
	}
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE converted (v text)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	tag, err = c.CopyFrom(ctx, strings.NewReader("\xba\xba\xd7\xd6\n"), "COPY converted FROM STDIN (FORMAT text, ENCODING 'GB18030')")
	if err != nil || tag.String() != "COPY 1" {
		t.Fatalf("encoded input %v %v", tag, err)
	}
	_, err = c.CopyFrom(ctx, strings.NewReader("ok\n\xe3\x81\x82\n"), "COPY converted FROM STDIN (ENCODING 'EUC_JP')")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22021" || pg.Where != "COPY converted, line 2" {
		t.Fatalf("invalid input %v %#v", err, pg)
	}
	r, err := c.Exec(ctx, "SELECT v FROM converted").ReadAll()
	if err != nil || len(r) != 1 || len(r[0].Rows) != 1 || string(r[0].Rows[0][0]) != "汉字" {
		t.Fatalf("stored values %v %v", r, err)
	}
}

func TestCopyOptions(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE copy_opts (v text, n int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	in := "COPY copy_opts (n,v) FROM STDIN WITH (HEADER MATCH, FORMAT csv, DELIMITER '|', QUOTE '$', ESCAPE '!')"
	tag, err := c.CopyFrom(ctx, strings.NewReader("n|v\n1|$a!$b\nc$\n2|\n"), in)
	if err != nil || tag.String() != "COPY 2" {
		t.Fatalf("custom CSV %v %v", tag, err)
	}
	_, err = c.CopyFrom(ctx, strings.NewReader("v|n\n3|wrong\n"), in)
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22P04" || pg.Where != "COPY copy_opts, line 1: \"v|n\"" {
		t.Fatalf("header mismatch %#v", err)
	}
	tag, err = c.CopyFrom(ctx, strings.NewReader("one\ntwo\nNULL,3\n\"NULL\",4\n"),
		"COPY copy_opts FROM STDIN (FORMAT csv, HEADER 2, NULL 'NULL', FORCE_NOT_NULL(v), FORCE_NULL(v))")
	if err != nil || tag.String() != "COPY 2" {
		t.Fatalf("null fields %v %v", tag, err)
	}
	for _, out := range []struct{ sql, data string }{
		{"COPY (SELECT n,v FROM copy_opts ORDER BY n) TO STDOUT (FORMAT csv, FORCE_QUOTE(n), DELIMITER '|', QUOTE '$', ESCAPE '!')", "$1$|$a!$b\nc$\n$2$|\n$3$|NULL\n$4$|\n"},
		{"COPY (SELECT n FROM copy_opts ORDER BY n) TO STDOUT (FORMAT json, FORCE_ARRAY)", "[\n {\"n\":1}\n,{\"n\":2}\n,{\"n\":3}\n,{\"n\":4}\n]\n"},
		{"COPY (SELECT v FROM copy_opts ORDER BY n) TO STDOUT (HEADER)", "v\na$b\\nc\n\\N\nNULL\n\\N\n"},
	} {
		var data bytes.Buffer
		tag, err := c.CopyTo(ctx, &data, out.sql)
		if err != nil || data.String() != out.data || tag.String() != "COPY 4" {
			t.Fatalf("%s returned %q %v %v", out.sql, data.String(), tag, err)
		}
	}
}

func TestCopyPartitions(t *testing.T) {
	ctx, c := connect(t)
	_, err := c.Exec(ctx, "BEGIN; SET TIME ZONE 'America/Los_Angeles'; "+
		"CREATE TABLE branches (k int, v int) PARTITION BY RANGE (k); "+
		"CREATE TABLE west (v int, k int); ALTER TABLE branches ATTACH PARTITION west FOR VALUES FROM (1) TO (8); "+
		"INSERT INTO branches VALUES (2, 22)").ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	for _, out := range []struct{ sql, data string }{
		{"COPY branches TO STDOUT (HEADER)", "k\tv\n2\t22\n"},
		{"COPY (SELECT '2024-06-03 12:34:56+00'::timestamptz AS t) TO STDOUT (FORMAT json)", "{\"t\":\"2024-06-03T05:34:56-07:00\"}\n"},
	} {
		var data bytes.Buffer
		tag, err := c.CopyTo(ctx, &data, out.sql)
		if err != nil || tag.String() != "COPY 1" || data.String() != out.data {
			t.Fatalf("%s returned %q %v %v", out.sql, data.String(), tag, err)
		}
	}
	if _, err := c.Exec(ctx, "ROLLBACK").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

func TestCopyConditions(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE input_filter(i int, j int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, sample := range []struct{ condition, token, code string }{
		{"i > missing", "missing", "42703"},
		{"abs(i) = max(j)", "max", "42803"},
		{"i = row_number() OVER ()", "row_number", "42P20"},
		{"abs(j) IN (SELECT 1)", "IN (", "0A000"},
		{"abs(i) IN (generate_series(1,3))", "generate_series", "0A000"},
		{"tableoid IS NULL", "", "42P10"},
	} {
		query := "COPY input_filter FROM STDIN WHERE " + sample.condition
		_, err := c.CopyFrom(ctx, strings.NewReader("1\t2\n"), query)
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != sample.code || (sample.token != "" && int(pg.Position) != strings.Index(query, sample.token)+1) {
			t.Fatalf("%s: %#v", sample.condition, err)
		}
	}
	_, err := c.CopyFrom(ctx, strings.NewReader("value\n"), "COPY input_filter (j) FROM STDIN (FORMAT CSV, FORCE_NULL(i))")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "42P10" {
		t.Fatalf("unselected column %#v", err)
	}
}

func TestCopyFreeze(t *testing.T) {
	ctx, c := connect(t)
	run := func(sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(sql, err)
		}
	}
	freeze := func(code string) {
		t.Helper()
		tag, err := c.CopyFrom(ctx, strings.NewReader("11\n12\n"), "COPY frozen_input FROM STDIN (FREEZE)")
		var pg *pgconn.PgError
		if code == "" {
			if err != nil || tag.String() != "COPY 2" {
				t.Fatalf("freeze %s %v", tag, err)
			}
		} else if !errors.As(err, &pg) || pg.Code != code {
			t.Fatalf("expected %s got %#v", code, err)
		}
	}
	run("BEGIN; CREATE TEMP TABLE frozen_input(i int)")
	freeze("")
	run("COMMIT")
	freeze("55000")
	run("BEGIN; TRUNCATE frozen_input; SAVEPOINT s")
	freeze("55000")
	run("ROLLBACK TO s; TRUNCATE frozen_input")
	freeze("")
	run("ROLLBACK TO s")
	freeze("55000")
	run("ROLLBACK TO s; TRUNCATE frozen_input; RELEASE SAVEPOINT s")
	freeze("")
	run("COMMIT; BEGIN; TRUNCATE frozen_input; DECLARE c CURSOR FOR SELECT 1")
	freeze("25000")
	run("ROLLBACK")
	var out bytes.Buffer
	if _, err := c.CopyTo(ctx, &out, "COPY frozen_input TO STDOUT"); err != nil || out.String() != "11\n12\n" {
		t.Fatalf("committed rows %q %v", out.String(), err)
	}
}

func TestParameterEncoding(t *testing.T) {
	var warnings []*pgconn.Notice
	ctx, c := connectNotices(t, func(_ *pgconn.PgConn, n *pgconn.Notice) {
		warnings = append(warnings, n)
	})
	run := func(query string) {
		t.Helper()
		if _, err := c.Exec(ctx, query).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	run("SET client_encoding='LATIN1'")
	run("SET timezone=U&'<\\00E9>-4'")
	if zone := c.ParameterStatus("TimeZone"); zone != "<\xe9>-4" {
		t.Fatalf("LATIN1 status %q", zone)
	}
	run("SET timezone=U&'<\\20AC>-2'")
	if len(warnings) != 1 || warnings[0].Code != "22P05" || warnings[0].Severity != "WARNING" ||
		warnings[0].Message != "could not report value of parameter \"TimeZone\" to the client" ||
		warnings[0].Detail != "The value cannot be converted to client encoding \"LATIN1\"." {
		t.Fatalf("parameter warnings %+v", warnings)
	}
	if zone := c.ParameterStatus("TimeZone"); zone != "<\xe9>-4" {
		t.Fatalf("unreportable zone replaced previous value %q", zone)
	}
	run("RESET client_encoding")
	results, err := c.Exec(ctx, "SHOW TimeZone").ReadAll()
	if err != nil || string(results[0].Rows[0][0]) != "<€>-2" {
		t.Fatalf("setting after warning %v %v", results, err)
	}
}

func TestJSONTokenContext(t *testing.T) {
	ctx, c := connect(t)
	for _, tc := range []struct{ query, token, where string }{
		{"SELECT repeat('字',20)::json", strings.Repeat("字", 20), "JSON data, line 1: ..." + strings.Repeat("字", 16)},
		{"SELECT E'  \\n  nope \\n'::json", "nope", "JSON data, line 2:   nope..."},
		{"SELECT '[abc]'::jsonb", "abc", "JSON data, line 1: [abc..."},
	} {
		_, err := c.Exec(ctx, tc.query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "22P02" || pg.Detail != "Token \""+tc.token+"\" is invalid." || pg.Where != tc.where {
			t.Fatalf("%s got %+v", tc.query, pg)
		}
	}
}

func TestNativeText(t *testing.T) {
	lib := os.Getenv("PG_ENCODING_TEST_LIBRARY")
	if lib == "" {
		t.Skip("set PG_ENCODING_TEST_LIBRARY to PostgreSQL regress.so with encoding functions enabled")
	}
	ctx, c := connect(t)
	quoted := "'" + strings.ReplaceAll(lib, "'", "''") + "'"
	run := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	run("BEGIN")
	defer func() { c.Exec(ctx, "ROLLBACK").ReadAll() }()
	run("CREATE FUNCTION raw_text(bytea) RETURNS text AS " + quoted + ", 'test_bytea_to_text' LANGUAGE C STRICT")
	run("CREATE FUNCTION raw_bytes(text) RETURNS bytea AS " + quoted + ", 'test_text_to_bytea' LANGUAGE C STRICT")
	run("CREATE TABLE raw_values(id int PRIMARY KEY, t text)")
	run("INSERT INTO raw_values VALUES (1, 'xy' || raw_text('\\xe282')), (2, 'xy' || raw_text('\\x00') || 'z'), (3, raw_text('\\xc300') || 'z')")
	row := run("SELECT raw_bytes(t), substring(t,1,2) FROM raw_values WHERE id=1")[0].Rows[0]
	if string(row[0]) != "\\x7879e282" || string(row[1]) != "xy" {
		t.Fatalf("byte and character slices %q", row)
	}
	row = run("SELECT length(t), raw_bytes(reverse(t)) FROM raw_values WHERE id=2")[0].Rows[0]
	if string(row[0]) != "2" || string(row[1]) != "\\x7a007978" {
		t.Fatalf("embedded NUL %q", row)
	}
	row = run("SELECT length(t), raw_bytes(substr(t,1,1)) FROM raw_values WHERE id=3")[0].Rows[0]
	if string(row[0]) != "2" || string(row[1]) != "\\xc300" {
		t.Fatalf("continuation byte %q", row)
	}
	row = run("SELECT raw_bytes(regexp_replace(t,'^(.)z$','\\1')) FROM raw_values WHERE id=3")[0].Rows[0]
	if string(row[0]) != "\\xc300" {
		t.Fatalf("native capture bytes %q", row)
	}
	for _, query := range []string{
		"SELECT length(t) FROM raw_values WHERE id=1",
		"SELECT substring(t,3,1) FROM raw_values WHERE id=1",
		"SELECT reverse(t) FROM raw_values WHERE id=1",
		"SELECT ascii(raw_text('\\xf080'))",
		"SELECT convert_to(t,'UTF8') FROM raw_values WHERE id=3",
	} {
		run("SAVEPOINT invalid")
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "22021" {
			t.Fatalf("%s returned %v", query, err)
		}
		run("ROLLBACK TO invalid")
	}
}

func TestNativeTypeIO(t *testing.T) {
	lib := os.Getenv("PG_TYPE_TEST_LIBRARY")
	if lib == "" {
		t.Skip("set PG_TYPE_TEST_LIBRARY to the absolute path of PostgreSQL regress.so")
	}
	ctx, c := connect(t)
	quoted := "'" + strings.ReplaceAll(lib, "'", "''") + "'"
	run := func(sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	run("BEGIN")
	defer func() { c.Exec(ctx, "ROLLBACK").ReadAll() }()
	run("CREATE FUNCTION disk_in(cstring) RETURNS disk AS " + quoted + ", 'widget_in' LANGUAGE C IMMUTABLE STRICT")
	run("CREATE FUNCTION disk_out(disk) RETURNS cstring AS " + quoted + ", 'widget_out' LANGUAGE C IMMUTABLE STRICT")
	run("CREATE TYPE disk (INPUT=disk_in, OUTPUT=disk_out, INTERNALLENGTH=24, ALIGNMENT=double)")
	run("CREATE TABLE disks(id int, d disk)")
	data := "1\t(1,2,3)\n2\t\\N\n3\t(-1.75,0,9)\n"
	if tag, err := c.CopyFrom(ctx, strings.NewReader(data), "COPY disks FROM STDIN"); err != nil || tag.String() != "COPY 3" {
		t.Fatalf("valid input %s %v", tag, err)
	}
	validation := c.ExecParams(ctx, `SELECT pg_input_is_valid('(1,2,3)', 'disk'),
		pg_input_is_valid('{"(1,2,3)",NULL}', 'disk[]'), pg_input_is_valid('{', 'disk[]')`, nil, nil, nil, nil).Read()
	if validation.Err != nil || len(validation.Rows) != 1 || len(validation.Rows[0]) != 3 ||
		string(validation.Rows[0][0]) != "t" || string(validation.Rows[0][1]) != "t" || string(validation.Rows[0][2]) != "f" {
		t.Fatalf("native validation %+v", validation)
	}
	for _, query := range []string{
		`SELECT pg_input_is_valid('(1,2)', 'disk')`,
		`SELECT pg_input_is_valid('{NULL,"(1,2)"}', 'disk[]')`,
		`SELECT * FROM pg_input_error_info('bad', 'disk')`,
	} {
		run("SAVEPOINT validation")
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "22P02" {
			t.Fatalf("%s: expected hard input error, got %v", query, err)
		}
		run("ROLLBACK TO validation")
	}
	run("SAVEPOINT before_bad_input")
	_, err := c.CopyFrom(ctx, strings.NewReader("4\t(8,7,6)\n5\tbad\n"), "COPY disks FROM STDIN (ON_ERROR ignore)")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22P02" || !strings.Contains(pg.Where, "line 2, column d") {
		t.Fatalf("hard error %#v", err)
	}
	run("ROLLBACK TO before_bad_input")
	var out bytes.Buffer
	if _, err := c.CopyTo(ctx, &out, "COPY disks TO STDOUT"); err != nil || out.String() != data {
		t.Fatalf("output %q %v", out.String(), err)
	}
	result := c.ExecParams(ctx, "SELECT d FROM disks ORDER BY id", nil, nil, nil, nil).Read()
	if result.Err != nil || len(result.FieldDescriptions) != 1 || result.FieldDescriptions[0].DataTypeSize != 24 ||
		result.FieldDescriptions[0].DataTypeOID < 16384 || len(result.Rows) != 3 ||
		string(result.Rows[0][0]) != "(1,2,3)" || result.Rows[1][0] != nil || string(result.Rows[2][0]) != "(-1.75,0,9)" {
		t.Fatalf("native output %+v", result)
	}
	out.Reset()
	if _, err := c.CopyTo(ctx, &out, "COPY (SELECT id, d FROM disks ORDER BY id) TO STDOUT"); err != nil || out.String() != data {
		t.Fatalf("query output %q %v", out.String(), err)
	}
	for _, source := range []string{"disks", "(SELECT id, d FROM disks ORDER BY id)"} {
		out.Reset()
		_, err := c.CopyTo(ctx, &out, "COPY "+source+" TO STDOUT (FORMAT json)")
		if err != nil || out.String() != "{\"id\":1,\"d\":\"(1,2,3)\"}\n{\"id\":2,\"d\":null}\n{\"id\":3,\"d\":\"(-1.75,0,9)\"}\n" {
			t.Fatalf("json %q %v", out.String(), err)
		}
	}
}

func TestCopyDomain(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "BEGIN; CREATE DOMAIN required_pos AS int NOT NULL CHECK (value > 0); CREATE DOMAIN optional_pos AS int CHECK (value > 0); CREATE TEMP TABLE checked_input(i required_pos, v optional_pos)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	defer func() { c.Exec(ctx, "ROLLBACK").ReadAll() }()
	for _, input := range []struct{ mode, data, tag string }{
		{"ignore", "1\t3\n\\N\t7\n4\t-1\n", "COPY 1"},
		{"set_null", "5\t-5\n6\tbad\n7\t\\N\n", "COPY 3"},
	} {
		tag, err := c.CopyFrom(ctx, strings.NewReader(input.data), "COPY checked_input FROM STDIN (ON_ERROR "+input.mode+")")
		if err != nil || tag.String() != input.tag {
			t.Fatalf("%s %s %v", input.mode, tag, err)
		}
	}
	var out bytes.Buffer
	if _, err := c.CopyTo(ctx, &out, "COPY (SELECT * FROM checked_input ORDER BY i) TO STDOUT CSV"); err != nil || out.String() != "1,3\n5,\n6,\n7,\n" {
		t.Fatalf("domain values %q %v", out.String(), err)
	}
	_, err := c.CopyFrom(ctx, strings.NewReader("0\t1\n"), "COPY checked_input FROM STDIN (ON_ERROR set_null)")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "23502" || !strings.Contains(pg.Detail, "required_pos") || !strings.Contains(pg.Where, "column i") {
		t.Fatalf("domain failure %#v", err)
	}
}

func TestCopyDefaults(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE markers (i int, v text default 'fallback', w int default 7); CREATE TEMP TABLE sized (v varchar(2) default 'long', i int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, sample := range []struct{ sql, data string }{
		{"COPY markers (v,i,w) FROM STDIN (DEFAULT 'D')", "D\t1\t8\nvalue\t2\tD\n\\D\t3\t1\n"},
		{"COPY markers (i,v) FROM STDIN (FORMAT CSV, DEFAULT 'D')", "4,D\n5,\"D\"\n"},
		{"COPY sized FROM STDIN", "ok\t1\n"},
	} {
		if _, err := c.CopyFrom(ctx, strings.NewReader(sample.data), sample.sql); err != nil {
			t.Fatal(err)
		}
	}
	for _, sample := range []struct{ sql, data, code string }{
		{"COPY markers FROM STDIN (DEFAULT 'D')", "6\tx\t1\nD\ty\t2\n", "22P04"},
		{"COPY sized (i) FROM STDIN", "2\n", "22001"},
		{"COPY sized FROM STDIN (DEFAULT 'D')", "ok\t3\n", "22001"},
	} {
		_, err := c.CopyFrom(ctx, strings.NewReader(sample.data), sample.sql)
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != sample.code {
			t.Fatalf("%s: %#v", sample.sql, err)
		}
	}
	var out bytes.Buffer
	if _, err := c.CopyTo(ctx, &out, "COPY (SELECT i,v,w FROM markers ORDER BY i) TO STDOUT CSV"); err != nil || out.String() != "1,fallback,8\n2,value,7\n3,D,1\n4,fallback,7\n5,D,7\n" {
		t.Fatalf("markers %q %v", out.String(), err)
	}
}

func TestCopyErrors(t *testing.T) {
	var notices []string
	ctx, c := connectNotices(t, func(_ *pgconn.PgConn, n *pgconn.Notice) {
		notices = append(notices, n.Message)
	})
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE converted (i int, j int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	query := "COPY converted FROM STDIN (ON_ERROR ignore, REJECT_LIMIT 1)"
	tag, err := c.CopyFrom(ctx, strings.NewReader("2\t3\n\n4\t5\n"), query)
	if err != nil || tag.String() != "COPY 2" || !slices.Equal(notices, []string{"1 row was skipped due to data type incompatibility"}) {
		t.Fatalf("ignore %s %v %v", tag, err, notices)
	}
	_, err = c.CopyFrom(ctx, strings.NewReader("6\t7\nx\t1\n8\ty\n"), query)
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22P02" || pg.Message != "skipped more than REJECT_LIMIT (1) rows due to data type incompatibility" {
		t.Fatalf("limit %#v", err)
	}
	_, err = c.CopyFrom(ctx, strings.NewReader("x\t1\textra\n"), query)
	if !errors.As(err, &pg) || pg.Code != "22P04" {
		t.Fatalf("excess fields %#v", err)
	}
	tag, err = c.CopyFrom(ctx, strings.NewReader("9\ty\n"), "COPY converted FROM STDIN (ON_ERROR set_null)")
	if err != nil || tag.String() != "COPY 1" {
		t.Fatalf("set null %v %v", tag, err)
	}
	results, err := c.Exec(ctx, "SELECT i,j FROM converted ORDER BY i; SELECT count(*) FROM pg_stat_progress_copy WHERE pid=pg_backend_pid()").ReadAll()
	if err != nil || len(results) != 2 || len(results[0].Rows) != 3 || string(results[0].Rows[2][0]) != "9" || results[0].Rows[2][1] != nil || string(results[1].Rows[0][0]) != "0" {
		t.Fatalf("import results %v %v", results, err)
	}
}

func TestCopyQuery(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "BEGIN; CREATE TABLE returning_copy (id int, label text)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, out := range []struct{ sql, data, tag string }{
		{"COPY (SELECT E'a\\nb' AS value) TO STDOUT CSV HEADER", "value\n\"a\nb\"\n", "COPY 1"},
		{"COPY (SELECT id, label FROM returning_copy) TO STDOUT CSV HEADER", "id,label\n", "COPY 0"},
		{"COPY (INSERT INTO returning_copy VALUES (2,'b'),(1,'a') RETURNING label, id) TO STDOUT", "b\t2\na\t1\n", "COPY 2"},
		{"COPY (SELECT label AS val, id FROM returning_copy ORDER BY id) TO STDOUT CSV HEADER FORCE QUOTE val", "val,id\n\"a\",1\n\"b\",2\n", "COPY 2"},
		{"COPY (UPDATE returning_copy SET label = NULL WHERE id=2 RETURNING id,label) TO STDOUT", "2\t\\N\n", "COPY 1"},
		{"COPY (DELETE FROM returning_copy WHERE id=1 RETURNING label) TO STDOUT", "a\n", "COPY 1"},
	} {
		var data bytes.Buffer
		tag, err := c.CopyTo(ctx, &data, out.sql)
		if err != nil || tag.String() != out.tag || data.String() != out.data {
			t.Fatalf("%s returned %q %v %v", out.sql, data.String(), tag, err)
		}
	}
	if _, err := c.Exec(ctx, "SAVEPOINT before_export").ReadAll(); err != nil {
		t.Fatal(err)
	}
	_, err := c.CopyTo(ctx, &bytes.Buffer{}, "COPY (DELETE FROM returning_copy) TO STDOUT")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "0A000" {
		t.Fatalf("missing RETURNING returned %v", err)
	}
	results, err := c.Exec(ctx, "ROLLBACK TO before_export; SELECT id FROM returning_copy; ROLLBACK").ReadAll()
	if err != nil || len(results) != 3 || len(results[1].Rows) != 1 || string(results[1].Rows[0][0]) != "2" {
		t.Fatalf("COPY mutation returned %v %v", results, err)
	}
}

func TestCopyEnum(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "BEGIN; CREATE TYPE phase AS ENUM ('initial','in,progress','complete'); CREATE TABLE jobs (stage phase)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	if tag, err := c.CopyFrom(ctx, strings.NewReader("\"in,progress\"\n"), "COPY jobs FROM STDIN CSV"); err != nil || tag.String() != "COPY 1" {
		t.Fatalf("CSV input %v %v", tag, err)
	}
	for _, out := range []struct{ sql, data string }{
		{"COPY jobs TO STDOUT", "in,progress\n"},
		{"COPY jobs TO STDOUT CSV", "\"in,progress\"\n"},
	} {
		var data bytes.Buffer
		tag, err := c.CopyTo(ctx, &data, out.sql)
		if err != nil || tag.String() != "COPY 1" || data.String() != out.data {
			t.Fatalf("%s returned %q %v %v", out.sql, data.String(), tag, err)
		}
	}
	if _, err := c.Exec(ctx, "SAVEPOINT before_batch").ReadAll(); err != nil {
		t.Fatal(err)
	}
	_, err := c.CopyFrom(ctx, strings.NewReader("initial\nwrong\n"), "COPY jobs FROM STDIN")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22P02" || pg.Message != `invalid input value for enum phase: "wrong"` || pg.Where != `COPY jobs, line 2, column stage: "wrong"` {
		t.Fatalf("unexpected COPY error %#v", err)
	}
	results, err := c.Exec(ctx, "ROLLBACK TO before_batch; SELECT stage FROM jobs; ROLLBACK").ReadAll()
	if err != nil || len(results) != 3 || len(results[1].Rows) != 1 || string(results[1].Rows[0][0]) != "in,progress" {
		t.Fatalf("COPY rollback returned %v %v", results, err)
	}
}

// Stored tables without a usable primary key keep a hidden heap locator.
// Check the wire fields against their SQL columns for positional and named COPY.
func TestCopyHeapColumns(t *testing.T) {
	ctx, c := connect(t)
	_, err := c.Exec(ctx, "BEGIN; CREATE TABLE loads(id int, label text, present bool DEFAULT true)").ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	for _, input := range []struct{ sql, data string }{
		{"COPY loads FROM STDIN", "1\talpha\tf\n"},
		{"COPY loads(label,id) FROM STDIN WHERE id > 1", "skip\t0\nbeta\t2\n"},
	} {
		tag, err := c.CopyFrom(ctx, strings.NewReader(input.data), input.sql)
		if err != nil || tag.String() != "COPY 1" {
			t.Fatalf("%s got tag %q, err %v", input.sql, tag, err)
		}
	}
	results, err := c.Exec(ctx, "SELECT * FROM loads ORDER BY id; ROLLBACK").ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, row := range results[0].Rows {
		got = append(got, string(bytes.Join(row, []byte("|"))))
	}
	if !slices.Equal(got, []string{"1|alpha|f", "2|beta|t"}) {
		t.Fatalf("COPY returned %v", got)
	}
}

// Notices belong to the COPY command, even if a later row aborts it.
func TestCopyTriggerNotices(t *testing.T) {
	var notices []string
	ctx, c := connectNotices(t, func(_ *pgconn.PgConn, n *pgconn.Notice) {
		notices = append(notices, n.Severity+" "+n.Message)
	})
	exec := func(sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	exec(`BEGIN;
CREATE TABLE notice_input (a int);
CREATE FUNCTION announce() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE '% %', TG_WHEN,TG_LEVEL;
  IF NEW.a=3 THEN RAISE EXCEPTION 'bad row'; END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER start_load BEFORE INSERT ON notice_input FOR EACH STATEMENT EXECUTE FUNCTION announce();
CREATE TRIGGER load BEFORE INSERT ON notice_input FOR EACH ROW EXECUTE FUNCTION announce();
CREATE TRIGGER end_load AFTER INSERT ON notice_input FOR EACH STATEMENT EXECUTE FUNCTION announce();`)
	copyRows := func(data string, success bool, want ...string) {
		t.Helper()
		notices = nil
		_, err := c.CopyFrom(ctx, strings.NewReader(data), "COPY notice_input FROM STDIN")
		if (err == nil) != success || !slices.Equal(notices, want) {
			t.Fatalf("copy returned %v notices %q, want %q", err, notices, want)
		}
	}
	copyRows("1\n", true, "NOTICE BEFORE STATEMENT", "NOTICE BEFORE ROW", "NOTICE AFTER STATEMENT")
	exec("SAVEPOINT safe")
	copyRows("2\n3\n", false, "NOTICE BEFORE STATEMENT", "NOTICE BEFORE ROW", "NOTICE BEFORE ROW")
	notices = nil
	exec("ROLLBACK TO safe; SELECT 1")
	if len(notices) != 0 {
		t.Fatalf("delayed COPY notices %q", notices)
	}
	exec("SET client_min_messages = warning")
	copyRows("4\n", true)
	exec("ROLLBACK")
}

// Nested statements must preserve notice order across subtransaction rollback
// and must expose the original five-character SQLSTATE at the protocol edge.
func TestNestedTriggerErrors(t *testing.T) {
	var notices []string
	ctx, c := connectNotices(t, func(_ *pgconn.PgConn, n *pgconn.Notice) {
		notices = append(notices, n.Severity+" "+n.Code+" "+n.Message)
	})
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	exec(`BEGIN;
CREATE TABLE sender(k int);
CREATE TABLE receiver(k int);
CREATE FUNCTION receive_packet() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE WARNING 'receive %', pg_trigger_depth();
  RAISE EXCEPTION SQLSTATE 'U9999';
END;
$$;
CREATE TRIGGER receive BEFORE INSERT ON receiver FOR EACH ROW EXECUTE FUNCTION receive_packet();
CREATE FUNCTION send_packet() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE 'send %', pg_trigger_depth();
  BEGIN
    INSERT INTO receiver VALUES (NEW.k);
  EXCEPTION WHEN SQLSTATE 'U9999' THEN
    RAISE NOTICE 'caught % %', SQLSTATE,pg_trigger_depth();
  END;
  IF NEW.k=2 THEN
    INSERT INTO receiver VALUES (NEW.k);
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER send BEFORE INSERT ON sender FOR EACH ROW EXECUTE FUNCTION send_packet();
INSERT INTO sender VALUES (1);
SAVEPOINT safe;`)
	want := []string{"NOTICE 00000 send 1", "WARNING 01000 receive 2", "NOTICE 00000 caught U9999 1"}
	if !slices.Equal(notices, want) {
		t.Fatalf("caught notices %q, want %q", notices, want)
	}
	notices = nil
	_, err := c.Exec(ctx, "INSERT INTO sender VALUES (2)").ReadAll()
	report, ok := err.(*pgconn.PgError)
	if !ok || report.Code != "U9999" || report.Message != "U9999" {
		t.Fatalf("unhandled trigger error %#v", err)
	}
	const where = `PL/pgSQL function receive_packet() line 4 at RAISE
SQL statement "INSERT INTO receiver VALUES (NEW.k)"
PL/pgSQL function send_packet() line 10 at SQL statement`
	if report.Where != where {
		t.Fatalf("trigger call stack %q, want %q", report.Where, where)
	}
	want = append(want, "WARNING 01000 receive 2")
	if !slices.Equal(notices, want) {
		t.Fatalf("uncaught notices %q, want %q", notices, want)
	}
	results := exec("ROLLBACK TO safe; SELECT pg_trigger_depth(),(SELECT count(*) FROM sender),(SELECT count(*) FROM receiver)")
	row := results[1].Rows[0]
	if string(row[0]) != "0" || string(row[1]) != "1" || string(row[2]) != "0" {
		t.Fatalf("after recovery %q", row)
	}
	exec("ROLLBACK")
}

// The cursor belongs to the failing command. Each caller contributes a
// context line without replacing the innermost command or its position.
func TestNestedTriggerLocations(t *testing.T) {
	ctx, c := connect(t)
	exec := func(sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	exec(`BEGIN;
CREATE TABLE src(i int);
CREATE TABLE aux(i int);
CREATE TABLE dest(i int);
CREATE FUNCTION wrap_query() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO aux VALUES(NEW.i);
  RETURN NEW;
END;
$$;
CREATE TRIGGER bx AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION wrap_query();
CREATE FUNCTION inner_query() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
CREATE TRIGGER by_row AFTER INSERT ON aux FOR EACH ROW EXECUTE FUNCTION inner_query();`)

	const caller = `
SQL statement "INSERT INTO aux VALUES(NEW.i)"
PL/pgSQL function wrap_query() line 3 at SQL statement`
	for _, tc := range []struct {
		statement, operation, state, query string
		position                           int32
	}{
		{"INSERT INTO no_such_table VALUES(NEW.i)", "SQL statement", "42P01", "INSERT INTO no_such_table VALUES(NEW.i)", 13},
		{"INSERT INTO dest(unknown_field) VALUES(NEW.i)", "SQL statement", "42703", "INSERT INTO dest(unknown_field) VALUES(NEW.i)", 18},
		{"INSERT INTO dest VALUES(no_such_column)", "SQL statement", "42703", "INSERT INTO dest VALUES(no_such_column)", 25},
		{"PERFORM upper('效'), no_such_column FROM dest", "PERFORM", "42703", "SELECT upper('效'), no_such_column FROM dest", 20},
		{"EXECUTE 'SELECT µ FROM not_there'", "EXECUTE", "42P01", "SELECT µ FROM not_there", 15},
		{"EXECUTE 'SELECT 1 + '", "EXECUTE", "42601", "SELECT 1 + ", 12},
		{"NEW.i := no_such_column + 1", "assignment", "42703", "NEW.i := no_such_column + 1", 10},
		{"RETURN no_such_column", "RETURN", "42703", "no_such_column", 1},
		{"SELECT x INTO NEW.i FROM dest", "SQL statement", "42703", "SELECT x            FROM dest", 8},
		{"PERFORM does_not_exist(NEW.i)", "PERFORM", "42883", "SELECT does_not_exist(NEW.i)", 8},
		{"EXECUTE 'SELECT 1/0'", "EXECUTE", "22012", "SELECT 1/0", 0},
		{"INSERT INTO dest VALUES (NEW.bad)", "SQL statement", "42703", "INSERT INTO dest VALUES (NEW.bad)", 0},
		{"INSERT INTO dest SELECT new.bad FROM dest new", "SQL statement", "42703", "INSERT INTO dest SELECT new.bad FROM dest new", 0},
	} {
		exec("SAVEPOINT p")
		exec("CREATE OR REPLACE FUNCTION inner_query() RETURNS trigger LANGUAGE plpgsql AS $$\nBEGIN\n  " + tc.statement + ";\n  RETURN NEW;\nEND;\n$$;")
		_, err := c.Exec(ctx, "INSERT INTO src VALUES(0)").ReadAll()
		report, ok := err.(*pgconn.PgError)
		if !ok || report.Code != tc.state {
			t.Fatalf("%s: expected %s, got %#v", tc.statement, tc.state, err)
		}
		if tc.position == 0 && tc.state == "42703" && report.Message != `record "new" has no field "bad"` {
			t.Fatalf("unexpected record error %q", report.Message)
		}
		where := "PL/pgSQL function inner_query() line 3 at " + tc.operation + caller
		query := tc.query
		if tc.position == 0 {
			where = "SQL statement \"" + query + "\"\n" + where
			query = ""
		}
		if report.Position != 0 || report.InternalPosition != tc.position || report.InternalQuery != query || report.Where != where {
			t.Fatalf("%s: unexpected internal error fields %#v", tc.statement, report)
		}
		exec("ROLLBACK TO p")
	}
	exec("ROLLBACK")
}

// A client cancellation must interrupt the inner query and leave the same
// connection usable for ROLLBACK TO, including after a timeout in a later row.
func TestNestedTriggerCancellation(t *testing.T) {
	ctx, c := connect(t)
	monitorCtx, monitor := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	exec(`BEGIN;
CREATE TABLE delay_source(i int);
CREATE TABLE delay_target(i int);
CREATE FUNCTION delay_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO delay_target VALUES(NEW.i);
  IF NEW.i=1 THEN
    PERFORM pg_sleep(10);
  ELSE
    PERFORM pg_sleep(0.2);
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER delay BEFORE INSERT ON delay_source FOR EACH ROW EXECUTE FUNCTION delay_write();
SAVEPOINT clean;`)
	check := func(err error, why string) {
		t.Helper()
		report, ok := err.(*pgconn.PgError)
		if !ok || report.Code != "57014" || report.Message != "canceling statement due to "+why || c.TxStatus() != 'E' {
			t.Fatalf("cancellation %v, status %c", err, c.TxStatus())
		}
		if !strings.Contains(report.Where, "PL/pgSQL function delay_write()") || !strings.Contains(report.Where, "at PERFORM") {
			t.Fatalf("missing nested SQL context %q", report.Where)
		}
		results := exec("ROLLBACK TO clean; SELECT pg_trigger_depth(), (SELECT count(*) FROM delay_source), (SELECT count(*) FROM delay_target)")
		if row := results[1].Rows[0]; string(row[0]) != "0" || string(row[1]) != "0" || string(row[2]) != "0" {
			t.Fatalf("after rollback %q", row)
		}
	}
	pid := string(exec("SELECT pg_backend_pid()")[0].Rows[0][0])
	reader := c.Exec(ctx, "INSERT INTO delay_source VALUES(1)")
	until := time.Now().Add(5 * time.Second)
	for {
		status, err := monitor.Exec(monitorCtx, "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid="+pid+" AND state='active' AND wait_event='PgSleep')").ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		if string(status[0].Rows[0][0]) == "t" {
			break
		}
		if time.Now().After(until) {
			t.Fatal("trigger did not reach pg_sleep")
		}
		time.Sleep(5 * time.Millisecond)
	}
	sent := time.Now()
	if err := c.CancelRequest(ctx); err != nil {
		t.Fatal(err)
	}
	_, err := reader.ReadAll()
	if time.Since(sent) >= 5*time.Second {
		t.Fatal("CancelRequest did not interrupt the sleeping trigger")
	}
	check(err, "user request")
	exec("SET LOCAL statement_timeout='500ms'")
	_, err = c.Exec(ctx, "INSERT INTO delay_source VALUES(2),(3),(4),(5),(6)").ReadAll()
	check(err, "statement timeout")
	exec("ROLLBACK")
}

// Read the executed plan on both servers. A setting that only changes SHOW
// must fail even when all three algorithms return the same rows.
func TestJoinMethods(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, `
        begin;
        create table probe_outer(k integer, v integer);
        create table probe_inner(k integer, v integer);
        insert into probe_outer values (4,1), (null,2),(1,2),(1,8),(9,9);
        insert into probe_inner values (4,1),(null,2),(1,0),(1,3),(3,3);
    `).ReadAll(); err != nil {
		t.Fatal(err)
	}
	type node struct {
		Kind  string  `json:"Node Type"`
		Rows  float64 `json:"Actual Rows"`
		Plans []node
	}
	const explain = `explain (analyze, format json)
        select * from probe_outer a left join probe_inner b on a.k=b.k and a.v>b.v`
	for _, tc := range []struct{ settings, want string }{
		{"set local enable_nestloop=off; set local enable_mergejoin=off", "Hash Join"},
		{"set local enable_hashjoin=off; set local enable_mergejoin=on", "Merge Join"},
		{"set local enable_nestloop=on; set local enable_mergejoin=off", "Nested Loop"},
	} {
		if _, err := c.Exec(ctx, tc.settings).ReadAll(); err != nil {
			t.Fatal(err)
		}
		result, err := c.Exec(ctx, explain).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		if len(result) != 1 || len(result[0].Rows) != 1 || len(result[0].Rows[0]) != 1 {
			t.Fatalf("expected one JSON plan for %s", tc.want)
		}
		raw := result[0].Rows[0][0]
		var roots []struct{ Plan node }
		if err := json.Unmarshal(raw, &roots); err != nil || len(roots) != 1 {
			t.Fatalf("invalid plan %s (%v)", raw, err)
		}
		join := roots[0].Plan
		for len(join.Plans) == 1 {
			join = join.Plans[0]
		}
		if join.Kind != tc.want || join.Rows != 6 {
			t.Fatalf("expected %s producing 6 rows, got %s", tc.want, raw)
		}
	}
	if _, err := c.Exec(ctx, "rollback").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

// Both contenders have already read both rows and changed disjoint rows
// when the two commits race. Exactly one decision may reach durable storage.
func TestSerializableCommits(t *testing.T) {
	ctx, a := connect(t)
	_, b := connect(t)
	run := func(c *pgconn.PgConn, sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	run(a, "create table counters(k int primary key, n int); insert into counters values (1,0),(2,0)")
	defer run(a, "drop table counters")
	run(b, "set synchronous_commit=off")
	const begin = "begin isolation level serializable; select sum(n) from counters; "
	for round := 0; round < 8; round++ {
		run(a, begin+"update counters set n=n+1 where k=1")
		run(b, begin+"update counters set n=n+1 where k=2")
		start := make(chan struct{})
		errorsSeen := make(chan error, 2)
		for _, conn := range []*pgconn.PgConn{a, b} {
			go func(c *pgconn.PgConn) {
				<-start
				_, err := c.Exec(ctx, "commit").ReadAll()
				errorsSeen <- err
			}(conn)
		}
		close(start)
		failed := 0
		for _, err := range []error{<-errorsSeen, <-errorsSeen} {
			if err != nil {
				var pg *pgconn.PgError
				if !errors.As(err, &pg) || pg.Code != "40001" {
					t.Fatal(err)
				}
				failed++
			}
		}
		if failed != 1 {
			t.Fatalf("round %d had %d serialization failures", round, failed)
		}
	}
	result := a.ExecParams(ctx, "select sum(n) from counters", nil, nil, nil, nil).Read()
	if result.Err != nil || len(result.Rows) != 1 || string(result.Rows[0][0]) != "8" {
		t.Fatalf("expected exactly eight changes, got %q (%v)", result.Rows, result.Err)
	}
}

// Build fixtures/trigger_api.c against PostgreSQL 19 and install it on the
// server. The same test exercises its native ABI and the isolated host.
func TestNativeTrigger(t *testing.T) {
	lib := os.Getenv("PG_TRIGGER_TEST_LIBRARY")
	if lib == "" {
		t.Skip("set PG_TRIGGER_TEST_LIBRARY to the absolute path of the trigger fixture")
	}
	ctx, c := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	quoted := "'" + strings.ReplaceAll(lib, "'", "''") + "'"
	exec(`BEGIN;
CREATE TABLE native_rows(i integer primary key, label text, payload bytea);
CREATE FUNCTION edit_row() RETURNS trigger AS ` + quoted + ` LANGUAGE C;
CREATE FUNCTION verify_columns() RETURNS trigger LANGUAGE C AS ` + quoted + `, 'check_columns';
CREATE FUNCTION stop_row() RETURNS trigger AS ` + quoted + `, 'interrupt_row' LANGUAGE C;
CREATE TRIGGER prefix BEFORE INSERT OR UPDATE ON native_rows FOR EACH ROW EXECUTE FUNCTION edit_row('π');
CREATE TRIGGER verify_after AFTER UPDATE OF label ON native_rows FOR EACH ROW EXECUTE FUNCTION verify_columns();
CREATE TRIGGER verify_stmt BEFORE UPDATE OF label ON native_rows FOR EACH STATEMENT EXECUTE FUNCTION verify_columns();`)
	rows := exec(`INSERT INTO native_rows VALUES(1,'a','\x0002'),(2,NULL,NULL),(3,'b',NULL) RETURNING *`)[0].Rows
	if len(rows) != 2 || string(rows[0][1]) != "πa" || string(rows[0][2]) != `\x0002` || string(rows[1][0]) != "3" || rows[1][2] != nil {
		t.Fatalf("rewritten and suppressed rows %q", rows)
	}
	exec("UPDATE native_rows SET label=label||'!'; UPDATE native_rows SET label='x' WHERE i=0")
	row := exec("SELECT label,payload FROM native_rows WHERE i=1")[0].Rows[0]
	if string(row[0]) != "ππa!" || string(row[1]) != `\x0002` {
		t.Fatalf("updated row %q", row)
	}
	// Exceed a typical socket buffer in each direction.
	row = exec("INSERT INTO native_rows VALUES(4,repeat('ñ',200000),NULL) RETURNING length(label),octet_length(label)")[0].Rows[0]
	if string(row[0]) != "200001" || string(row[1]) != "400002" {
		t.Fatalf("large row %q", row)
	}

	exec("SAVEPOINT clean")
	fail := func(err error, code string) {
		t.Helper()
		report, ok := err.(*pgconn.PgError)
		if !ok || report.Code != code || c.TxStatus() != 'E' {
			t.Fatalf("wanted %s in an aborted transaction, got %v, status %c", code, err, c.TxStatus())
		}
		row := exec("ROLLBACK TO clean; SELECT pg_trigger_depth(),count(*) FROM native_rows")[1].Rows[0]
		if string(row[0]) != "0" || string(row[1]) != "3" {
			t.Fatalf("after rollback %q", row)
		}
	}
	install := func(mode string) {
		t.Helper()
		exec("CREATE TRIGGER interrupt AFTER INSERT ON native_rows FOR EACH ROW EXECUTE FUNCTION stop_row('" + mode + "')")
	}
	const insert = "INSERT INTO native_rows VALUES(5,'failed',NULL)"
	for _, tc := range []struct{ mode, state string }{{"raise", "23514"}, {"sql_null", "39P01"}, {"wait", "57014"}} {
		install(tc.mode)
		if tc.mode == "wait" {
			exec("SET LOCAL statement_timeout='200ms'")
		}
		start := time.Now()
		_, err := c.Exec(ctx, insert).ReadAll()
		fail(err, tc.state)
		if tc.mode == "wait" && time.Since(start) >= 4*time.Second {
			t.Fatal("statement timeout did not interrupt the host")
		}
	}
	install("wait")
	reader := c.Exec(ctx, insert)
	time.Sleep(150 * time.Millisecond)
	start := time.Now()
	if err := c.CancelRequest(ctx); err != nil {
		t.Fatal(err)
	}
	_, err := reader.ReadAll()
	fail(err, "57014")
	if time.Since(start) >= 4*time.Second {
		t.Fatal("CancelRequest did not interrupt the host")
	}

	if os.Getenv("PG_TRIGGER_TEST_ISOLATED") == "1" {
		// An unapproved entry point in an installed library cannot be invoked.
		_, err := c.Exec(ctx, "CREATE FUNCTION denied() RETURNS trigger LANGUAGE C AS "+quoted+",'not_approved'").ReadAll()
		fail(err, "42501")
		install("stop_host")
		_, err = c.Exec(ctx, insert).ReadAll()
		fail(err, "38000")
	}
	exec("ROLLBACK")
}

func TestNativeScalar(t *testing.T) {
	lib := os.Getenv("PG_SCALAR_TEST_LIBRARY")
	if lib == "" {
		t.Skip("set PG_SCALAR_TEST_LIBRARY to the absolute path of the V1 fixture")
	}
	ctx, c := connect(t)
	quoted := "'" + strings.ReplaceAll(lib, "'", "''") + "'"
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	exec(`BEGIN;
CREATE FUNCTION native_id(anyelement) RETURNS anyelement AS ` + quoted + `, 'checked_identity'
    LANGUAGE C STRICT IMMUTABLE PARALLEL SAFE;
CREATE FUNCTION optional_add(int,int) RETURNS int LANGUAGE C AS ` + quoted)
	row := exec("SELECT prosrc, probin, proparallel FROM pg_proc WHERE oid='native_id(anyelement)'::regprocedure")[0].Rows[0]
	if string(row[0]) != "checked_identity" || string(row[1]) != lib || string(row[2]) != "s" {
		t.Fatalf("catalog metadata %q", row)
	}
	row = exec(`SELECT native_id(-42),native_id('树'::text),native_id(NULL::bigint),
                       optional_add(5,-7),optional_add(NULL,3),optional_add(NULL,NULL)`)[0].Rows[0]
	if string(row[0]) != "-42" || string(row[1]) != "树" || row[2] != nil || string(row[3]) != "-2" || string(row[4]) != "3" || row[5] != nil {
		t.Fatalf("scalar results %q", row)
	}
	row = exec(`SELECT native_id('[0:1][2:3]={{-2147483648,NULL},{0,2147483647}}'::int[]),
                       native_id('{}'::int[]), native_id(NULL::int[])`)[0].Rows[0]
	if string(row[0]) != "[0:1][2:3]={{-2147483648,NULL},{0,2147483647}}" || string(row[1]) != "{}" || row[2] != nil {
		t.Fatalf("integer array results %q", row)
	}
	exec("CREATE FUNCTION implicit_relabel(oid,oid) RETURNS boolean LANGUAGE C STRICT AS " + quoted)
	exec("CREATE DOMAIN native_domain AS integer")
	row = exec(`SELECT implicit_relabel(23,20),implicit_relabel(1043,25),
                       implicit_relabel(1007,2277),implicit_relabel(23,2277),
                       implicit_relabel('native_domain'::regtype::oid,23),
                       implicit_relabel(23,'native_domain'::regtype::oid)`)[0].Rows[0]
	if string(bytes.Join(row, nil)) != "fttftf" {
		t.Fatalf("binary coercion with domain and array arguments %q", row)
	}
	exec("SAVEPOINT clean")
	fail := func(sql, code string) {
		t.Helper()
		_, err := c.Exec(ctx, sql).ReadAll()
		report, ok := err.(*pgconn.PgError)
		if !ok || report.Code != code || c.TxStatus() != 'E' {
			t.Fatalf("wanted %s in an aborted transaction, got %v, status %c", code, err, c.TxStatus())
		}
		exec("ROLLBACK TO clean")
	}
	fail("SELECT optional_add(2147483647,1)", "22003")
	fail("SELECT native_id('unknown')", "42804")
	if os.Getenv("PG_TRIGGER_TEST_ISOLATED") == "1" {
		fail("CREATE FUNCTION bad(int,int) RETURNS text LANGUAGE C AS "+quoted+",'optional_add'", "42501")
		fail("CREATE FUNCTION bad(int,int) RETURNS int LANGUAGE C STRICT AS "+quoted+",'optional_add'", "42501")
		fail("CREATE FUNCTION bad() RETURNS int LANGUAGE C AS "+quoted+",'edit_row'", "42501")
		fail("CREATE FUNCTION bad() RETURNS trigger LANGUAGE C AS "+quoted+",'optional_add'", "42501")
	}
	exec("ROLLBACK")
}

func TestDateEpochs(t *testing.T) {
	ctx, c := connect(t)
	const dateOID = 1082
	for _, tc := range []struct {
		label string
		days  int32
	}{
		{"0001-01-01 BC", -730485},
		{"0044-12-31 BC", -745826},
		{"1970-01-01 AD", -10957},
		{"2000-01-01 AD", 0},
		{"2000-02-29 AD", 59},
		{"12000-03-01 AD", 3652485},
	} {
		want := binary.BigEndian.AppendUint32(nil, uint32(tc.days))
		sql := "SELECT to_date($1,'YYYY-MM-DD BC'),$2"
		got := c.ExecParams(ctx, sql, [][]byte{[]byte(tc.label), want}, []uint32{25, dateOID}, []int16{0, 1}, []int16{1}).Read()
		if got.Err != nil || len(got.Rows) != 1 || len(got.Rows[0]) != 2 {
			t.Fatalf("date %q returned %x, error %v", tc.label, got.Rows, got.Err)
		}
		for i, value := range got.Rows[0] {
			if got.FieldDescriptions[i].DataTypeOID != dateOID || !bytes.Equal(value, want) {
				t.Fatalf("date %q column %d expected %x, got %x", tc.label, i, want, value)
			}
		}
	}
}

func TestTimestampEpochs(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "SET TIME ZONE 'UTC'; SET DateStyle TO ISO").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		micros int64
		wall   string
		zoned  string
	}{
		{-211813488000000000, "4714-11-24 00:00:00 BC", "4714-11-24 00:00:00+00 BC"},
		{-946684800000000, "1970-01-01 00:00:00", "1970-01-01 00:00:00+00"},
		{-1, "1999-12-31 23:59:59.999999", "1999-12-31 23:59:59.999999+00"},
		{0, "2000-01-01 00:00:00", "2000-01-01 00:00:00+00"},
		{9223371331199999999, "294276-12-31 23:59:59.999999", "294276-12-31 23:59:59.999999+00"},
		{1<<63 - 1, "infinity", "infinity"},
		{-1 << 63, "-infinity", "-infinity"},
	} {
		raw := binary.BigEndian.AppendUint64(nil, uint64(tc.micros))
		got := c.ExecParams(ctx, "SELECT $1, $2, $1, $2", [][]byte{raw, raw}, []uint32{1114, 1184}, []int16{1}, []int16{1, 1, 0, 0}).Read()
		if got.Err != nil || len(got.Rows) != 1 || len(got.Rows[0]) != 4 {
			t.Fatalf("timestamp %d returned %x, error %v", tc.micros, got.Rows, got.Err)
		}
		for i, want := range [][]byte{raw, raw, []byte(tc.wall), []byte(tc.zoned)} {
			if !bytes.Equal(got.Rows[0][i], want) {
				t.Fatalf("timestamp %d column %d expected %q, got %q", tc.micros, i, want, got.Rows[0][i])
			}
		}
	}
}

func TestLineBinary(t *testing.T) {
	ctx, c := connect(t)
	const lineOID = 628
	call := func(data []byte) *pgconn.Result {
		return c.ExecParams(ctx, "SELECT $1::line", [][]byte{data}, []uint32{lineOID}, []int16{1}, []int16{1}).Read()
	}
	var data bytes.Buffer
	if err := binary.Write(&data, binary.BigEndian, [3]float64{2.5, -3.25, 100}); err != nil {
		t.Fatal(err)
	}
	got := call(data.Bytes())
	if got.Err != nil || len(got.Rows) != 1 || !bytes.Equal(got.Rows[0][0], data.Bytes()) {
		t.Fatalf("binary line result %x, error %v", got.Rows, got.Err)
	}
	bad := call(make([]byte, 24))
	var report *pgconn.PgError
	if !errors.As(bad.Err, &report) || report.Code != "22P03" {
		t.Fatalf("zero coefficients returned %v", bad.Err)
	}
}

func TestMacBinary(t *testing.T) {
	ctx, c := connect(t)
	short := []byte{0, 1, 2, 253, 254, 255}
	long := []byte{0, 1, 2, 255, 254, 253, 254, 255}
	for _, tc := range []struct {
		oid         uint32
		name        string
		input, want []byte
	}{
		{829, "macaddr", short, short},
		{774, "macaddr8", long, long},
		{774, "macaddr8", short, long},
	} {
		got := c.ExecParams(ctx, "SELECT $1::"+tc.name, [][]byte{tc.input}, []uint32{tc.oid}, []int16{1}, []int16{1}).Read()
		if got.Err != nil || len(got.Rows) != 1 || !bytes.Equal(got.Rows[0][0], tc.want) {
			t.Fatalf("binary %s for %x returned %x, error %v", tc.name, tc.input, got.Rows, got.Err)
		}
	}
}

func TestUnsignedIdentifiers(t *testing.T) {
	ctx, c := connect(t)
	for _, oid := range []uint32{5069, 6437} {
		for _, n := range []uint64{0, 1, 1 << 63, ^uint64(0)} {
			want := binary.BigEndian.AppendUint64(nil, n)
			got := c.ExecParams(ctx, "SELECT $1", [][]byte{want}, []uint32{oid}, []int16{1}, []int16{1}).Read()
			if got.Err != nil || len(got.Rows) != 1 || got.FieldDescriptions[0].DataTypeOID != oid || !bytes.Equal(got.Rows[0][0], want) {
				t.Fatalf("identifier OID %d for %d returned %x, error %v", oid, n, got.Rows, got.Err)
			}
		}
		got := c.ExecParams(ctx, "SELECT $1", [][]byte{[]byte("0xffffffffffffffff")}, []uint32{oid}, []int16{0}, []int16{0}).Read()
		if got.Err != nil || len(got.Rows) != 1 || string(got.Rows[0][0]) != "18446744073709551615" {
			t.Fatalf("identifier OID %d text result %q, error %v", oid, got.Rows, got.Err)
		}
	}
}

func TestOperatorPositions(t *testing.T) {
	ctx, c := connect(t)
	for _, tc := range []struct {
		sql, token, state string
	}{
		{"SELECT 123 /* gap */ || 2.5", "||", "42883"},
		{"SELECT '1'::xid /* gap */   >= '2'::xid", ">=", "42883"},
		{"SELECT 1::oid8 /* gap */   ::oid", "::oid", "42846"},
		{"SELECT 'x'::xid8", "'x'", "22P02"},
	} {
		var report *pgconn.PgError
		_, err := c.Exec(ctx, tc.sql).ReadAll()
		want := int32(strings.LastIndex(tc.sql, tc.token) + 1)
		if !errors.As(err, &report) || report.Code != tc.state || report.Position != want {
			t.Fatalf("%s expected %s at %d, got %#v", tc.sql, tc.state, want, report)
		}
	}
}

func TestHiddenRelation(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "CREATE TEMP TABLE probe_alias(id int)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, sql := range []string{
		"DELETE FROM probe_alias AS p WHERE probe_alias.id = 0",
		"UPDATE probe_alias p SET id = 1 WHERE probe_alias.id = 0",
		"SELECT probe_alias.id FROM probe_alias p",
	} {
		var report *pgconn.PgError
		_, err := c.Exec(ctx, sql).ReadAll()
		if !errors.As(err, &report) || report.Code != "42P01" || report.Position != int32(strings.Index(sql, "probe_alias.id")+1) ||
			report.Hint != `Perhaps you meant to reference the table alias "p".` {
			t.Fatalf("%s returned %#v", sql, report)
		}
	}
	if _, err := c.Exec(ctx, "SELECT id FROM probe_alias WHERE EXISTS (SELECT 1 FROM probe_alias p WHERE p.id = probe_alias.id)").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

func TestSortReferences(t *testing.T) {
	ctx, c := connect(t)
	for _, tc := range []struct {
		sql, state, token string
	}{
		{"SELECT 1 GROUP BY 4", "42P10", "4"},
		{"SELECT 1 ORDER BY 2", "42P10", "2"},
		{"SELECT count(*) FROM (VALUES(1)) r(b), (VALUES(2)) s(b) GROUP BY b ORDER BY b", "42702", "b"},
	} {
		_, err := c.Exec(ctx, tc.sql).ReadAll()
		var report *pgconn.PgError
		if !errors.As(err, &report) || report.Code != tc.state || report.Position != int32(strings.LastIndex(tc.sql, tc.token)+1) {
			t.Fatalf("%s returned %#v", tc.sql, report)
		}
	}
}

func TestNumericSpecial(t *testing.T) {
	ctx, c := connect(t)
	const numericOID = 1700
	for _, tc := range []struct {
		text string
		sign uint16
	}{
		{"NaN", 0xc000},
		{"Infinity", 0xd000},
		{"-Infinity", 0xf000},
	} {
		want := make([]byte, 8)
		binary.BigEndian.PutUint16(want[4:], tc.sign)
		if tc.text != "NaN" {
			binary.BigEndian.PutUint16(want[6:], 32)
		}
		got := c.ExecParams(ctx, "SELECT $1::numeric, $2::text", [][]byte{[]byte(tc.text), want},
			[]uint32{numericOID, numericOID}, []int16{0, 1}, []int16{1, 0}).Read()
		if got.Err != nil || len(got.Rows) != 1 || len(got.Rows[0]) != 2 ||
			got.FieldDescriptions[0].DataTypeOID != numericOID ||
			!bytes.Equal(got.Rows[0][0], want) || string(got.Rows[0][1]) != tc.text {
			t.Fatalf("numeric %q expected %x, got %x, error %v", tc.text, want, got.Rows, got.Err)
		}
	}
}

func TestBitStrings(t *testing.T) {
	ctx, c := connect(t)
	for _, oid := range []uint32{1560, 1562} {
		for _, tc := range []struct {
			text   string
			packed []byte
		}{
			{"", nil}, {"1", []byte{0x80}}, {"0101011", []byte{0x56}},
			{"00001111", []byte{0x0f}}, {"101100001", []byte{0xb0, 0x80}},
		} {
			want := binary.BigEndian.AppendUint32(nil, uint32(len(tc.text)))
			want = append(want, tc.packed...)
			got := c.ExecParams(ctx, "SELECT $1, $2", [][]byte{[]byte(tc.text), want}, []uint32{oid, oid}, []int16{0, 1}, []int16{1, 0}).Read()
			if got.Err != nil || len(got.Rows) != 1 || len(got.Rows[0]) != 2 ||
				got.FieldDescriptions[0].DataTypeOID != oid || got.Rows[0][1] == nil ||
				!bytes.Equal(got.Rows[0][0], want) || string(got.Rows[0][1]) != tc.text {
				t.Fatalf("type %d bits %q expected %x, got %x, error %v", oid, tc.text, want, got.Rows, got.Err)
			}
		}
	}
}

func TestEnumArrayBinary(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "BEGIN; CREATE TYPE activity AS ENUM ('idle','in,use')").ReadAll(); err != nil {
		t.Fatal(err)
	}
	defer func() { _, _ = c.Exec(ctx, "ROLLBACK").ReadAll() }()
	meta := c.ExecParams(ctx, "SELECT oid,typarray FROM pg_type WHERE typname='activity'", nil, nil, nil, []int16{1}).Read()
	if meta.Err != nil || len(meta.Rows) != 1 || len(meta.Rows[0][0]) != 4 || len(meta.Rows[0][1]) != 4 {
		t.Fatalf("enum metadata %v, error %v", meta.Rows, meta.Err)
	}
	elem := binary.BigEndian.Uint32(meta.Rows[0][0])
	array := binary.BigEndian.Uint32(meta.Rows[0][1])
	got := c.ExecParams(ctx, `SELECT '[0:2]={idle,NULL,"in,use"}'::activity[]`, nil, nil, nil, []int16{1}).Read()
	var want bytes.Buffer
	for _, x := range []any{[]uint32{1, 1, elem, 3, 0, 4}, []byte("idle"), []int32{-1, 6}, []byte("in,use")} {
		if err := binary.Write(&want, binary.BigEndian, x); err != nil {
			t.Fatal(err)
		}
	}
	if got.Err != nil || len(got.Rows) != 1 || got.FieldDescriptions[0].DataTypeOID != array || !bytes.Equal(got.Rows[0][0], want.Bytes()) {
		t.Fatalf("binary enum array %x, want %x, error %v", got.Rows, want.Bytes(), got.Err)
	}
}

func TestScalarReturnContext(t *testing.T) {
	ctx, c := connect(t)
	_, err := c.Exec(ctx, `BEGIN;
CREATE FUNCTION test_quotient(x float8) RETURNS float8 LANGUAGE plpgsql AS $$
BEGIN
  RETURN 8/x;
END
$$;
CREATE FUNCTION outer_quotient() RETURNS void LANGUAGE plpgsql AS $$
BEGIN
  PERFORM test_quotient(0.0);
END
$$;`).ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	_, err = c.Exec(ctx, "SELECT outer_quotient()").ReadAll()
	report, ok := err.(*pgconn.PgError)
	const want = `PL/pgSQL function test_quotient(double precision) line 3 at RETURN
SQL statement "SELECT test_quotient(0.0)"
PL/pgSQL function outer_quotient() line 3 at PERFORM`
	if !ok || report.Code != "22012" || report.Where != want {
		t.Fatalf("expected nested RETURN context, got %#v", err)
	}
	if _, err := c.Exec(ctx, "ROLLBACK").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

func TestSnapshotTransfer(t *testing.T) {
	ctx, writer := connect(t)
	_, reader := connect(t)
	exec := func(c *pgconn.PgConn, sql string) []*pgconn.Result {
		t.Helper()
		rs, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatalf("%s: %v", sql, err)
		}
		return rs
	}
	reject := func(c *pgconn.PgConn, sql, code string) {
		t.Helper()
		_, err := c.Exec(ctx, sql).ReadAll()
		if report, ok := err.(*pgconn.PgError); !ok || report.Code != code {
			t.Fatalf("%s: expected %s, got %v", sql, code, err)
		}
		exec(c, "ROLLBACK")
	}
	transfer := func() string {
		t.Helper()
		id := string(exec(writer, "SELECT pg_export_snapshot()")[0].Rows[0][0])
		if id == "" || strings.ContainsAny(id, "'\\") {
			t.Fatalf("snapshot identifier %q", id)
		}
		return "SET TRANSACTION SNAPSHOT '" + id + "'"
	}
	exec(writer, "CREATE TABLE transfer_rows(k int)")
	t.Cleanup(func() {
		reader.Exec(ctx, "ROLLBACK").ReadAll()
		writer.Exec(ctx, "ROLLBACK; DROP TABLE transfer_rows").ReadAll()
	})
	exec(writer, "INSERT INTO transfer_rows VALUES (1)")
	exec(writer, "BEGIN; INSERT INTO transfer_rows VALUES (2)")
	first := transfer()
	exec(reader, "INSERT INTO transfer_rows VALUES (3)")
	second := transfer()
	if second == first {
		t.Fatal("reused snapshot identifier")
	}
	exec(reader, "BEGIN ISOLATION LEVEL SERIALIZABLE")
	reject(reader, first, "0A000")
	exec(reader, "BEGIN ISOLATION LEVEL REPEATABLE READ")
	exec(reader, second)
	if got := string(exec(reader, "SELECT sum(k) FROM transfer_rows")[0].Rows[0][0]); got != "4" {
		t.Fatalf("second snapshot sum %q", got)
	}
	exec(reader, "COMMIT; BEGIN ISOLATION LEVEL REPEATABLE READ")
	exec(reader, first)
	exec(writer, "COMMIT")
	exec(reader, "INSERT INTO transfer_rows VALUES (5)")
	if got := string(exec(reader, "SELECT sum(k) FROM transfer_rows")[0].Rows[0][0]); got != "6" {
		t.Fatalf("first snapshot plus local writes %q", got)
	}
	exec(reader, "ROLLBACK; BEGIN ISOLATION LEVEL REPEATABLE READ")
	reject(reader, first, "42704")
	exec(writer, "BEGIN READ ONLY")
	expired := transfer()
	exec(writer, "COMMIT")
	exec(reader, "BEGIN ISOLATION LEVEL REPEATABLE READ")
	reject(reader, expired, "42704")
	exec(writer, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY")
	serial := transfer()
	exec(reader, "BEGIN ISOLATION LEVEL SERIALIZABLE")
	reject(reader, serial, "0A000")
	exec(reader, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY")
	exec(reader, serial)
	exec(writer, "ROLLBACK")
	if got := string(exec(reader, "SELECT sum(k) FROM transfer_rows")[0].Rows[0][0]); got != "6" {
		t.Fatalf("imported serializable snapshot sum %q", got)
	}
	exec(reader, "COMMIT")
}

func TestPartitionErrorDetails(t *testing.T) {
	ctx, c := connect(t)
	run := func(sql string) {
		t.Helper()
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatalf("%s: %v", sql, err)
		}
	}
	check := func(sql, detail string) {
		t.Helper()
		run("SAVEPOINT before_insert")
		_, err := c.Exec(ctx, sql).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "23514" || pg.Detail != detail {
			t.Fatalf("%s: wanted 23514 detail %q, got %#v", sql, detail, err)
		}
		run("ROLLBACK TO before_insert; RELEASE before_insert")
	}
	run("BEGIN")
	defer func() { _, _ = c.Exec(ctx, "ROLLBACK").ReadAll() }()
	run("CREATE TABLE slots(k int,bucket int) PARTITION BY LIST ((k+0))")
	run("CREATE TABLE bands PARTITION OF slots FOR VALUES IN (1) PARTITION BY RANGE(bucket)")
	run("CREATE ROLE app_writer")
	run("GRANT INSERT ON slots TO app_writer; GRANT SELECT(k) ON bands TO app_writer")
	run("SET ROLE app_writer")
	check("INSERT INTO slots VALUES(1,42)", "")
	check("INSERT INTO slots VALUES(2,43)", "")
	run("RESET ROLE; GRANT SELECT(bucket) ON bands TO app_writer; GRANT SELECT(k) ON slots TO app_writer")
	run("SET ROLE app_writer")
	check("INSERT INTO slots VALUES(1,42)", "Partition key of the failing row contains (bucket) = (42).")
	check("INSERT INTO slots VALUES(2,43)", "")
	run("RESET ROLE; GRANT SELECT ON slots TO app_writer; SET ROLE app_writer")
	check("INSERT INTO slots VALUES(2,44)", "Partition key of the failing row contains ((k + 0)) = (2).")
	run("RESET ROLE")
	run("CREATE TABLE event_log(k int) PARTITION BY LIST(k)")
	run("CREATE TABLE event_first PARTITION OF event_log FOR VALUES IN (1)")
	run("CREATE TABLE event_second PARTITION OF event_log FOR VALUES IN (2)")
	run("CREATE FUNCTION change_key() RETURNS trigger AS $$BEGIN NEW.k := 2; RETURN NEW; END$$ LANGUAGE plpgsql")
	run("CREATE TRIGGER change_key BEFORE INSERT ON event_first FOR EACH ROW EXECUTE FUNCTION change_key()")
	check("INSERT INTO event_log VALUES(1)", "Failing row contains (2).")
}

func TestRejectedRulePreservesDeleteReturning(t *testing.T) {
	var notices []string
	ctx, c := connectNotices(t, func(_ *pgconn.PgConn, n *pgconn.Notice) {
		notices = append(notices, n.Message)
	})
	if _, err := c.Exec(ctx, `BEGIN;
CREATE TEMP TABLE retained(key_id int primary key, v int);
INSERT INTO retained VALUES(1,3);
CREATE FUNCTION on_rewrite() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'action %',TG_OP; RETURN NULL; END;
$$;
CREATE TRIGGER on_del AFTER DELETE ON retained FOR EACH STATEMENT EXECUTE FUNCTION on_rewrite();
CREATE TRIGGER on_update AFTER UPDATE OF v ON retained FOR EACH STATEMENT EXECUTE FUNCTION on_rewrite();
CREATE TRIGGER on_key AFTER UPDATE OF key_id ON retained FOR EACH STATEMENT EXECUTE FUNCTION on_rewrite();`).ReadAll(); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Exec(ctx, "SAVEPOINT before_rule").ReadAll(); err != nil {
		t.Fatal(err)
	}
	_, err := c.Exec(ctx, `CREATE RULE update_it AS ON DELETE TO retained DO INSTEAD
  UPDATE retained SET v=old.v+5 WHERE key_id=old.key_id RETURNING *;`).ReadAll()
	var pgErr *pgconn.PgError
	if !errors.As(err, &pgErr) || pgErr.Code != "0A000" {
		t.Fatalf("expected unsupported CREATE RULE, got %v", err)
	}
	if _, err := c.Exec(ctx, "ROLLBACK TO before_rule").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, key := range []string{"1", "5"} {
		notices = nil
		results, err := c.Exec(ctx, "DELETE FROM retained WHERE key_id="+key+" RETURNING old.v,new.v").ReadAll()
		if err != nil || len(results) != 1 {
			t.Fatalf("key %s got %d results, error %v", key, len(results), err)
		}
		r := results[0]
		want := "DELETE 0"
		if key == "1" {
			want = "DELETE 1"
		}
		if r.CommandTag.String() != want || !slices.Equal(notices, []string{"action DELETE"}) {
			t.Fatalf("key %s got %s, notices %q", key, r.CommandTag, notices)
		}
		if key == "1" {
			if len(r.Rows) != 1 || len(r.Rows[0]) != 2 || string(r.Rows[0][0]) != "3" || r.Rows[0][1] != nil {
				t.Fatalf("unexpected delete images %q", r.Rows)
			}
		} else if len(r.Rows) != 0 {
			t.Fatalf("unexpected rows for missing key %q", r.Rows)
		}
	}
	if _, err := c.Exec(ctx, "ROLLBACK").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

func TestByteaArrayBinary(t *testing.T) {
	ctx, c := connect(t)
	var want bytes.Buffer
	for _, value := range []any{[]int32{1, 1, 17, 4, 1, 2}, []byte{0, 255}, []int32{-1, 0, 1}, byte(92)} {
		if err := binary.Write(&want, binary.BigEndian, value); err != nil {
			t.Fatal(err)
		}
	}
	for _, q := range []string{
		"SELECT $1::bytea[]",
		"SELECT array_agg(v ORDER BY n) FROM (VALUES (1,decode('00ff','hex')), (2,NULL), (3,decode('','hex')), (4,decode('5c','hex'))) s(n,v)",
	} {
		var inputs [][]byte
		var oids []uint32
		var formats []int16
		if strings.Contains(q, "$1") {
			inputs, oids, formats = [][]byte{want.Bytes()}, []uint32{1001}, []int16{1}
		}
		got := c.ExecParams(ctx, q, inputs, oids, formats, []int16{1}).Read()
		if got.Err != nil || len(got.Rows) != 1 || len(got.FieldDescriptions) != 1 ||
			got.FieldDescriptions[0].DataTypeOID != 1001 || !bytes.Equal(got.Rows[0][0], want.Bytes()) {
			t.Fatalf("%s returned %x, want %x, error %v", q, got.Rows, want.Bytes(), got.Err)
		}
	}
}

func TestBinaryCopy(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "create temp table binary_rows (k int, v text, b bytea)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	// One tuple with an integer, a NULL and two arbitrary octets.
	payload := []byte("PGCOPY\n\xff\r\n\x00\x00\x00\x00\x00\x00\x00\x00\x00" +
		"\x00\x03\x00\x00\x00\x04\x00\x00\x00\x2a\xff\xff\xff\xff\x00\x00\x00\x02\x00\xff\xff\xff")
	const load = "copy binary binary_rows from stdin"
	tag, err := c.CopyFrom(ctx, bytes.NewReader(payload), load)
	if err != nil || tag.String() != "COPY 1" {
		t.Fatalf("load %v %v", tag, err)
	}
	// Fail after the first tuple and prove the statement rolled it back.
	for _, bad := range [][]byte{append(bytes.Clone(payload[:len(payload)-2]), 0, 2), append(bytes.Clone(payload), 0)} {
		_, err = c.CopyFrom(ctx, bytes.NewReader(bad), load)
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "22P04" {
			t.Fatalf("invalid trailer %v", err)
		}
	}
	for _, sql := range []string{"copy binary binary_rows to stdout", "copy (select k,v,b from binary_rows) to stdout (format binary)"} {
		var data bytes.Buffer
		tag, err = c.CopyTo(ctx, &data, sql)
		if err != nil || tag.String() != "COPY 1" || !bytes.Equal(data.Bytes(), payload) {
			t.Fatalf("round trip %s: %x %v %v", sql, data.Bytes(), tag, err)
		}
	}
}

func TestBinaryCopyClientEncoding(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "create temp table encoded_rows(v text, b bytea, n text); set client_encoding='LATIN1'").ReadAll(); err != nil {
		t.Fatal(err)
	}
	// PostgreSQL 19 binary frame for é, two raw octets and a null.
	frame := []byte("PGCOPY\n\xff\r\n\x00\x00\x00\x00\x00\x00\x00\x00\x00" +
		"\x00\x03\x00\x00\x00\x01\xe9\x00\x00\x00\x02\x00\xff\xff\xff\xff\xff\xff\xff")
	tag, err := c.CopyFrom(ctx, bytes.NewReader(frame), "copy encoded_rows from stdin (format binary)")
	if err != nil || tag.String() != "COPY 1" {
		t.Fatalf("load %v %v", tag, err)
	}
	for _, sql := range []string{"copy encoded_rows to stdout (format binary)", "copy (select * from encoded_rows) to stdout (format binary, encoding 'UTF8')"} {
		var data bytes.Buffer
		tag, err = c.CopyTo(ctx, &data, sql)
		if err != nil || tag.String() != "COPY 1" || !bytes.Equal(data.Bytes(), frame) {
			t.Fatalf("export %s: %x %v %v", sql, data.Bytes(), tag, err)
		}
	}
	if _, err := c.Exec(ctx, "set client_encoding='UTF8'").ReadAll(); err != nil {
		t.Fatal(err)
	}
	rows, err := c.Exec(ctx, "select v from encoded_rows").ReadAll()
	if err != nil || len(rows) != 1 || len(rows[0].Rows) != 1 || string(rows[0].Rows[0][0]) != "é" {
		t.Fatalf("decoded row %v %v", rows, err)
	}
	if _, err := c.Exec(ctx, "insert into encoded_rows(v) values ('€'); set client_encoding='LATIN1'").ReadAll(); err != nil {
		t.Fatal(err)
	}
	var out bytes.Buffer
	_, err = c.CopyTo(ctx, &out, "copy encoded_rows to stdout (format binary)")
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "22P05" {
		t.Fatalf("unrepresentable character: %v", err)
	}
	if _, err := c.Exec(ctx, "select 1").ReadAll(); err != nil {
		t.Fatal(err)
	}
}

func TestDescribeExecute(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "create temp table events(k integer); prepare add_event(int) as insert into events values ($1) returning k as event_id").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, check := range []struct {
		query string
		name  string
		oid   uint32
	}{
		{"execute add_event(42)", "event_id", pgtype.Int4OID},
		{"explain execute add_event(42)", "QUERY PLAN", pgtype.TextOID},
		{"explain (format json) execute add_event(42)", "QUERY PLAN", pgtype.JSONOID},
	} {
		stmt, err := c.Prepare(ctx, "", check.query, nil)
		if err != nil {
			t.Fatal(err)
		}
		if len(stmt.Fields) != 1 || stmt.Fields[0].Name != check.name || stmt.Fields[0].DataTypeOID != check.oid {
			t.Fatalf("%s: unexpected fields %v", check.query, stmt.Fields)
		}
	}
	result, err := c.Exec(ctx, "select count(*) from events").ReadAll()
	if err != nil || string(result[0].Rows[0][0]) != "0" {
		t.Fatalf("Describe modified events: %v %v", result, err)
	}
}

func TestDiscardAll(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Prepare(ctx, "before_reset", "select 1", nil); err != nil {
		t.Fatal(err)
	}
	for _, command := range []string{"DISCARD TEMP", "DISCARD ALL"} {
		result, err := c.Exec(ctx, command).ReadAll()
		if err != nil || len(result) != 1 || result[0].CommandTag.String() != command {
			t.Fatalf("%s: %v %v", command, result, err)
		}
		_, err = c.ExecPrepared(ctx, "before_reset", nil, nil, nil).Close()
		if command == "DISCARD TEMP" {
			if err != nil {
				t.Fatal(err)
			}
		} else {
			var pg *pgconn.PgError
			if !errors.As(err, &pg) || pg.Code != "26000" {
				t.Fatalf("expected missing prepared statement after DISCARD ALL, got %v", err)
			}
		}
	}
	if _, err := c.Prepare(ctx, "before_reset", "select 2", nil); err != nil {
		t.Fatal(err)
	}
}

func TestBinaryCursor(t *testing.T) {
	ctx, c := connect(t)
	for _, sql := range []string{"begin", "declare bc binary scroll cursor with hold for select 42::int4 as n", "commit"} {
		if _, err := c.Exec(ctx, sql).ReadAll(); err != nil {
			t.Fatal(err)
		}
	}
	rows, err := c.Exec(ctx, "select is_binary, is_holdable, is_scrollable from pg_cursors where name='bc'").ReadAll()
	if err != nil || len(rows) != 1 || len(rows[0].Rows) != 1 || string(bytes.Join(rows[0].Rows[0], nil)) != "ttt" {
		t.Fatalf("cursor metadata: %v %v", rows, err)
	}
	rows, err = c.Exec(ctx, "fetch next from bc").ReadAll()
	if err != nil || len(rows) != 1 || rows[0].CommandTag.String() != "FETCH 1" ||
		len(rows[0].FieldDescriptions) != 1 || rows[0].FieldDescriptions[0].Format != 1 ||
		len(rows[0].Rows) != 1 || !bytes.Equal(rows[0].Rows[0][0], []byte{0, 0, 0, 42}) {
		t.Fatalf("binary FETCH: %v %v", rows, err)
	}
	rows, err = c.Exec(ctx, "fetch next from bc").ReadAll()
	if err != nil || len(rows) != 1 || rows[0].CommandTag.String() != "FETCH 0" || len(rows[0].Rows) != 0 {
		t.Fatalf("empty FETCH: %v %v", rows, err)
	}
	// Bind result formats take precedence over DECLARE BINARY.
	text := c.ExecParams(ctx, "fetch first from bc", nil, nil, nil, []int16{0}).Read()
	if text.Err != nil || len(text.Rows) != 1 || string(text.Rows[0][0]) != "42" || text.FieldDescriptions[0].Format != 0 {
		t.Fatalf("text Bind on binary cursor: %v", text)
	}
}

func TestEmptyFailedTransaction(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "begin").ReadAll(); err != nil {
		t.Fatal(err)
	}
	if _, err := c.Exec(ctx, "select 1/0").ReadAll(); err == nil || c.TxStatus() != 'E' {
		t.Fatalf("expected failed transaction, got %v %c", err, c.TxStatus())
	}
	desc, err := c.Prepare(ctx, "blank", "/* empty */ ;", nil)
	if err != nil || len(desc.Fields) != 0 || c.TxStatus() != 'E' {
		t.Fatalf("describe empty statement: %v %v %c", desc, err, c.TxStatus())
	}
	_, err = c.ExecPrepared(ctx, "blank", nil, nil, nil).Close()
	var pg *pgconn.PgError
	if !errors.As(err, &pg) || pg.Code != "25P02" || c.TxStatus() != 'E' {
		t.Fatalf("empty Bind: %v %c", err, c.TxStatus())
	}
	if _, err := c.Exec(ctx, "rollback").ReadAll(); err != nil || c.TxStatus() != 'I' {
		t.Fatalf("rollback: %v %c", err, c.TxStatus())
	}
}

func TestBatchSyntaxPosition(t *testing.T) {
	ctx, c := connect(t)
	for _, sql := range []string{"SELECT 5 ; SELECT 6 + ; SELECT 7", "select '树;叶'; /* 注释 */ select 1; select 2 + ;"} {
		results, err := c.Exec(ctx, sql).ReadAll()
		want := int32(len([]rune(sql[:strings.LastIndex(sql, "+ ;")+2])) + 1)
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "42601" || pg.Position != want || len(results) != 0 {
			t.Fatalf("%q expected parse failure at %d before execution, got %#v %v", sql, want, pg, results)
		}
	}
}

func TestUnknownParameterNames(t *testing.T) {
	ctx, c := connect(t)
	for query, name := range map[string]string{
		"show Missing_Option":                           "missing_option",
		"reset Missing_Option":                          "missing_option",
		"set Missing_Option=1":                          "missing_option",
		"set Missing.Example from current":              "missing.example",
		"select current_setting('Missing_Option')":      "Missing_Option",
		"select set_config('Missing_Option','1',false)": "Missing_Option",
	} {
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "42704" || pg.Message != "unrecognized configuration parameter \""+name+"\"" {
			t.Fatalf("%s: %v", query, err)
		}
	}
}

func TestLockingDiagnostics(t *testing.T) {
	ctx, c := connect(t)
	if _, err := c.Exec(ctx, "create temp table items(i int); insert into items values (1)").ReadAll(); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct{ query, strength, reason string }{
		{"select min(i) from items", "UPDATE", "aggregate functions"},
		{"select 1 from items order by max(i)", "KEY SHARE", "aggregate functions"},
		{"select min(i) from items having min(i)>1", "NO KEY UPDATE", "HAVING clause"},
		{"select distinct i from items", "SHARE", "DISTINCT clause"},
		{"select row_number() over () from items", "SHARE", "window functions"},
		{"select generate_series(1,i) from items", "UPDATE", "set-returning functions in the target list"},
	} {
		query := tc.query + " FOR " + tc.strength
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "0A000" || pg.Message != "FOR "+tc.strength+" is not allowed with "+tc.reason {
			t.Errorf("%s got %v", query, err)
		}
	}
	r, err := c.Exec(ctx, "select (select min(i) from items) from items for share").ReadAll()
	if err != nil || len(r) != 1 || len(r[0].Rows) != 1 || string(r[0].Rows[0][0]) != "1" {
		t.Fatalf("nested aggregate got %v, %v", r, err)
	}
}

func TestTemporaryCursorAndCopySnapshot(t *testing.T) {
	ctx, c := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	exec("create temp table h(i int); insert into h values (1),(2),(3),(4); update h set i=9 where i=1; insert into h values(5); update h set i=8 where i=3")
	exec("begin; declare cur cursor for select i from h order by i; savepoint s; update h set i=7 where i=2")
	const original = "2\n4\n5\n8\n9\n"
	check := func(sql string) {
		t.Helper()
		var data bytes.Buffer
		for _, row := range exec(sql)[0].Rows {
			data.Write(row[0])
			data.WriteByte('\n')
		}
		if data.String() != original {
			t.Fatalf("%s returned %q", sql, data.String())
		}
	}
	check("fetch all from cur")
	copyRows := func(want string) {
		t.Helper()
		var out bytes.Buffer
		tag, err := c.CopyTo(ctx, &out, "copy (select i from h order by i) to stdout")
		if err != nil || tag.RowsAffected() != 5 || out.String() != want {
			t.Fatalf("copy returned %q, %v, %v", out.String(), tag, err)
		}
	}
	copyRows("4\n5\n7\n8\n9\n")
	exec("rollback to s")
	copyRows(original)
	exec("commit")
	check("select i from h order by i")
}

func TestActivityQueryID(t *testing.T) {
	ctx, c := connect(t)
	exec := func(sql string) []*pgconn.Result {
		t.Helper()
		results, err := c.Exec(ctx, sql).ReadAll()
		if err != nil {
			t.Fatal(err)
		}
		return results
	}
	exec("set compute_query_id=on")
	id := func(predicate string) string {
		t.Helper()
		rows := exec("select query_id from pg_stat_activity where pid=pg_backend_pid() and " + predicate)[0].Rows
		if len(rows) != 1 || rows[0][0] == nil {
			t.Fatalf("missing query ID for %s", predicate)
		}
		return string(rows[0][0])
	}
	base := id("1 > 0")
	if base != id("12345 > 1") || base == id("1 >= 0") {
		t.Fatal("query ID should ignore constant values and distinguish comparison operators")
	}
	exec("begin; set local track_activities=off")
	row := exec("select state, query, query_id from pg_stat_activity where pid=pg_backend_pid()")[0].Rows[0]
	if string(row[0]) != "disabled" || row[1] == nil || len(row[1]) != 0 || row[2] != nil {
		t.Fatalf("activity while disabled: %q", row)
	}
	exec("rollback")
	if base != id("1 > 0") {
		t.Fatal("rollback did not restore activity tracking")
	}
	exec("set compute_query_id=off")
	row = exec("select state, query_id from pg_stat_activity where pid=pg_backend_pid()")[0].Rows[0]
	if string(row[0]) != "active" || row[1] != nil {
		t.Fatalf("activity with query IDs off: %q", row)
	}
}

func TestParameterDiagnostics(t *testing.T) {
	ctx, c := connect(t)
	for _, query := range []string{"set search_path = null, null", "set local search_path to null, foo", "set work_mem to default, '4MB'"} {
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "42601" || int(pg.Position) != strings.Index(query, ",")+1 {
			t.Errorf("%s got %v, expected syntax error at comma", query, err)
		}
	}
	for _, query := range []string{`set custom."not-valid" to 3`, "select set_config('multi.1', 'x', false)"} {
		_, err := c.Exec(ctx, query).ReadAll()
		var pg *pgconn.PgError
		if !errors.As(err, &pg) || pg.Code != "42602" || pg.Detail != "Custom parameter names must be two or more simple identifiers separated by dots." {
			t.Errorf("%s got %v, expected invalid name with detail", query, err)
		}
	}
}

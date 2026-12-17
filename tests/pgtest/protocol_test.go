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
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgproto3"
)

func connect(t *testing.T) (context.Context, *pgconn.PgConn) {
	t.Helper()
	dsn := os.Getenv("DATABASE_URL")
	if dsn == "" {
		t.Fatal("set DATABASE_URL to an isolated PostgreSQL or SeekDB database")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	t.Cleanup(cancel)
	conn, err := pgconn.Connect(ctx, dsn)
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
}

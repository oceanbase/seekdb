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

// Run from tools/sqltest against two disposable databases. Only session-local
// objects are created. Use PostgreSQL 19 as REFERENCE_URL.
package semantics

import (
	"context"
	"fmt"
	"os"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
)

type response struct {
	Error    string
	Fields   [][2]int64
	Rows     [][][]byte
	Affected int64
}

func TestSemanticAnalysis(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	connect := func(key string) *pgconn.PgConn {
		if os.Getenv(key) == "" {
			t.Fatalf("missing %s", key)
		}
		conn, err := pgconn.Connect(ctx, os.Getenv(key))
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close(context.Background()) })
		return conn
	}
	reference, product := connect("REFERENCE_URL"), connect("DATABASE_URL")
	if version := reference.ParameterStatus("server_version"); !strings.HasPrefix(version, "19.") {
		t.Fatalf("expected PostgreSQL 19, got %q", version)
	}
	run := func(c *pgconn.PgConn, q string) response {
		r, e := c.Exec(ctx, q).ReadAll()
		if err, ok := e.(*pgconn.PgError); ok {
			if err.Code == "XX000" {
				t.Fatalf("internal error from %s: %v", q, e)
			}
			return response{Error: fmt.Sprintf("%s %d %s", err.Code, err.Position, err.Message)}
		}
		if e != nil {
			t.Fatal(e)
		}
		var v response
		for _, result := range r {
			for _, c := range result.FieldDescriptions {
				v.Fields = append(v.Fields, [2]int64{int64(c.DataTypeOID), int64(c.TypeModifier)})
			}
			v.Rows = append(v.Rows, result.Rows...)
			v.Affected += result.CommandTag.RowsAffected()
		}
		return v
	}
	count := 0
	query := func(q string) {
		count++
		want, got := run(reference, q), run(product, q)
		if !reflect.DeepEqual(want, got) {
			t.Errorf("%s\nPG19 %+v\nactual %+v", q, want, got)
		}
	}
	query("create temp table sem_probe(i int, t text, b bool)")
	query("insert into sem_probe values (1,'t',true), (0,'f',null)")
	query("select relname from pg_class where relname")
	for _, v := range []string{"true", "null", "'true'", "'x'", "'o'", "1", "0", "i", "t", "b", "'true'::text", "1.2", "null::int"} {
		for _, pattern := range []string{
			"select 1 from sem_probe where %s",
			"select 1 from sem_probe where %s limit 0",
			"select not %s from sem_probe",
			"select %s is true from sem_probe",
			"select %s is unknown from sem_probe",
			"select false and %s from sem_probe",
			"select true or %s from sem_probe",
			"select case when %s then 1 else 0 end from sem_probe",
			"select count(*) filter (where %s) from sem_probe",
			"select 1 from sem_probe join (select 2 as x) s on %s",
			"select count(*) from sem_probe group by i,t,b having %s",
			"update sem_probe set i=i where %s",
			"delete from sem_probe where false and %s",
		} {
			q := fmt.Sprintf(pattern, v)
			if pattern == "update sem_probe set i=i where %s" {
				query("begin")
				query(q)
				query("rollback")
			} else {
				query(q)
			}
		}
	}
	for _, q := range []string{
		"select absent_a from sem_probe where absent_b",
		"select null union select null union select 1",
		"select 'a'::text is not false",
		"select 1 where (1)",
		"select '字' where 1",
		"select case 1 when 1 then true end",
		"select 1 where true and (false or 1)",
		"select 1 where 1 and false",
		"select 1 where (1,2)",
		"select 1 where (select 1)",
		"select 1 where (select true)",
		"select 1 where 'on'",
		"select '1' + 1",
		"select coalesce(null,1)",
		"select 1 where 1::boolean",
		"create temp table sem_check(i int check(i))",
		"create temp table sem_check_null(i int check(null))",
		"create index sem_filter on sem_probe(i) where t",
		"create index sem_null on sem_probe(i) where null",
		"prepare sem_p as select 1 where $1",
		"prepare sem_q as select $1 is null",
		"prepare sem_r as select $1, $1::integer",
		"prepare sem_s as select $1::integer, $1",
		"prepare sem_t(text) as select 1 where $1",
		"select i,t,b from sem_probe order by i",
	} {
		query(q)
	}
	for _, q := range []string{
		"select null::int union select null union select 1 order by 1",
		"select 'a' union select 'b' union select 1",
		"values (null),(null),(1)",
		"select 1 union all select 2::bigint union all select 3.5",
		"select 1::numeric(8,2) union all select 2::numeric(8,2)",
		"select coalesce(null, 1::int2, 2::int8)",
		"select case when null then 1 else 2::int8 end",
		"select 'true'::boolean is not unknown",
		"select 1 where 1::int::boolean",
		"select array[null,1,2]",
		"select 1 where array[1,2]",
		"select 1 where (true and null) is unknown",
		"select true is not false",
		"select 'oui' is false",
		"select 1 where 'tr'",
		"select 1 where 'of'",
		"select 1 where ' t '",
		"select 'true' collate \"C\" is true",
		"select count(*) filter (where t is not null) from sem_probe",
		"select 1 where false and 1/0=0",
		"select '12'::int4 + 1",
		"select null::boolean is false",
		"select null::boolean is not true",
		"select 1 where null::boolean",

		"select i from sem_probe where b is not false order by i",
		"prepare sem_b(bool) as select 1 where $1",
		"execute sem_b('yes')",
		"execute sem_b(null)",
		"select 'true'::text collate \"C\" is true",
		"select null collate \"C\" is true",
		"select array_append(array[1::smallint], 65000)",
		"select array_append(array[1], 65000::bigint)",
		"select array_cat(array[1],array[2::bigint])",
		"select array_append(array[1],null)",
		"select array_prepend(3::bigint,array[1])",
		"select array_append(null,1)",
		"select array[1,2] || array[3::bigint]",
		"select 1::bigint || array[2]",
		"select 'x'::int where false",
		"select 'x'::bool where false",
		"select '65537'::smallint limit 0",
		"select coalesce(1,'x')",
		"select case when true then 1 else 'x' end",
		"select 1 where true or 'x'::bool",
		"select 1 where false and 'f'::text",
		"select 1 where ('f' collate \"C\")",
		"select 1 where 'x' collate \"C\"",
	} {
		query(q)
	}
	for _, q := range []string{
		"create temp table sem_deep(i int, b bool, t text)",
		"insert into sem_deep values(1,true,'yes'),(2,false,'no'),(3,null,null)",
		"create temp view sem_ist as select i,b is not false as test from sem_deep where b is true",
		"select * from sem_ist",
		"create temp view sem_isu as select i from sem_deep where b is unknown",
		"select * from sem_isu",
		"select 1 where null collate \"C\"",
		"select 1 where (1::int+1)",
		"select 1 where 1+1",
		"select 'zz' where -1",
		"select 1 where CAST('t' AS text)",
		"select case when true then 1 else false end",
		"select 1 where 1::integer < 2 and 'foo'",
		"select i from sem_deep where b IS NOT UNKNOWN order by i",
		"select 1 where coalesce(null,1)",
		"select 1 from sem_deep where t::bool",
		"select bool_and(b) filter(where i) from sem_deep",
		"select b from sem_deep where int4 '1'",
		"select 1 where 1.23::numeric",
		"select 1 where 9999999999",
		"select 1 where exists(select 1 where 5)",
		"select 1 where (select null)",
		"select 1 where (select 't')",
		"select true and null",
		"select 't' and 'f'",
		"select (1,2) is true",
		"select 1 where 'nonsense'::bool",
	} {
		query(q)
	}
	t.Logf("compared %d statements", count)
}

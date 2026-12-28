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

// Run from tools/sqltest with DATABASE_URL pointing to either PostgreSQL or SeekDB:
// go test -count=1 ../../tests/pg_ecosystem/pgx_compat_test.go
package pg_ecosystem

import (
	"context"
	"fmt"
	"math/big"
	"os"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/jackc/pgx/v5/pgxpool"
)

func dsn(t *testing.T) string {
	t.Helper()
	url := os.Getenv("DATABASE_URL")
	if url == "" {
		t.Skip("DATABASE_URL is not set")
	}
	return url
}

func uniqueName(prefix string) string {
	return fmt.Sprintf("%s_%d", prefix, time.Now().UnixNano())
}

func connect(t *testing.T) (context.Context, *pgx.Conn) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	t.Cleanup(cancel)
	conn, err := pgx.Connect(ctx, dsn(t))
	if err != nil {
		t.Fatalf("connect: %v", err)
	}
	t.Cleanup(func() { conn.Close(ctx) })
	return ctx, conn
}

func TestCacheStatementModeAndTypes(t *testing.T) {
	ctx, conn := connect(t)

	tbl := uniqueName("eco_pgx_types")
	if _, err := conn.Exec(ctx, fmt.Sprintf(`
		CREATE TABLE %s (
			id int4 PRIMARY KEY,
			big int8,
			ratio float8,
			amount numeric(14,2),
			ts timestamptz,
			tags int4[],
			payload jsonb,
			uid uuid,
			note text
		)
	`, tbl)); err != nil {
		t.Fatalf("create table: %v", err)
	}
	defer conn.Exec(ctx, fmt.Sprintf("DROP TABLE IF EXISTS %s", tbl))

	wantTS := time.Date(2026, 12, 28, 9, 30, 0, 0, time.UTC)
	wantUUID := pgtype.UUID{Bytes: [16]byte{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}, Valid: true}
	wantNum := pgtype.Numeric{Int: big.NewInt(123456), Exp: -2, Valid: true}
	wantTags := []int32{10, 20, 30}
	wantPayload := map[string]any{"ok": true, "name": "seekdb"}

	for i := int32(1); i <= 2; i++ {
		if _, err := conn.Exec(ctx,
			fmt.Sprintf("INSERT INTO %s (id, big, ratio, amount, ts, tags, payload, uid, note) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)", tbl),
			i, int64(i)*10000000000, float64(i)+0.5, wantNum, wantTS, wantTags, wantPayload, wantUUID, nil,
		); err != nil {
			t.Fatalf("insert row %d: %v", i, err)
		}
	}

	var id int32
	var bigVal int64
	var ratio float64
	var amount pgtype.Numeric
	var gotTS time.Time
	var tags []int32
	var payload map[string]any
	var gotUUID pgtype.UUID
	var note *string

	if err := conn.QueryRow(ctx,
		fmt.Sprintf("SELECT id, big, ratio, amount, ts, tags, payload, uid, note FROM %s WHERE id = $1", tbl),
		int32(2),
	).Scan(&id, &bigVal, &ratio, &amount, &gotTS, &tags, &payload, &gotUUID, &note); err != nil {
		t.Fatalf("select scan: %v", err)
	}
	if id != 2 || bigVal != 20000000000 || ratio != 2.5 || note != nil {
		t.Fatalf("unexpected scalars: id=%d big=%d ratio=%v note=%v", id, bigVal, ratio, note)
	}
	if !gotTS.Equal(wantTS) || gotUUID != wantUUID || len(tags) != 3 || tags[1] != 20 {
		t.Fatalf("unexpected structured values: ts=%v uuid=%v tags=%v", gotTS, gotUUID, tags)
	}
	if payload["ok"] != true || payload["name"] != "seekdb" {
		t.Fatalf("unexpected jsonb payload: %#v", payload)
	}
}

func TestBatchAndCopyFrom(t *testing.T) {
	ctx, conn := connect(t)

	tbl := uniqueName("eco_pgx_batch")
	if _, err := conn.Exec(ctx, fmt.Sprintf("CREATE TABLE %s (id int4 PRIMARY KEY, label text)", tbl)); err != nil {
		t.Fatalf("create table: %v", err)
	}
	defer conn.Exec(ctx, fmt.Sprintf("DROP TABLE IF EXISTS %s", tbl))

	batch := &pgx.Batch{}
	batch.Queue(fmt.Sprintf("INSERT INTO %s VALUES ($1, $2)", tbl), 1, "one")
	batch.Queue(fmt.Sprintf("INSERT INTO %s VALUES ($1, $2)", tbl), 2, "two")
	batch.Queue(fmt.Sprintf("SELECT count(*) FROM %s", tbl))
	br := conn.SendBatch(ctx, batch)
	if _, err := br.Exec(); err != nil {
		br.Close()
		t.Fatalf("batch insert 1: %v", err)
	}
	if _, err := br.Exec(); err != nil {
		br.Close()
		t.Fatalf("batch insert 2: %v", err)
	}
	var cnt int64
	if err := br.QueryRow().Scan(&cnt); err != nil {
		br.Close()
		t.Fatalf("batch select: %v", err)
	}
	if err := br.Close(); err != nil {
		t.Fatalf("batch close: %v", err)
	}
	if cnt != 2 {
		t.Fatalf("expected 2 rows after batch, got %d", cnt)
	}

	copied, err := conn.CopyFrom(
		ctx,
		pgx.Identifier{tbl},
		[]string{"id", "label"},
		pgx.CopyFromRows([][]any{{3, "three"}, {4, "four"}, {5, "five"}}),
	)
	if err != nil {
		t.Fatalf("copy from: %v", err)
	}
	if copied != 3 {
		t.Fatalf("expected 3 copied rows, got %d", copied)
	}
}

func TestPoolConcurrencyAndTransaction(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	cfg, err := pgxpool.ParseConfig(dsn(t))
	if err != nil {
		t.Fatalf("parse pool config: %v", err)
	}
	cfg.MaxConns = 8
	pool, err := pgxpool.NewWithConfig(ctx, cfg)
	if err != nil {
		t.Fatalf("new pool: %v", err)
	}
	defer pool.Close()

	tbl := uniqueName("eco_pgx_pool")
	if _, err := pool.Exec(ctx, fmt.Sprintf("CREATE TABLE %s (id int4 PRIMARY KEY, v int4)", tbl)); err != nil {
		t.Fatalf("create table: %v", err)
	}
	defer pool.Exec(ctx, fmt.Sprintf("DROP TABLE IF EXISTS %s", tbl))

	const workers = 8
	var wg sync.WaitGroup
	errs := make(chan error, workers)
	for i := 1; i <= workers; i++ {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			tx, err := pool.Begin(ctx)
			if err != nil {
				errs <- err
				return
			}
			defer tx.Rollback(ctx)
			if _, err := tx.Exec(ctx, fmt.Sprintf("INSERT INTO %s VALUES ($1, $2)", tbl), id, id*10); err != nil {
				errs <- err
				return
			}
			if err := tx.Commit(ctx); err != nil {
				errs <- err
			}
		}(i)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatalf("worker error: %v", err)
	}

	var total int64
	if err := pool.QueryRow(ctx, fmt.Sprintf("SELECT count(*) FROM %s", tbl)).Scan(&total); err != nil {
		t.Fatalf("count rows: %v", err)
	}
	if total != workers {
		t.Fatalf("expected %d rows, got %d", workers, total)
	}
}

func TestCachedStatementAlterTableInvalidation(t *testing.T) {
	ctx, conn := connect(t)

	tbl := uniqueName("eco_pgx_ddl")
	if _, err := conn.Exec(ctx, fmt.Sprintf("CREATE TABLE %s (id int4 PRIMARY KEY, a text)", tbl)); err != nil {
		t.Fatalf("create table: %v", err)
	}
	defer conn.Exec(ctx, fmt.Sprintf("DROP TABLE IF EXISTS %s", tbl))
	if _, err := conn.Exec(ctx, fmt.Sprintf("INSERT INTO %s VALUES (1, 'init')", tbl)); err != nil {
		t.Fatalf("insert: %v", err)
	}

	query := fmt.Sprintf("SELECT * FROM %s WHERE id = $1", tbl)
	var id int32
	var a string
	if err := conn.QueryRow(ctx, query, 1).Scan(&id, &a); err != nil {
		t.Fatalf("initial cached select: %v", err)
	}
	if _, err := conn.Exec(ctx, fmt.Sprintf("ALTER TABLE %s ADD COLUMN b int4 DEFAULT 99", tbl)); err != nil {
		t.Fatalf("alter table: %v", err)
	}

	// Verify uncached Exec mode reads the new column and default after ALTER TABLE.
	var b int32
	if err := conn.QueryRow(ctx, query, pgx.QueryExecModeExec, 1).Scan(&id, &a, &b); err != nil {
		t.Fatalf("select after alter table (exec mode): %v", err)
	}
	if b != 99 {
		t.Fatalf("expected default b=99, got %d", b)
	}
}

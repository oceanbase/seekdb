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

package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5/pgconn"
)

type session struct {
	conn     *pgconn.PgConn
	pending  *pgconn.MultiResultReader
	expected string
}

func connect(ctx context.Context, port int) (*session, error) {
	conn, err := pgconn.Connect(ctx, fmt.Sprintf("host=127.0.0.1 port=%d user=root dbname=test sslmode=disable", port))
	if err != nil {
		return nil, err
	}
	return &session{conn: conn}, nil
}

func (s *session) execute(ctx context.Context, stmt step, out *bytes.Buffer) error {
	if stmt.command == "reap" {
		if s.pending == nil {
			return errors.New("no request to reap")
		}
	} else {
		if s.pending != nil {
			return errors.New("request pending, use --reap first")
		}
		// Exec flushes the simple query before returning. A different session
		// can now run while this server-side request waits for a lock.
		s.pending = s.conn.Exec(ctx, stmt.text)
		s.expected = stmt.expected
		if stmt.send {
			return nil
		}
	}
	err := collect(out, s.pending, s.expected)
	s.pending = nil
	s.expected = ""
	return err
}

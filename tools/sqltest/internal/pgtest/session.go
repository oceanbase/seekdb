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

package pgtest

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"slices"
	"strconv"
	"strings"

	"github.com/jackc/pgx/v5/pgconn"
)

// The worker owns the data directory. A script may only restart that worker.
type Instance interface {
	Port() uint16
	Running() bool
	Start(context.Context) error
	Stop(context.Context, bool) error
	ExpectStartError(context.Context, string, string) error
}

type Config struct {
	Port                     uint16
	User, Password, Database string
}

type session struct {
	*pgconn.PgConn
	cfg       Config
	reconnect bool
	notices   []string
}

func openSession(ctx context.Context, c Config) (*session, error) {
	conn := &session{cfg: c}
	if err := conn.dial(ctx, c); err != nil {
		return nil, err
	}
	return conn, nil
}

func (s *session) dial(ctx context.Context, cfg Config) error {
	config, err := pgconn.ParseConfig("host=127.0.0.1 sslmode=disable port=" + strconv.Itoa(int(cfg.Port)))
	if err != nil {
		return err
	}
	config.User, config.Password, config.Database = cfg.User, cfg.Password, cfg.Database
	config.OnNotice = func(_ *pgconn.PgConn, notice *pgconn.Notice) {
		s.notices = append(s.notices, notice.Severity+"\t"+notice.Code+"\t"+notice.Message)
	}
	conn, err := pgconn.ConnectConfig(ctx, config)
	if err != nil {
		return err
	}
	if s.PgConn != nil {
		_ = s.Close()
	}
	s.PgConn, s.cfg = conn, cfg
	return nil
}

func (s *session) Close() error { return s.PgConn.Close(context.Background()) }

func (s *session) abort() error {
	if s.IsClosed() {
		return nil
	}
	err := s.Conn().Close()
	_ = s.Close()
	return err
}

// PostgreSQL authenticates at connection startup. Never replay a failed write.
func (s *session) changeUser(ctx context.Context, user, password, database string) error {
	cfg := s.cfg
	cfg.User, cfg.Password = user, password
	if database != "" {
		cfg.Database = database
	}
	return s.dial(ctx, cfg)
}
func (s *session) reset(ctx context.Context) error { return s.dial(ctx, s.cfg) }
func (s *session) ensureConnected(ctx context.Context) error {
	if s.reconnect && (s.IsClosed() || s.Ping(ctx) != nil) {
		return s.reset(ctx)
	}
	return nil
}

// The server does not accept the empty query used by pgconn.Ping.
func (s *session) Ping(ctx context.Context) error { return s.Exec(ctx, "SELECT 1").Close() }

func Ping(ctx context.Context, cfg Config) error {
	s, err := openSession(ctx, cfg)
	if err != nil {
		return err
	}
	defer s.Close()
	return s.Ping(ctx)
}

func Query(ctx context.Context, cfg Config, text string, out io.Writer) error {
	s, err := openSession(ctx, cfg)
	if err != nil {
		return err
	}
	defer s.Close()
	results := s.Exec(ctx, text)
	for results.NextResult() {
		rows := results.ResultReader()
		for rows.NextRow() {
			if _, err := fmt.Fprintln(out, strings.Join(textValues(rows.Values()), "\t")); err != nil {
				return err
			}
		}
	}
	return results.Close()
}

// Compare unordered row multisets without storing whole results. Each
// field has a length prefix, with -1 reserved for SQL NULL.
func (s *session) queryDigest(ctx context.Context, query string) (string, error) {
	results := s.Exec(ctx, query)
	var hashes [][sha256.Size]byte
	sets := 0
	for results.NextResult() {
		rows := results.ResultReader()
		sets++
		for rows.NextRow() {
			h := sha256.New()
			for _, field := range rows.Values() {
				length := int64(len(field))
				if field == nil {
					length = -1
				}
				var prefix [8]byte
				binary.BigEndian.PutUint64(prefix[:], uint64(length))
				h.Write(prefix[:])
				h.Write(field)
			}
			hashes = append(hashes, [sha256.Size]byte(h.Sum(nil)))
		}
	}
	if err := results.Close(); err != nil {
		return "", err
	}
	if sets != 1 {
		return "", scriptErrorf("query_digest expects a single result set")
	}
	slices.SortFunc(hashes, func(a, b [sha256.Size]byte) int { return bytes.Compare(a[:], b[:]) })
	h := sha256.New()
	for i := range hashes {
		h.Write(hashes[i][:])
	}
	return fmt.Sprintf("sha256:%x", h.Sum(nil)), nil
}

func (s *session) readValue(ctx context.Context, query, column string, row int) (string, error) {
	results := s.Exec(ctx, query)
	var value string
	var invalid bool
	if column != "" || row == 0 {
		value = "No such row"
	}
	if results.NextResult() {
		rows := results.ResultReader()
		pos := -1
		for i, field := range rows.FieldDescriptions() {
			if field.Name == column {
				pos = i
				break
			}
		}
		invalid = column != "" && pos < 0
		for i := 1; !invalid && i <= row && rows.NextRow(); i++ {
			if i != row {
				continue
			}
			raw := rows.Values()
			if column != "" {
				if raw[pos] == nil {
					value = "NULL"
				} else {
					value = string(raw[pos])
				}
			} else if len(raw) > 0 && raw[0] != nil {
				parts := make([]string, len(raw))
				for j, field := range raw {
					parts[j] = string(field)
				}
				value = strings.Join(parts, "\t")
			}
		}
	}
	if err := results.Close(); err != nil {
		return "", err
	}
	if invalid {
		return "", scriptErrorf("query_get_value: unknown column %q", column)
	}
	return value, nil
}

func (r *interpreter) openDefault(ctx context.Context) error {
	r.config.Port = r.instance.Port()
	port := strconv.Itoa(int(r.config.Port))
	r.vars["port"], r.vars["obmysql_port"] = port, port
	s, err := openSession(ctx, r.config)
	if err != nil {
		return err
	}
	r.sessions["default"], r.conn = s, s
	if r.sessionSQL != "" {
		if err := s.Exec(ctx, r.sessionSQL).Close(); err != nil {
			return fmt.Errorf("suite session initialization: %w", err)
		}
	}
	return nil
}

func (r *interpreter) closeSessions() {
	if r.wire != nil {
		_ = r.wire.Close()
		r.wire = nil
	}
	for _, s := range r.sessions {
		if r.pending[s] != nil {
			_ = s.abort()
		} else {
			_ = s.Close()
		}
	}
	clear(r.sessions)
	clear(r.pending)
	r.conn = nil
}

func (r *interpreter) lifecycle(ctx context.Context, command string) error {
	if command == "start" {
		if r.instance.Running() {
			return scriptErrorf("instance is already running")
		}
		if err := r.instance.Start(ctx); err != nil {
			return err
		}
		r.vars["current_connection"] = "default"
		return r.openDefault(ctx)
	}
	if !r.instance.Running() {
		return scriptErrorf("instance is stopped, use --start")
	}
	// Terminate the server before disconnecting. An open transaction must
	// survive until the requested crash, including when a query is in flight.
	err := r.instance.Stop(ctx, command == "kill")
	for name, s := range r.sessions {
		if q := r.pending[s]; q != nil && len(q.expect) > 0 {
			err = errors.Join(err, scriptErrorf("session %q did not reap expected SQLSTATE %s", name, q.expect))
		}
	}
	r.closeSessions()
	return err
}

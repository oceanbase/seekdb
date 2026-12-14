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
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5/pgconn"
)

// Keep the server's text representation, including column names for empty results.
func collect(out *bytes.Buffer, results *pgconn.MultiResultReader, expected string) error {
	// Errors can follow a row description or partial rows. Drain the
	// response, but do not publish output for a matched --error.
	start := out.Len()
	for results.NextResult() {
		rows := results.ResultReader()
		fields := rows.FieldDescriptions()
		for i, field := range fields {
			if i > 0 {
				out.WriteByte('\t')
			}
			out.WriteString(field.Name)
		}
		if len(fields) > 0 {
			out.WriteByte('\n')
		}
		for rows.NextRow() {
			for i, value := range rows.Values() {
				if i > 0 {
					out.WriteByte('\t')
				}
				if value == nil {
					out.WriteString("NULL")
				} else {
					out.Write(value)
				}
			}
			out.WriteByte('\n')
		}
	}
	err := results.Close()
	if expected == "" {
		return err
	}
	if err == nil {
		return fmt.Errorf("expected SQLSTATE %s, statement succeeded", expected)
	}
	var pgErr *pgconn.PgError
	if !errors.As(err, &pgErr) || pgErr.Code != expected {
		return fmt.Errorf("expected SQLSTATE %s, got %w", expected, err)
	}
	out.Truncate(start)
	return nil
}

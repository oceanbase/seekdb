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
	"errors"
	"fmt"
	"regexp"
	"strings"

	"github.com/jackc/pgx/v5/pgconn"
)

type errorList []string

var sqlState = regexp.MustCompile("^[A-Z0-9]{5}$")

func (r *interpreter) expectedErrors(arg string) (errorList, error) {
	arg, _, _ = strings.Cut(arg, "#")
	arg, err := r.expand(arg)
	if err != nil {
		return nil, err
	}
	list := strings.Split(strings.TrimSuffix(strings.TrimSpace(arg), ","), ",")
	for i, part := range list {
		state := strings.TrimSpace(part)
		if len(state) == 6 {
			state = strings.TrimPrefix(state, "S")
		}
		// 0 permits success. File commands use 0 and 1 for success and failure.
		if state != "0" && state != "1" && !sqlState.MatchString(state) {
			return nil, scriptErrorf("invalid SQLSTATE %q", part)
		}
		list[i] = state
	}
	return list, nil
}

func (e errorList) String() string { return strings.Join(e, ",") }
func (e errorList) matches(code int, state string) bool {
	for _, v := range e {
		if state != "" && v == state || code == 0 && v == "0" || state == "" && code == 1 && v == "1" {
			return true
		}
	}
	return false
}

func (r *interpreter) checkError(expect errorList, format resultFormat, err error) error {
	var pg *pgconn.PgError
	if err != nil && !errors.As(err, &pg) {
		return err
	}
	state := "00000"
	r.vars["pg_error_detail"] = ""
	r.vars["pg_error_schema"] = ""
	r.vars["pg_error_table"] = ""
	r.vars["pg_error_constraint"] = ""
	if pg != nil {
		state = pg.Code
		r.vars["pg_error_detail"] = pg.Detail
		r.vars["pg_error_schema"] = pg.SchemaName
		r.vars["pg_error_table"] = pg.TableName
		r.vars["pg_error_constraint"] = pg.ConstraintName
	}
	r.vars["sqlstate"], r.vars["mysql_sqlstate"] = state, state
	r.vars["mysql_errno"], r.vars["mysql_errname"] = "0", ""
	if pg == nil {
		if len(expect) > 0 && !expect.matches(0, state) {
			return fmt.Errorf("expected SQLSTATE %s, statement succeeded", expect)
		}
		return nil
	}
	r.vars["mysql_errno"], r.vars["mysql_errname"] = state, pg.Code
	if len(expect) > 0 {
		if !expect.matches(1, state) {
			return fmt.Errorf("expected SQLSTATE %s, got %w", expect, err)
		}
		return nil
	}
	if !r.continueOnError {
		return err
	}
	if r.resultLog {
		fmt.Fprintln(r.out, format.replace("ERROR "+state+": "+pg.Message))
	}
	return nil
}

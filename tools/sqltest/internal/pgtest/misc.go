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
	"context"
	"errors"
	"fmt"
	"strings"
)

var errExit = errors.New("exit requested")

// SkipError records why a case cannot run with this interpreter.
type SkipError struct{ Reason string }

func (e *SkipError) Error() string { return e.Reason }

func (r *interpreter) miscCommand(ctx context.Context, op, arg string) error {
	switch op {
	case "exit":
		return errExit
	case "echo", "die", "skip":
		message, err := r.expand(arg)
		if err != nil {
			return err
		}
		switch op {
		case "echo":
			_, err = fmt.Fprintln(r.out, message)
			return err
		case "die":
			return fmt.Errorf("case assertion failed: %s", message)
		default:
			return &SkipError{Reason: message}
		}
	case "enable_connect_log", "disable_connect_log":
		r.connectLog = op == "enable_connect_log"
	case "enable_reconnect", "disable_reconnect":
		if r.conn == nil {
			return scriptErrorf("no active connection")
		}
		r.conn.reconnect = op == "enable_reconnect"
	case "change_user":
		if r.conn == nil || r.pending[r.conn] != nil {
			return scriptErrorf("change_user requires an idle connection")
		}
		args, err := r.commaArgs(arg)
		if err != nil {
			return err
		}
		if len(args) > 3 {
			return scriptErrorf("change_user expects user,password,database")
		}
		var params [3]string
		copy(params[:], args)
		if params[0] == "" {
			params[0] = r.conn.cfg.User
			if params[1] == "" {
				params[1] = r.conn.cfg.Password
			}
			if params[2] == "" {
				params[2] = r.conn.cfg.Database
			}
		}
		return r.conn.changeUser(ctx, params[0], params[1], params[2])
	case "query":
		return r.sql(ctx, arg)
	case "reset_connection":
		if r.conn == nil || r.pending[r.conn] != nil {
			return scriptErrorf("reset_connection requires an idle connection")
		}
		return r.conn.reset(ctx)
	case "character_set":
		// The reader treats SQL as bytes and recognizes ASCII syntax in these encodings.
		switch strings.ToLower(arg) {
		case "ascii", "binary", "latin1", "utf8", "utf8mb3", "utf8mb4":
			return nil
		default:
			return &SkipError{Reason: "test requires charset " + arg}
		}
	case "ping":
		if r.conn == nil || r.pending[r.conn] != nil {
			return scriptErrorf("ping requires an idle connection")
		}
		return r.conn.Ping(ctx)
	}
	return nil
}

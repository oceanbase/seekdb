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
	"bufio"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
)

// ResultMismatch indicates that a completed case produced different output.
type ResultMismatch struct {
	ExpectedFile             string
	LineNumber               int
	ExpectedLine, ActualLine string
}

func (e *ResultMismatch) Error() string {
	return fmt.Sprintf("%s:%d: result differs", e.ExpectedFile, e.LineNumber)
}

// ScriptError reports invalid or unsupported pgtest instructions.
type ScriptError struct{ message string }

func (e *ScriptError) Error() string { return e.message }

func scriptErrorf(format string, args ...any) error {
	return &ScriptError{message: fmt.Sprintf(format, args...)}
}

type interpreter struct {
	wire            *wireSession
	scores          *scoreOutput
	includeTail     byte
	suppressExplain bool
	display         display

	restoreProperties             map[*bool]bool
	pending                       map[*session]*queryResponse
	sendNext                      bool
	sendExpand                    bool
	format                        resultFormat
	sortAll                       bool
	config                        Config
	instance                      Instance
	sessionSQL                    string
	sessions                      map[string]*session
	vars                          map[string]string
	appendBuffers                 map[string]*strings.Builder
	expect                        errorList
	continueOnError               bool
	conn                          *session
	out                           *bufio.Writer
	queryLog, resultLog, warnings bool
	connectLog                    bool
	files                         caseFiles
	require                       string
	delimiter                     string
}

// Run executes a case with an initial pinned connection. The caller supplies
// a private output path. Only a completed result mismatch retains it.
func Run(ctx context.Context, db Instance, cfg Config, testRoot, test, expected, path, sessionSQL string, options ResultOptions) (err error) {
	actual, err := os.OpenFile(path, os.O_RDWR|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return err
	}
	defer func() {
		err = errors.Join(err, actual.Close())
		var mismatch *ResultMismatch
		if !errors.As(err, &mismatch) {
			err = errors.Join(err, os.Remove(path))
		}
	}()
	want, err := os.Open(expected)
	if err != nil {
		return err
	}
	defer want.Close()
	r := interpreter{
		instance: db, config: cfg, sessionSQL: sessionSQL,
		sessions: make(map[string]*session), pending: make(map[*session]*queryResponse),
		out: bufio.NewWriter(actual), queryLog: true, resultLog: true, warnings: true, delimiter: ";",
	}
	defer r.closeSessions()
	if options.ScoreDecimals > 0 {
		r.scores = &scoreOutput{dest: actual, rows: make(map[int64]scoreColumns)}
		r.out = bufio.NewWriter(r.scores)
		r.scores.out = r.out
	}
	// Keep the script variable names used by existing includes.
	r.vars = map[string]string{
		"sqlstate":    "00000",
		"mysql_errno": "-1", "mysql_errname": "<No error>", "mysql_sqlstate": "00000",
		"obmysql_ms0": "127.0.0.1", "obmysql_ms0_dev": "127.0.0.1",
		"obmysql_usr": cfg.User, "obmysql_pwd": cfg.Password,
	}
	if err := r.openDefault(ctx); err != nil {
		return err
	}
	r.files.root = testRoot
	r.vars["pwd"] = filepath.ToSlash(testRoot)
	r.vars["observer_dir"] = filepath.ToSlash(filepath.Dir(path))
	r.files.dir, err = os.MkdirTemp(filepath.Dir(path), "case-files-")
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, os.RemoveAll(r.files.dir)) }()
	r.vars["mysql_tmp_dir"] = filepath.ToSlash(r.files.dir)
	r.vars["is_business"] = "0"
	r.vars["tenant"] = cfg.Database
	r.vars["current_connection"] = "default"
	for _, name := range []string{"ps_protocol", "sp_protocol", "cursor_protocol", "view_protocol", "explain_protocol"} {
		r.vars[name] = "0"
	}
	ctx, cancel := context.WithCancel(ctx)

	runErr := r.file(ctx, test, 0)
	if errors.Is(runErr, errExit) {
		runErr = nil
	}
	cancel()
	if runErr == nil && r.wire != nil && (r.wire.pending != 0 || r.wire.failed) {
		runErr = scriptErrorf("unfinished wire exchange")
	}
	if runErr == nil && len(r.pending) > 0 {
		runErr = scriptErrorf("%s: unreaped query at end of case", test)
	}
	if runErr == nil && r.sendNext {
		runErr = scriptErrorf("%s: missing statement after --send", test)
	}
	if runErr == nil && len(r.expect) != 0 {
		runErr = scriptErrorf("%s: missing statement after --error", test)
	}
	if err := errors.Join(runErr, r.out.Flush()); err != nil {
		return err
	}
	if _, err := actual.Seek(0, io.SeekStart); err != nil {
		return err
	}
	a, b := bufio.NewReader(want), bufio.NewReader(actual)
	var offset int64
	for line := 1; ; line++ {
		x, ex := a.ReadString('\n')
		y, ey := b.ReadString('\n')
		if ex != nil && ex != io.EOF {
			return ex
		}
		if ey != nil && ey != io.EOF {
			return ey
		}
		left, right := x, y
		if options.IgnoreTrailingSpace {
			left, right = trimResultLine(left), trimResultLine(right)
		}
		if options.ScoreDecimals > 0 {
			scores := r.scores.rows[offset]
			offset += int64(len(y))
			if left != right {
				left, right = scores.normalize(left, options.ScoreDecimals), scores.normalize(right, options.ScoreDecimals)
			}
		}
		if left != right {
			return &ResultMismatch{ExpectedFile: expected, LineNumber: line, ExpectedLine: x, ActualLine: y}
		}
		if ex == io.EOF && ey == io.EOF {
			return nil
		}
	}
}

// Keep line terminators significant, as in the suite runner.
func trimResultLine(line string) string {
	content := strings.TrimSuffix(line, "\n")
	content = strings.TrimSuffix(content, "\r")
	return strings.TrimRight(content, " \t") + line[len(content):]
}

func (r *interpreter) file(ctx context.Context, path string, depth int) error {
	if depth >= 64 {
		return scriptErrorf("source nesting limit reached at %s", path)
	}
	data, err := os.ReadFile(r.files.readable(path))
	if err != nil {
		return err
	}
	in := reader{input: string(data), line: 1}
	return r.block(ctx, path, depth, &in, false, true)
}

// A block consumes through its matching brace. Skipped branches still consume
// nested blocks, but cannot open connections, issue SQL or change variables.
func (r *interpreter) block(ctx context.Context, path string, depth int, in *reader, nested, execute bool) error {
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		if r.includeTail != 0 {
			in.trailingSpace = r.includeTail
			r.includeTail = 0
		}
		in.version = r.display.version

		item, err := in.next(r.delimiter)
		if err == io.EOF {
			r.includeTail = in.trailingSpace
			if nested {
				return scriptErrorf("%s:%d: missing closing brace", path, in.line)
			}
			return nil
		}
		if err == nil {
			switch {
			case item.directive && strings.EqualFold(item.text, "disable_parsing"):
				err = skipUnparsed(in)
			case item.literal:
				if execute && r.queryLog {
					fmt.Fprintln(r.out, item.text)
				}
			case item.directive && item.text == "}":
				if nested {
					return nil
				}
				err = scriptErrorf("unexpected closing brace")
			case item.directive && item.text == "{":
				err = scriptErrorf("unexpected opening brace")
			case item.directive && blockHeader.MatchString(item.text):
				err = r.control(ctx, path, depth, in, item.text, execute)
			case execute:
				err = r.step(ctx, item, depth)
			}
		}
		if err != nil {
			return fmt.Errorf("%s:%d: %w", path, item.line, err)
		}
	}
}

func (r *interpreter) step(ctx context.Context, item statement, depth int) error {
	if item.directive && (strings.HasPrefix(strings.ToLower(item.text), "enable_") || strings.HasPrefix(strings.ToLower(item.text), "disable_")) {
		item.text = strings.TrimSuffix(item.text, r.delimiter)
	}
	op, arg := splitCommand(item.text)
	if item.directive && (op == "start" || op == "shutdown" || op == "kill") {
		if arg != "" || len(r.expect) > 0 || r.sendNext {
			return scriptErrorf("unexpected --%s or arguments", op)
		}
		return r.lifecycle(ctx, op)
	}
	if !r.instance.Running() {
		return scriptErrorf("instance is stopped, use --start")
	}
	if item.directive && op == "wire" {
		return r.sendWire(ctx, arg)
	}
	if item.directive && op == "expect_start_error" {
		setting, message, _ := strings.Cut(arg, " ")
		message = strings.TrimSpace(message)
		if setting == "" || message == "" || len(r.expect) > 0 || r.sendNext {
			return scriptErrorf("expected --expect_start_error argument diagnostic")
		}
		return r.instance.ExpectStartError(ctx, setting, message)
	}
	if op == "error" {
		if len(r.expect) > 0 {
			return scriptErrorf("duplicate --error")
		}
		list, err := r.expectedErrors(arg)
		r.expect = list
		return err
	}
	sending := op == "send" || op == "send_eval"
	if r.sendNext && (sending || item.directive && op != "eval" && op != "query") {
		return scriptErrorf("expected SQL after --send")
	}
	if sending && arg == "" {
		r.sendNext, r.sendExpand = true, op == "send_eval"
		return nil
	}
	sending = sending || r.sendNext
	expect := r.expect
	r.expect = nil
	format := r.format
	if r.scores != nil && r.out == r.scores.out {
		format.scores = r.scores
	}
	check := false
	previousSuppress := r.suppressExplain
	r.suppressExplain = len(expect) > 0
	defer func() { r.suppressExplain = previousSuppress }()
	if op == "switch" {
		op = "connection"
	}
	if op == "connection" || op == "disconnect" || op == "dirty_close" {
		var err error
		arg, err = r.expand(arg)
		if err != nil {
			return err
		}
	}
	var err error
	if handled, e := r.formatCommand(op, arg); handled {
		r.expect = expect
		return e
	}
	if op == "query_vertical" || op == "query_horizontal" {
		previous := r.display.vertical
		r.display.vertical = op == "query_vertical"
		defer func() { r.display.vertical = previous }()
		item.text = arg
		item.directive = false
		op, _ = splitCommand(arg)
	}
	if op == "reap" {
		if arg != "" {
			return scriptErrorf("unexpected argument to --reap")
		}
		if q := r.pending[r.conn]; q != nil && len(q.expect) > 0 {
			if len(expect) > 0 {
				return scriptErrorf("duplicate expected error for pending query")
			}
			expect = q.expect
		}
	}
	switch op {
	case "temp_dir", "fixture_dir", "list_files":
		err = r.directoryCommand(op, arg)
	case "write_file", "cat_file", "hex_file", "remove_file", "require":
		err = r.fileCommand(op, arg, item.body, expect)
	case "echo", "die", "skip", "exit", "query", "enable_connect_log", "disable_connect_log", "ping", "reset_connection", "character_set", "enable_reconnect", "disable_reconnect", "change_user":
		check = op == "query" || op == "ping" || op == "reset_connection" || op == "change_user"
		err = r.miscCommand(ctx, op, arg)
	case "send", "send_eval", "reap", "real_sleep", "sleep", "replace_column", "replace_result", "sorted_result", "enable_sorted_result", "disable_sorted_result", "connect", "connection", "disconnect", "dirty_close", "let", "inc", "dec", "eval", "source", "delimiter":
		if (op == "connect" || op == "connection" || op == "disconnect" || op == "dirty_close") && r.connectLog && r.queryLog {
			log := op + " " + arg
			if op == "dirty_close" {
				log = "disconnect " + arg
			}
			if op == "connect" {
				log = item.text
				if strings.HasPrefix(arg, "(") && strings.HasSuffix(arg, ")") {
					start := strings.IndexByte(log, '(')
					log = log[:start] + " " + arg[1:len(arg)-1]
				}
			}
			fmt.Fprintln(r.out, r.format.replace(log)+";")
		}
		check = op == "eval" || op == "connect" || op == "reap"
		err = r.action(ctx, op, arg, depth)
		if op == "let" && (err != nil || len(expect) > 0) {
			var sqlErr *pgconn.PgError
			check = err == nil || errors.As(err, &sqlErr)
		}
	default:
		if item.directive || strings.HasPrefix(op, "enable_") || strings.HasPrefix(op, "disable_") {
			err = r.command(op, arg)
		} else {
			err = r.sql(ctx, item.text)
			check = true
		}
	}
	if sending && err == nil {
		q := r.pending[r.conn]
		if q == nil {
			return scriptErrorf("expected SQL after --send")
		}
		q.expect = expect
		check = false
	} else if !check && err == nil && len(expect) > 0 {
		switch op {
		case "write_file", "cat_file", "hex_file", "remove_file", "require":
			// fileCommand checks the result itself.
		default:
			return scriptErrorf("expected a statement after --error")
		}
	}
	if check {
		err = r.checkError(expect, format, err)
		for setting, original := range r.restoreProperties {
			*setting = original
			delete(r.restoreProperties, setting)
		}
	}
	return errors.Join(err, r.out.Flush())
}

func (r *interpreter) action(ctx context.Context, op, arg string, depth int) error {
	switch op {
	case "send", "send_eval":
		r.sendExpand = op == "send_eval"
		r.sendNext = true
		return r.sql(ctx, arg)
	case "reap":
		result := r.pending[r.conn]
		if result == nil {
			return scriptErrorf("no pending query on current connection")
		}
		delete(r.pending, r.conn)
		err := result.render(r.takeFormat(result.text), r.resultLog, r.warnings, r.out)
		return r.queryDiagnostic(result.text, err)
	case "sorted_result":
		r.format.sorted = true
	case "enable_sorted_result":
		r.sortAll = true
	case "disable_sorted_result":
		r.sortAll = false
	case "replace_column", "replace_result":
		return r.replacements(op, arg)
	case "real_sleep", "sleep":
		arg, err := r.expand(arg)
		if err != nil {
			return err
		}
		d, err := time.ParseDuration(arg + "s")
		if err != nil || d < 0 {
			return scriptErrorf("invalid sleep duration %q", arg)
		}
		timer := time.NewTimer(d)
		defer timer.Stop()
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-timer.C:
			return nil
		}
	case "source":
		name, err := sourceFilename(arg)
		if err != nil {
			return err
		}
		path, err := r.expand(name)
		if err != nil {
			return err
		}
		return r.file(ctx, path, depth+1)
	case "delimiter":
		if arg == "" {
			return scriptErrorf("empty delimiter")
		}
		r.delimiter = arg
	case "connect":
		return r.connect(ctx, arg)
	case "connection", "disconnect", "dirty_close":
		c := r.sessions[arg]
		if c == nil {
			return scriptErrorf("unknown connection %s", arg)
		}
		if op == "connection" {
			r.conn = c
			r.vars["current_connection"] = arg
			return nil
		}
		if q := r.pending[c]; q != nil {
			if op != "dirty_close" || len(q.expect) > 0 {
				return scriptErrorf("connection %q has an unreaped query", arg)
			}
			delete(r.pending, c)
		}
		if r.conn == c {
			r.conn = nil
			r.vars["current_connection"] = "-closed_connection-"
		}
		delete(r.sessions, arg)
		if op == "dirty_close" {
			return c.abort()
		}
		return c.Close()
	case "let":
		name, value, ok := strings.Cut(arg, "=")
		name = strings.TrimSpace(name)
		key := strings.ToLower(strings.TrimPrefix(name, "$"))
		if !ok || key == "" || strings.ContainsAny(key, " \t\r\n") {
			return scriptErrorf("invalid assignment %q", arg)
		}
		// Native let accepts environment names such as @variable_env. Keep
		// them in this interpreter so concurrent cases have separate values.
		value, err := r.assignment(ctx, "$"+key, value)
		if err != nil {
			return err
		}
		r.vars[key] = value
	case "inc", "dec":
		if !varName.MatchString(arg) {
			return scriptErrorf("expected a variable: %q", arg)
		}
		key := strings.ToLower(arg[1:])
		n, err := strconv.ParseInt(strings.TrimSpace(r.vars[key]), 10, 64)
		if err != nil {
			return scriptErrorf("%v", err)
		}
		if op == "inc" {
			n++
		} else {
			n--
		}
		r.vars[key] = strconv.FormatInt(n, 10)
	case "eval":
		// pgtest checks the original eval text for automatic EXPLAIN.
		r.suppressExplain = r.suppressExplain || !explainable.MatchString(arg)
		text, err := r.expand(arg)
		if err != nil {
			return err
		}
		return r.sql(ctx, text)
	}
	return nil
}

func (r *interpreter) command(op, arg string) error {
	enabled := strings.HasPrefix(op, "enable_")
	var setting *bool
	switch op {
	case "enable_abort_on_error", "disable_abort_on_error":
		setting = &r.continueOnError
		enabled = !enabled
	case "enable_command_tag", "disable_command_tag":
		setting = &r.display.commandTag
	case "enable_query_log", "disable_query_log":
		setting = &r.queryLog
	case "enable_result_log", "disable_result_log":
		setting = &r.resultLog
	case "enable_warnings", "disable_warnings":
		setting = &r.warnings
	default:
		return scriptErrorf("unsupported directive: %s", op)
	}
	arg, _, _ = strings.Cut(arg, "#")
	arg = strings.TrimSpace(arg)
	if arg == "" {
		delete(r.restoreProperties, setting)
	} else if strings.EqualFold(arg, "ONCE") {
		if r.restoreProperties == nil {
			r.restoreProperties = make(map[*bool]bool)
		}
		if _, ok := r.restoreProperties[setting]; !ok {
			r.restoreProperties[setting] = *setting
		}
	} else {
		return scriptErrorf("unsupported %s argument %q", op, arg)
	}
	*setting = enabled
	return nil
}

func (r *interpreter) startQuery(ctx context.Context, text string, format resultFormat) error {
	if r.queryLog {
		fmt.Fprintln(r.out, format.replace(text)+r.delimiter)
		if err := r.out.Flush(); err != nil {
			return err
		}
	}
	if r.conn == nil {
		return scriptErrorf("no active connection")
	}
	return r.conn.ensureConnected(ctx)
}

func (r *interpreter) takeFormat(text string) resultFormat {
	format := r.format
	if r.scores != nil && r.out == r.scores.out {
		format.scores = r.scores
	}
	r.format = resultFormat{}
	format.sorted = format.sorted || (r.sortAll && !explainStatement.MatchString(text))
	format.display = r.display
	return format
}

func (r *interpreter) sql(ctx context.Context, text string) error {
	if r.require != "" {
		return r.requiredQuery(ctx, text)
	}
	if r.pending[r.conn] != nil {
		return scriptErrorf("connection has an unreaped query")
	}
	if r.sendExpand {
		r.sendExpand = false
		var err error
		text, err = r.expand(text)
		if err != nil {
			return err
		}
	}
	format := r.takeFormat(text)
	if format.explain != 0 && !r.suppressExplain && !r.sendNext && explainable.MatchString(text) {
		prefix := [...]string{"", "EXPLAIN BASIC ", "EXPLAIN ", "EXPLAIN EXTENDED_NOADDR "}[format.explain]
		plan := prefix + text
		if err := r.startQuery(ctx, plan, format); err != nil {
			return err
		}
		planFormat := format
		planFormat.sorted = false
		if err := executeSQL(ctx, r.conn, plan, planFormat, r.resultLog, r.warnings, r.out); err != nil {
			if err := r.checkError(nil, planFormat, err); err != nil {
				return err
			}
		}
	}

	if err := r.startQuery(ctx, text, format); err != nil {
		r.sendNext = false
		return err
	}
	text, err := r.files.serverQuery(text, false)
	if err != nil {
		return err
	}
	if r.sendNext {
		r.sendNext = false
		r.pending[r.conn] = r.conn.submit(ctx, text)
		return nil
	}
	err = executeSQL(ctx, r.conn, text, format, r.resultLog, r.warnings, r.out)
	return r.queryDiagnostic(text, err)
}

func (r *interpreter) queryDiagnostic(query string, err error) error {
	var dbErr *pgconn.PgError
	if r.queryLog && errors.As(err, &dbErr) {
		return fmt.Errorf("query failed: %s\n%w", query, err)
	}
	return err
}

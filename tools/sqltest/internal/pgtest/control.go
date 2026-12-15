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
	"os"
	"regexp"
	"strconv"
	"strings"
)

var (
	blockHeader = regexp.MustCompile(`(?is)^(if|while)\s*\((.*?)\)\s*(?:(\{)\s*(?:#[^\n]*)?)?$`)
	variable    = regexp.MustCompile(`^\$(?:[0-9]|[a-zA-Z_][a-zA-Z_0-9]*)`)
	varName     = regexp.MustCompile(`^\$[a-zA-Z_0-9]+$`)
	comparison  = regexp.MustCompile(`(?s)^(\$[a-zA-Z_0-9]+)\s*(<=|>=|==|!=|<|>)\s*(.+)$`)
)

func splitCommand(s string) (string, string) {
	i := strings.IndexAny(s, " \t\r\n(")
	if i < 0 {
		return strings.ToLower(s), ""
	}
	op := strings.ToLower(s[:i])
	if textPayload(op) {
		return op, strings.TrimLeft(s[i:], " \t\r\n")
	}
	return op, strings.TrimSpace(s[i:])
}

func textPayload(op string) bool {
	switch op {
	case "echo", "let", "eval", "send_eval", "query", "send", "query_vertical", "query_horizontal":
		return true
	}
	return false
}
func (r *interpreter) expand(s string) (string, error) {
	var result strings.Builder
	for len(s) > 0 {
		i := strings.IndexAny(s, `\$`)
		if i < 0 {
			result.WriteString(s)
			break
		}
		result.WriteString(s[:i])
		s = s[i:]
		if s[0] == '\\' && len(s) > 1 && strings.ContainsRune(`\$"`, rune(s[1])) {
			result.WriteByte(s[1])
			s = s[2:]
			continue
		}
		if name := variable.FindString(s); name != "" {
			result.WriteString(r.variable(name[1:]))
			s = s[len(name):]
			continue
		}
		result.WriteByte(s[0])
		s = s[1:]
	}
	return result.String(), nil
}

func (r *interpreter) variable(name string) string {
	name = strings.ToLower(name)
	if value, ok := r.vars[name]; ok {
		return value
	}
	return os.Getenv("SQLTEST_VAR_" + strings.ToUpper(name))
}

func (r *interpreter) condition(ctx context.Context, expr string) (bool, error) {
	expr = strings.TrimSpace(expr)
	negate := strings.HasPrefix(expr, "!")
	if negate {
		expr = strings.TrimSpace(expr[1:])
	}
	m := comparison.FindStringSubmatch(expr)
	if m == nil {
		s, err := r.assignment(ctx, "", expr)
		if err != nil {
			return false, err
		}
		n, err := strconv.ParseInt(strings.TrimSpace(s), 10, 64)
		truth := n != 0
		if err != nil {
			s = strings.TrimLeft(s, " \t\r\n+-")
			truth = len(s) != 0 && s[0] != '0'
		}
		return truth != negate, nil
	}
	if negate {
		return false, scriptErrorf("negation and comparison in the same condition")
	}
	a := r.variable(m[1][1:])
	rhs := strings.TrimSpace(m[3])
	if len(rhs) >= 2 && (rhs[0] == '\'' || rhs[0] == '"') && rhs[len(rhs)-1] == rhs[0] {
		rhs = rhs[1 : len(rhs)-1]
	}
	b, err := r.assignment(ctx, "", rhs)
	if err != nil {
		return false, err
	}
	x, xe := comparisonInteger(a)
	y, ye := comparisonInteger(b)
	if m[2] == "==" || m[2] == "!=" {
		equal := a == b
		if xe == nil {
			equal = ye == nil && x == y
		}
		return equal == (m[2] == "=="), nil
	}
	if xe != nil || ye != nil {
		return false, scriptErrorf("non-integer operands in condition %q", expr)
	}
	switch m[2] {
	case "<":
		return x < y, nil
	case "<=":
		return x <= y, nil
	case ">":
		return x > y, nil
	default:
		return x >= y, nil
	}
}

// pgtest accepts an integer prefix followed by a space or tab in comparisons.
func comparisonInteger(s string) (int64, error) {
	s = strings.TrimLeft(s, " \t\r\n")
	if i := strings.IndexAny(s, " \t"); i >= 0 {
		s = s[:i]
	}
	return strconv.ParseInt(s, 10, 64)
}

func (r *interpreter) control(ctx context.Context, path string, depth int, in *reader, header string, execute bool) error {
	m := blockHeader.FindStringSubmatch(header)
	if m[3] == "" {
		item, err := in.next(r.delimiter)
		if err != nil || !item.directive || item.text != "{" {
			return scriptErrorf("expected opening brace after %s", header)
		}
	}
	body := *in
	for {
		active := execute
		if active {
			var err error
			active, err = r.condition(ctx, m[2])
			if err != nil {
				return err
			}
		}
		*in = body
		if err := r.block(ctx, path, depth, in, true, active); err != nil {
			return err
		}
		if !active || strings.EqualFold(m[1], "if") {
			return nil
		}
	}
}

// pgtest splits comma-separated arguments before expanding variables. A leading
// quote changes the terminator of that field, so its contents can include commas.
func (r *interpreter) commaArgs(arg string) ([]string, error) {
	var args []string
	for {
		arg = strings.TrimLeft(arg, " ")
		delimiter := ","
		if len(arg) > 0 && strings.ContainsRune("'\"`", rune(arg[0])) {
			delimiter, arg = arg[:1], arg[1:]
		}
		field, rest, more := strings.Cut(arg, delimiter)
		if delimiter != "," {
			_, rest, more = strings.Cut(rest, ",")
		}
		value, err := r.expand(field)
		if err != nil {
			return nil, err
		}
		args = append(args, value)
		arg = rest
		if !more {
			return args, nil
		}
	}
}

func (r *interpreter) connect(ctx context.Context, arg string) error {
	if strings.HasPrefix(arg, "(") {
		if !strings.HasSuffix(arg, ")") {
			return scriptErrorf("expected connect (name,host,user,password,database,port)")
		}
		arg = arg[1 : len(arg)-1]
	}
	args, err := r.commaArgs(arg)
	if err != nil {
		return err
	}
	if len(args) < 1 || len(args) > 8 || (len(args) == 1 && len(strings.Fields(args[0])) != 1) {
		return scriptErrorf("unsupported connect argument count %d", len(args))
	}
	var params [8]string
	copy(params[:], args)
	name := params[0]
	if name == "" || r.sessions[name] != nil {
		return scriptErrorf("invalid or duplicate connection %q", name)
	}
	cfg := r.config
	if len(args) > 1 {
		if params[1] != "" && params[1] != "localhost" && params[1] != "127.0.0.1" || params[5] != "" && params[5] != strconv.Itoa(int(cfg.Port)) || params[6] != "" || params[7] != "" && !strings.EqualFold(params[7], "TCP") {
			return scriptErrorf("connect requires the worker's local TCP endpoint")
		}
		if params[2] != "" {
			cfg.User, cfg.Password = params[2], params[3]
		}
		if params[4] != "" && params[4] != "*NO-ONE*" {
			cfg.Database = params[4]
		}
	}
	c, err := openSession(ctx, cfg)
	if err != nil {
		return err
	}
	r.sessions[name] = c
	r.vars["current_connection"] = name
	r.conn = c
	return nil
}

// Keep the buffer for repeated "let $v=$v..." assignments. Strings returned by
// Builder stay valid when another variable saves an earlier value.
func (r *interpreter) expandAssignment(target, raw string) (string, error) {
	if target == "" || !strings.EqualFold(variable.FindString(raw), target) {
		delete(r.appendBuffers, target)
		return r.expand(raw)
	}
	tail, err := r.expand(raw[len(target):])
	if err != nil {
		return "", err
	}
	if r.appendBuffers == nil {
		r.appendBuffers = make(map[string]*strings.Builder)
	}
	b := r.appendBuffers[target]
	if b == nil {
		b = new(strings.Builder)
		r.appendBuffers[target] = b
	}
	current := r.variable(target[1:])
	if b.String() != current {
		b.Reset()
		b.WriteString(current)
	}
	b.WriteString(tail)
	return b.String(), nil
}

func (r *interpreter) assignment(ctx context.Context, target, raw string) (string, error) {
	raw = strings.TrimLeft(raw, " \t\r\n")
	backtick := strings.HasPrefix(raw, "`")
	if backtick {
		raw = strings.TrimRight(raw, " \t\r\n")
		if len(raw) < 2 || raw[len(raw)-1] != '`' {
			return "", scriptErrorf("unterminated query expression")
		}
		raw = raw[1 : len(raw)-1]
	}
	value, err := r.expandAssignment(target, raw)
	if err != nil {
		return "", err
	}
	if backtick {
		return r.readValue(ctx, value, "", 1)
	}
	name, params, ok := strings.Cut(value, "(")
	if !ok || (!strings.EqualFold(name, "query_get_value") && !strings.EqualFold(name, "query_digest")) {
		return value, nil
	}
	params, ok = strings.CutSuffix(strings.TrimRight(params, " \t\r\n"), ")")
	if !ok {
		return "", scriptErrorf("invalid %s arguments", name)
	}
	args, err := r.commaArgs(params)
	if err != nil {
		return "", err
	}
	if strings.EqualFold(name, "query_digest") {
		if len(args) != 1 || args[0] == "" {
			return "", scriptErrorf("query_digest expects a single query")
		}
		if err := r.requireQuerySession(ctx, name); err != nil {
			return "", err
		}
		return r.conn.queryDigest(ctx, args[0])
	}
	if len(args) != 3 || args[0] == "" || args[1] == "" {
		return "", scriptErrorf("query_get_value expects query,column,row")
	}
	row, err := strconv.Atoi(strings.TrimSpace(args[2]))
	if err != nil || row < 0 {
		return "", scriptErrorf("invalid query_get_value row %q", args[2])
	}
	return r.readValue(ctx, args[0], args[1], row)
}

func (r *interpreter) readValue(ctx context.Context, query, column string, row int) (string, error) {
	if err := r.requireQuerySession(ctx, "query_get_value"); err != nil {
		return "", err
	}
	return r.conn.readValue(ctx, query, column, row)
}

func (r *interpreter) requireQuerySession(ctx context.Context, name string) error {
	if r.conn == nil || r.pending[r.conn] != nil {
		return scriptErrorf("%s requires an active connection without a pending query", name)
	}
	return r.conn.ensureConnected(ctx)
}

// Mysqltest's parsing-off region can contain text that is neither SQL nor a
// directive. Consume complete lines until parsing is enabled again.
func skipUnparsed(in *reader) error {
	for in.input != "" {
		line := strings.TrimSpace(in.consume(lineEnd(in.input)))
		if strings.EqualFold(line, "--enable_parsing") {
			return nil
		}
	}
	return scriptErrorf("missing --enable_parsing")
}

// Both SQL expressions in backticks and variable comparisons can span lines.
func multilineControl(in *reader, op, arg, line string) (statement, bool, error) {
	if (op != "if" && op != "while") || !strings.HasPrefix(arg, "(") || blockHeader.MatchString(line) {
		return statement{}, false, nil
	}
	n := lineEnd(in.input)
	for n < len(in.input) {
		n += lineEnd(in.input[n:])
		header := strings.TrimSpace(in.input[:n])
		if m := blockHeader.FindStringSubmatch(header); m != nil && strings.Count(m[2], "`")%2 == 0 {
			item := statement{text: header, line: in.line, directive: true}
			in.consume(n)
			return item, true, nil
		}
	}
	return statement{line: in.line}, true, scriptErrorf("unterminated %s condition", op)
}

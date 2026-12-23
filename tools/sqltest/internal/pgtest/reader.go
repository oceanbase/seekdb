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

// Package pgtest reads pgtest cases and records their SQL output.
package pgtest

import (
	"io"
	"strings"
)

type reader struct {
	noBackslashEscapes bool
	trailingSpace      byte
	version            int
	input              string
	line               int
}

type statement struct {
	literal   bool
	text      string
	line      int
	directive bool
	body      string
}

func space(c byte) bool { return c == ' ' || c == '\t' || c == '\n' || c == '\r' }
func comment(s string) bool {
	return strings.HasPrefix(s, "#") && !strings.HasPrefix(s, "#>") || strings.HasPrefix(s, "--") && (len(s) == 2 || space(s[2]))
}

func (r *reader) consume(n int) string {
	text := r.input[:n]
	r.line += strings.Count(text, "\n")
	r.input = r.input[n:]
	return text
}

func lineEnd(s string) int {
	if n := strings.IndexByte(s, '\n'); n >= 0 {
		return n + 1
	}
	return len(s)
}

func (r *reader) next(delimiter string) (statement, error) {
	item, err := r.nextCommand(delimiter)
	if err != nil {
		return item, err
	}
	// The scanner sees literal CRLF while looking for adjacent newlines.
	// Normalize the command text only after determining its boundaries.
	item.text = strings.ReplaceAll(item.text, "\r\n", "\n")
	if !item.directive && !item.literal && r.version == 1 {
		item.text = formatV1(item.text)
	}
	op, arg := splitCommand(item.text)
	if op != "write_file" {
		return item, nil
	}
	fields := strings.Fields(arg)
	if len(fields) < 1 || len(fields) > 2 {
		return item, scriptErrorf("invalid write_file arguments %q", arg)
	}
	marker := "EOF"
	if len(fields) == 2 {
		marker = fields[1]
	}
	if !item.directive {
		end := lineEnd(r.input)
		if strings.TrimSpace(r.input[:end]) != "" {
			return item, scriptErrorf("unexpected text after write_file")
		}
		r.consume(end)
	}
	end := strings.Index(r.input, marker)
	if end < 0 {
		return item, scriptErrorf("missing write_file delimiter %q", marker)
	}
	item.body = strings.ReplaceAll(r.consume(end), "\r\n", "\n")
	r.consume(len(marker))
	return item, nil
}

func (r *reader) nextCommand(delimiter string) (statement, error) {
	last := r.trailingSpace
	r.trailingSpace = 0
	for len(r.input) > 0 {
		c := r.input[0]
		if space(c) {
			r.consume(1)
			if c == '\n' && last == '\n' && (r.version == 2 || r.version == 4) {
				return statement{line: r.line - 1, literal: true}, nil
			}
			last = c
			continue
		}
		if strings.HasPrefix(r.input, "--") && comment(r.input) {
			r.consume(lineEnd(r.input))
			last = 0
			continue
		}
		if r.input[0] == '#' {
			item := statement{line: r.line}
			line := r.consume(lineEnd(r.input))
			s := strings.TrimRight(line, "\r\n")
			if strings.HasSuffix(line, "\n") && strings.HasPrefix(s, "##") && (r.version == 2 || r.version == 4) {
				item.text = s
				item.literal = true
				return item, nil
			}
			last = 0
			continue
		}
		break
	}
	if r.input == "" {
		r.trailingSpace = last
		return statement{}, io.EOF
	}
	item := statement{line: r.line}
	if strings.HasPrefix(r.input, "--") {
		item.directive = true
		line := strings.TrimRight(r.consume(lineEnd(r.input))[2:], "\r\n")
		item.text = strings.TrimSpace(line)
		if op, _ := splitCommand(item.text); textPayload(op) {
			item.text = strings.TrimLeft(line, " \t")
		}
		return item, nil
	}
	line := strings.TrimSpace(r.input[:lineEnd(r.input)])
	op, arg := splitCommand(line)
	if item, handled, err := multilineControl(r, op, arg, line); handled {
		return item, err
	}
	if (line[0] == '{' || line[0] == '}') && len(line) > 1 {
		rest := strings.TrimSpace(line[1:])
		if strings.HasPrefix(rest, "#") {
			item.directive = true
			item.text = line[:1]
			r.consume(lineEnd(r.input))
			return item, nil
		}
		if strings.HasPrefix(rest, "--") {
			item.directive = true
			item.text = r.consume(1)
			return item, nil
		}
	}
	if line == "{" || line == "}" || blockHeader.MatchString(line) {
		item.directive = true
		item.text = line
		n := lineEnd(r.input)
		if (line == "}" || strings.HasSuffix(line, "{")) && r.input[n-1] == '\n' {
			n--
		}
		r.consume(n)
		return item, nil
	}
	s := r.input
	var quote byte
	var blockComment bool
	textArgument := op == "let" || op == "echo" || op == "die" || op == "skip"
	for i := 0; i < len(s); {
		c := s[i]
		if quote != 0 {
			i++
			if c == '\\' && !r.noBackslashEscapes && quote != '`' && i < len(s) {
				i++
				continue
			}
			if c == quote {
				if i < len(s) && s[i] == quote {
					i++
					continue
				}
				quote = 0
			}
			continue
		}
		if blockComment {
			if strings.HasPrefix(s[i:], "*/") {
				blockComment = false
				i += 2
			} else {
				i++
			}
			continue
		}
		if strings.HasPrefix(s[i:], delimiter) {
			item.text = s[:i]
			r.consume(i + len(delimiter))
			return item, nil
		}
		if !textArgument && comment(s[i:]) {
			i += lineEnd(s[i:])
			continue
		}
		if !textArgument && i > 0 && s[i-1] == '\n' && strings.HasPrefix(s[i:], "--") {
			return item, scriptErrorf("missing delimiter before directive")
		}
		if c == '\'' || c == '"' || c == '`' {
			quote = c
			i++
			continue
		}
		if !textArgument && strings.HasPrefix(s[i:], "/*") {
			blockComment = true
			i += 2
			continue
		}
		i++
	}
	return item, scriptErrorf("unterminated statement (expected %q)", delimiter)
}

// Result format 1 collapses indentation and blank lines in logged statements,
// except within quoted text and immediately following a closing quote.
func formatV1(s string) string {
	if !strings.Contains(s, "\n") {
		return s
	}
	var b strings.Builder
	for i := 0; i < len(s); {
		ch := s[i]
		if ch == '\'' || ch == '"' || ch == '`' {
			n := strings.IndexByte(s[i+1:], ch)
			if n < 0 {
				b.WriteString(s[i:])
				break
			}
			b.WriteString(s[i : i+n+2])
			i += n + 2
			if i < len(s) && s[i] == '\n' {
				b.WriteByte('\n')
				i++
			}
			continue
		}
		b.WriteByte(ch)
		i++
		if ch == '\n' {
			for i < len(s) && space(s[i]) {
				i++
			}
		}
	}
	return b.String()
}

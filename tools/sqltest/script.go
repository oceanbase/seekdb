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
	"fmt"
	"regexp"
	"strings"
)

type step struct {
	line     int
	command  string // empty for a SQL statement
	text     string
	send     bool
	expected string
}

var sqlState = regexp.MustCompile("^[A-Z0-9]{5}$")

// Only --name at the beginning of a line is a directive. "-- text"
// remains an ordinary SQL comment.
func directive(line string) bool {
	return len(line) > 2 && strings.HasPrefix(line, "--") && line[2] > ' '
}

func parseDirective(line string, lineNo int, next *step) (*step, error) {
	if next.line != 0 {
		return nil, fmt.Errorf("%d: missing semicolon before directive", lineNo)
	}
	fields := strings.Fields(line[2:])
	cmd := fields[0]
	var arg string
	switch cmd {
	case "send":
		if len(fields) != 1 || next.send {
			return nil, fmt.Errorf("%d: invalid or duplicate --send", lineNo)
		}
		next.send = true
		return nil, nil
	case "error":
		if len(fields) != 2 || !sqlState.MatchString(fields[1]) || next.expected != "" {
			return nil, fmt.Errorf("%d: expected one --error SQLSTATE", lineNo)
		}
		next.expected = fields[1]
		return nil, nil
	case "connect", "switch", "disconnect":
		if len(fields) != 2 {
			return nil, fmt.Errorf("%d: --%s requires a session name", lineNo, cmd)
		}
		arg = fields[1]
	case "reap", "kill", "shutdown", "start":
		if len(fields) != 1 {
			return nil, fmt.Errorf("%d: --%s takes no arguments", lineNo, cmd)
		}
	default:
		return nil, fmt.Errorf("%d: unknown directive --%s", lineNo, cmd)
	}
	if next.send || next.expected != "" {
		return nil, fmt.Errorf("%d: expected SQL before --%s", lineNo, cmd)
	}
	return &step{line: lineNo, command: cmd, text: arg}, nil
}

func parseScript(source string) ([]step, error) {
	var steps []step
	var next step
	var quote byte
	var block bool
	var start, offset, lineNo int
	for line := range strings.SplitAfterSeq(source, "\n") {
		lineNo++
		if strings.IndexByte(line, 0) >= 0 {
			return nil, fmt.Errorf("%d: NUL in SQL script", lineNo)
		}
		base := offset
		offset += len(line)
		trim := strings.TrimSpace(line)
		if quote == 0 && !block && directive(trim) {
			command, err := parseDirective(trim, lineNo, &next)
			if err != nil {
				return nil, err
			}
			if command != nil {
				steps = append(steps, *command)
			}
			continue
		}

		// Follow SeekDB's default SQL quoting and comment rules. Slice the
		// original source to preserve whitespace, hints and string contents.
		for i := 0; i < len(line); i++ {
			c := line[i]
			if block {
				if strings.HasPrefix(line[i:], "*/") {
					block = false
					i++
				}
				continue
			}
			if quote != 0 {
				switch {
				case c == '\\' && quote != '`':
					i++
				case c == quote:
					if i+1 < len(line) && line[i+1] == quote {
						i++
					} else {
						quote = 0
					}
				}
				continue
			}
			if strings.ContainsRune(" \t\n\r\v\f", rune(c)) {
				continue
			}
			if c == '#' || (strings.HasPrefix(line[i:], "--") && (i+2 == len(line) || line[i+2] <= ' ')) {
				break
			}
			if strings.HasPrefix(line[i:], "/*") {
				block = true
				i++
				continue
			}
			if c == ';' {
				if next.line != 0 {
					next.text = source[start : base+i]
					steps = append(steps, next)
					next = step{}
				}
				continue
			}
			if next.line == 0 {
				start = base + i
				next.line = lineNo
			}
			if c == '\'' || c == '"' || c == '`' {
				quote = c
			}
		}
	}
	if block || quote != 0 {
		return nil, fmt.Errorf("%d: unterminated quote or block comment", lineNo)
	}
	if next.line != 0 {
		next.text = strings.TrimSpace(source[start:])
		steps = append(steps, next)
	} else if next.send || next.expected != "" {
		return nil, fmt.Errorf("%d: expected SQL after modifier", lineNo)
	}
	return steps, nil
}

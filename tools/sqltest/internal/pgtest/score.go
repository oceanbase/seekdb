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
	"io"
	"regexp"
	"strings"
)

type ResultOptions struct {
	IgnoreTrailingSpace bool
	ScoreDecimals       int
}

var jsonScore = regexp.MustCompile(`("(?:_score|_keyword_score|_semantic_score)"[ \t]*:[ \t]*)(-?[0-9]+\.[0-9]+)`)
var scoreDecimal = regexp.MustCompile(`^-?[0-9]+\.[0-9]+$`)

type scoreColumns []int

// scoreOutput records score columns only for row offsets actually emitted by the renderer.
type scoreOutput struct {
	dest    io.Writer
	out     *bufio.Writer
	written int64
	rows    map[int64]scoreColumns
}

func (s *scoreOutput) Write(p []byte) (int, error) {
	n, err := s.dest.Write(p)
	s.written += int64(n)
	return n, err
}

func namedScoreColumns(fields []string) scoreColumns {
	var cols scoreColumns
	for i, name := range fields {
		switch name {
		case "_score", "_semantic_score", "_keyword_score":
			cols = append(cols, i)
		}
	}
	return cols
}

func truncateScore(s string, digits int) string {
	if !scoreDecimal.MatchString(s) {
		return s
	}
	end := strings.IndexByte(s, '.') + 1 + digits
	if end < len(s) {
		return s[:end]
	}
	return s
}

func (cols scoreColumns) normalize(line string, digits int) string {
	line = jsonScore.ReplaceAllStringFunc(line, func(field string) string {
		start := strings.LastIndexByte(field, ':') + 1
		for start < len(field) && (field[start] == ' ' || field[start] == '\t') {
			start++
		}
		return field[:start] + truncateScore(field[start:], digits)
	})
	if len(cols) == 0 {
		return line
	}
	content := strings.TrimRight(line, "\r\n")
	fields := strings.Split(content, "\t")
	for _, i := range cols {
		if i < len(fields) {
			fields[i] = truncateScore(fields[i], digits)
		}
	}
	return strings.Join(fields, "\t") + line[len(content):]
}

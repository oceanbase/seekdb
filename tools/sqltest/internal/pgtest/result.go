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
	"strconv"
	"strings"
)

type resultFormat struct {
	scores *scoreOutput
	display
	regex    []regexSubstitution
	digits   *int
	sorted   bool
	columns  map[int]string
	replacer *strings.Replacer
}

func (f resultFormat) replace(s string) string {
	s = f.applyRegex(s)
	if f.digits != nil {
		s = roundNumbers(s, *f.digits)
	}
	if f.replacer != nil {
		s = f.replacer.Replace(s)
	}
	return s
}

func (r *interpreter) replacements(op, arg string) error {
	var pairs []string
	for rest := strings.TrimSpace(arg); rest != ""; rest = strings.TrimSpace(rest) {
		var word string
		if rest[0] == '\'' || rest[0] == '"' {
			end := strings.IndexByte(rest[1:], rest[0])
			if end < 0 {
				return scriptErrorf("unterminated replacement string")
			}
			word = rest[1 : 1+end]
			rest = rest[end+2:]
			if rest != "" && !space(rest[0]) {
				return scriptErrorf("expected space after replacement string")
			}
		} else {
			end := strings.IndexAny(rest, " \t")
			if end < 0 {
				end = len(rest)
			}
			word = rest[:end]
			rest = rest[end:]
		}
		value, err := r.expand(word)
		if err != nil {
			return err
		}
		pairs = append(pairs, value)
	}
	if len(pairs) == 0 || len(pairs)%2 != 0 {
		return scriptErrorf("%s requires pairs", op)
	}
	if op == "replace_result" {
		for i := 0; i < len(pairs); i += 2 {
			if pairs[i] == "" {
				return scriptErrorf("empty search text")
			}
		}
		r.format.replacer = strings.NewReplacer(pairs...)
		return nil
	}
	columns := make(map[int]string)
	for i := 0; i < len(pairs); i += 2 {
		n, err := strconv.Atoi(pairs[i])
		if err != nil || n < 1 {
			return scriptErrorf("invalid column number %q", pairs[i])
		}
		columns[n-1] = pairs[i+1]
	}
	r.format.columns = columns
	return nil
}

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
	"fmt"
	"regexp"
	"strconv"
	"strings"

	"github.com/dlclark/regexp2"
)

// Display settings persist until changed. Replacement commands apply to the
// next statement and are copied into its resultFormat before execution.
type display struct {
	version, explain         int
	vertical, metadata, info bool
	track                    bool
}

type regexSubstitution struct {
	pattern     *regexp2.Regexp
	replacement string
}

func regexPart(s string, delim byte) (string, string, bool) {
	var part strings.Builder
	for i := 0; i < len(s); i++ {
		if s[i] == delim {
			return part.String(), s[i+1:], true
		}
		if s[i] == '\\' && i+1 < len(s) {
			if s[i+1] != delim {
				part.WriteByte(s[i])
			}
			i++
		}
		part.WriteByte(s[i])
	}
	return "", "", false
}

var groupRef = regexp.MustCompile(`\\([0-9])`)

// regexp2 supports atomic groups. PCRE atom{n,m}+ is equivalent to
// (?>atom{n,m}); keep escapes, character classes and nested groups intact.
var patternToken = regexp.MustCompile(`(?s)\\(?:[pP]\{[^}]*\}|x[[:xdigit:]]{2}|u[[:xdigit:]]{4}|[1-9][0-9]*|.)|\[\^?\]?(?:\\.|[^\]\\])*\]|(?:[?*+]|\{[0-9]+(?:,[0-9]*)?\})\+|.`)

func atomicRepetitions(pattern string) string {
	var out []byte
	var groups []int
	atom := 0
	for _, token := range patternToken.FindAllString(pattern, -1) {
		switch {
		case token == "(":
			groups = append(groups, len(out))
		case token == ")" && len(groups) > 0:
			atom = groups[len(groups)-1]
			groups = groups[:len(groups)-1]
		case len(token) > 1 && token[len(token)-1] == '+' && strings.ContainsRune("?*+{", rune(token[0])):
			body := string(out[atom:])
			out = append(out[:atom], "(?>"...)
			out = append(out, body...)
			out = append(out, token[:len(token)-1]...)
			out = append(out, ')')
			continue
		default:
			atom = len(out)
		}
		out = append(out, token...)
	}
	return string(out)
}

func (r *interpreter) setRegex(arg string) error {
	// A variable may supply the whole substitution specification.
	if varName.MatchString(arg) {
		var err error
		if arg, err = r.expand(arg); err != nil {
			return err
		}
	}
	var subs []regexSubstitution
	for arg = strings.TrimSpace(arg); arg != ""; arg = strings.TrimSpace(arg) {
		delim := arg[0]
		pattern, rest, ok := regexPart(arg[1:], delim)
		if !ok {
			return scriptErrorf("unterminated replace_regex pattern")
		}
		replacement, rest, ok := regexPart(rest, delim)
		if !ok {
			return scriptErrorf("unterminated replace_regex replacement")
		}
		var flags regexp2.RegexOptions
		for len(rest) > 0 && !space(rest[0]) && rest[0] != delim && rest[0] != ';' {
			switch rest[0] {
			case 'g':
			case 'i':
				flags |= regexp2.IgnoreCase
			default:
				return scriptErrorf("invalid replace_regex flag %q", rest[0])
			}
			rest = rest[1:]
		}
		re, err := regexp2.Compile(pattern, flags)
		if err != nil && strings.Contains(pattern, "+") {
			re, err = regexp2.Compile(atomicRepetitions(pattern), flags)
		}
		if err != nil {
			return scriptErrorf("replace_regex: %s", err)
		}
		replacement = groupRef.ReplaceAllStringFunc(strings.ReplaceAll(replacement, "$", "$$"), func(s string) string { return "${" + s[1:] + "}" })
		subs = append(subs, regexSubstitution{re, replacement})
		arg = strings.TrimSpace(rest)
		if delim != ';' {
			arg = strings.TrimSpace(strings.TrimPrefix(arg, ";"))
		}
		if strings.HasPrefix(arg, "#") && delim != '#' {
			break
		}
	}
	r.format.regex = subs
	return nil
}

func (f resultFormat) applyRegex(s string) string {
	for _, pair := range f.regex {
		s, _ = pair.pattern.Replace(s, pair.replacement, -1, -1)
	}
	return s
}

var fractional = regexp.MustCompile(`[0-9]+(?:\.[0-9]+(?:[eE][+-]?[0-9]+)?|[eE][0-9]+)`)

func roundNumbers(value string, digits int) string {
	return fractional.ReplaceAllStringFunc(value, func(s string) string {
		v, err := strconv.ParseFloat(s, 64)
		if err != nil {
			return s
		}
		p := digits
		if dot := strings.IndexByte(s, '.'); dot >= 0 {
			end := len(s)
			if exponent := strings.IndexAny(s, "Ee"); exponent >= 0 {
				end = exponent
			}
			p = min(p, end-dot-1)
		}
		if v >= 1e10 {
			return strconv.FormatFloat(v, 'e', p, 64)
		}
		out := strconv.FormatFloat(v, 'f', p, 64)
		if p > 0 {
			out = strings.TrimRight(strings.TrimRight(out, "0"), ".")
		}
		return out
	})
}

func (r *interpreter) formatCommand(op, arg string) (bool, error) {
	switch op {
	case "result_format", "explain_protocol":
		n, err := strconv.Atoi(arg)
		if err != nil || (op == "result_format" && (n < 1 || n > 4)) || (op == "explain_protocol" && (n < 0 || n > 3)) {
			return true, scriptErrorf("invalid %s %q", op, arg)
		}
		if op == "result_format" {
			r.display.version = n
		} else {
			r.display.explain = n
		}
		_, err = fmt.Fprintf(r.out, "%s: %d\n", op, n)
		return true, err
	case "replace_regex":
		return true, r.setRegex(arg)
	case "replace_numeric_round":
		n, err := strconv.Atoi(arg)
		if err != nil || n < 0 || n > 16 {
			return true, scriptErrorf("invalid numeric precision %q", arg)
		}
		r.format.digits = &n
	case "enable_ps_protocol", "disable_ps_protocol":
		// Enabling restores the startup protocol, which is text in sqltest.
		return true, nil
	case "vertical_results", "horizontal_results":
		r.display.vertical = op == "vertical_results"
	case "enable_metadata", "disable_metadata":
		r.display.metadata = op == "enable_metadata"
	case "enable_session_track_info", "disable_session_track_info":
		r.display.track = op == "enable_session_track_info"
	case "enable_info", "disable_info":
		r.display.info = op == "enable_info"
	default:
		return false, nil
	}
	return true, nil
}

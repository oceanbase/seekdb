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
	"bytes"
	"context"
	"crypto/md5"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"github.com/jackc/pgx/v5/pgconn"
)

// Each logical filename written by a case has a private backing file. The
// filename seen in query logs remains the one used by the original test.
type caseFiles struct {
	root, dir string
	paths     map[string]string
	dirs      map[string]caseDir
}

type caseDir struct {
	path      string
	temporary bool
}

func (f *caseFiles) writable(name string) (string, error) {
	abs := f.resolve(name)
	if path, dir := f.mappedDir(abs); dir != nil {
		if !dir.temporary {
			return "", fmt.Errorf("read-only fixture %q", name)
		}
		return path, nil
	}
	if f.paths == nil {
		f.paths = make(map[string]string)
	}
	if f.paths[abs] == "" {
		f.paths[abs] = filepath.Join(f.dir, fmt.Sprintf("%d-%s", len(f.paths), filepath.Base(abs)))
	}
	return f.paths[abs], nil
}

func (f *caseFiles) resolve(name string) string {
	if filepath.IsAbs(name) {
		return filepath.Clean(name)
	}
	return filepath.Join(f.root, name)
}

func (f *caseFiles) mappedDir(path string) (string, *caseDir) {
	if len(f.dirs) == 0 {
		return "", nil
	}
	for dir := path; ; dir = filepath.Dir(dir) {
		if physical, ok := f.dirs[dir]; ok {
			suffix, _ := filepath.Rel(dir, path)
			return filepath.Join(physical.path, suffix), &physical
		}
		if dir == filepath.Dir(dir) {
			return "", nil
		}
	}
}

func (f *caseFiles) readable(name string) string {
	path := f.resolve(name)
	if private := f.paths[path]; private != "" {
		return private
	}
	if mapped, dir := f.mappedDir(path); dir != nil {
		return mapped
	}
	return path
}

// Scan significant tokens so a filename in quoted data, an identifier or a
// comment is never mistaken for a file operand in the SQL being executed.
func sqlTokenEnd(s string, i int, noBackslash bool) int {
	c := s[i]
	if c == '\'' || c == '"' || c == '`' {
		for j := i + 1; j < len(s); j++ {
			if s[j] == '\\' && c != '`' && !noBackslash {
				j++
				continue
			}
			if s[j] == c {
				if j+1 < len(s) && s[j+1] == c {
					j++
					continue
				}
				return j + 1
			}
		}
		return len(s)
	}
	if strings.HasPrefix(s[i:], "/*") {
		n := strings.Index(s[i+2:], "*/")
		if n < 0 {
			return len(s)
		}
		return i + 2 + n + 2
	}
	if c == '#' || (strings.HasPrefix(s[i:], "--") && (i+2 == len(s) || s[i+2] <= ' ')) {
		return i + lineEnd(s[i:])
	}
	if nameByte(c) {
		j := i + 1
		for j < len(s) && nameByte(s[j]) {
			j++
		}
		return j
	}
	return i + 1
}

func nameByte(c byte) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '_' || c == '$' || c >= 128
}

// Undo one level of SQL string quoting before mapping a filename or examining
// the statement text in PREPARE ... FROM '...'.
func sqlStringValue(token string, noBackslash bool) string {
	quote := token[0]
	var value strings.Builder
	for i := 1; i < len(token)-1; i++ {
		c := token[i]
		if c == quote && token[i+1] == quote {
			i++
		} else if c == '\\' && !noBackslash && i+1 < len(token)-1 {
			i++
			c = token[i]
			switch c {
			case '0':
				c = 0
			case 'b':
				c = '\b'
			case 'n':
				c = '\n'
			case 'r':
				c = '\r'
			case 't':
				c = '\t'
			case 'Z':
				c = 26
			case '%', '_':
				value.WriteByte('\\')
			}
		}
		value.WriteByte(c)
	}
	return value.String()
}

func (f *caseFiles) serverQuery(query string, noBackslash bool) (string, error) {
	if len(f.paths) == 0 && len(f.dirs) == 0 {
		return query, nil
	}
	var out strings.Builder
	var prev, beforePrev, command string
	var loadData bool
	last := 0
	for i := 0; i < len(query); {
		end := sqlTokenEnd(query, i, noBackslash)
		token := query[i:end]
		i = end
		if space(token[0]) || token[0] == '#' || strings.HasPrefix(token, "/*") || strings.HasPrefix(token, "--") && len(token) > 2 {
			continue
		}
		if token == ";" {
			prev, beforePrev, command = "", "", ""
			loadData = false
			continue
		}
		if command == "" {
			command = token
		}
		if strings.EqualFold(prev, "LOAD") && (strings.EqualFold(token, "DATA") || strings.EqualFold(token, "XML")) {
			loadData = true
		}
		if len(token) >= 2 && (token[0] == '\'' || token[0] == '"') && token[len(token)-1] == token[0] {
			prepared := strings.EqualFold(command, "PREPARE") && strings.EqualFold(prev, "FROM")
			output := strings.EqualFold(beforePrev, "INTO") && (strings.EqualFold(prev, "OUTFILE") || strings.EqualFold(prev, "DUMPFILE"))
			input := loadData && strings.EqualFold(prev, "INFILE") || strings.EqualFold(beforePrev, "LOAD_FILE") && prev == "("
			if prepared || output || input {
				value := sqlStringValue(token, noBackslash)
				var mapped string
				if prepared {
					var err error
					mapped, err = f.serverQuery(value, noBackslash)
					if err != nil {
						return "", err
					}
				} else {
					if output {
						if _, dir := f.mappedDir(f.resolve(value)); dir != nil && !dir.temporary {
							return "", scriptErrorf("cannot write to fixture %q", value)
						}
					}
					if path := f.readable(value); path != f.resolve(value) {
						mapped = filepath.ToSlash(path)
					} else {
						mapped = value
					}
				}
				if mapped != value {
					if !noBackslash {
						mapped = strings.ReplaceAll(mapped, "\\", "\\\\")
					}
					quote := token[:1]
					out.WriteString(query[last : end-len(token)+1])
					out.WriteString(strings.ReplaceAll(mapped, quote, quote+quote))
					out.WriteString(quote)
					last = end
				}
			}
		}
		beforePrev, prev = prev, token
	}
	if last == 0 {
		return query, nil
	}
	out.WriteString(query[last:])
	return out.String(), nil
}

// temp_dir allocates a fresh directory on each call. Keep its logical name
// in query logs while both SQL and file assertions use the case-private path.
func (r *interpreter) directoryCommand(op, arg string) error {
	args := strings.Fields(arg)
	if len(args) == 0 {
		return scriptErrorf("%s requires a directory", op)
	}
	for i, a := range args {
		name, err := r.expand(a)
		if err != nil {
			return err
		}
		args[i] = name
	}
	dir := r.files.resolve(args[0])
	if op == "list_files" {
		return r.listFiles(args)
	}

	if r.files.dirs == nil {
		r.files.dirs = make(map[string]caseDir)
	}
	if op == "fixture_dir" {
		if len(args) != 2 {
			return scriptErrorf("fixture_dir requires a logical name and fixture directory")
		}
		path := r.files.resolve(args[1])
		info, err := os.Stat(path)
		if err != nil {
			return err
		}
		if !info.IsDir() {
			return fmt.Errorf("%q is not a directory", path)
		}
		r.files.dirs[dir] = caseDir{path: path}
		return nil
	}
	if len(args) != 1 {
		return scriptErrorf("temp_dir requires one logical name")
	}
	name := args[0]
	if !filepath.IsLocal(name) || name == "." || filepath.Base(name) != name {
		return scriptErrorf("temp_dir requires a single directory name")
	}
	path := filepath.Join(r.files.dir, "dirs", name)
	if old := r.files.dirs[dir]; old.temporary {
		if err := os.RemoveAll(old.path); err != nil {
			return err
		}
	}
	if err := os.MkdirAll(path, 0700); err != nil {
		return err
	}
	r.files.dirs[dir] = caseDir{path: path, temporary: true}
	return nil
}

func (r *interpreter) listFiles(args []string) error {
	if len(args) > 2 || (len(args) == 2 && args[1] != "contents" && args[1] != "sorted_contents" && args[1] != "md5") {
		return scriptErrorf("invalid list_files arguments")
	}
	name := args[0]
	path := r.files.readable(name)
	var paths []string
	dir, pattern := path, "*"
	var info os.FileInfo
	var err error
	// Windows rejects '*' and '?' in Stat paths before they can be matched.
	leaf := filepath.Base(name)
	glob := strings.ContainsAny(leaf, "*?")
	if !glob {
		info, err = os.Stat(path)
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		glob = info == nil
	}
	if !glob && !info.IsDir() {
		paths = []string{path}
	} else {
		if glob {
			dir, pattern = r.files.readable(filepath.Dir(name)), leaf
			if _, err := filepath.Match(pattern, ""); err != nil {
				return err
			}
		}
		entries, err := os.ReadDir(dir)
		if err != nil {
			return err
		}
		for _, entry := range entries {
			if ok, _ := filepath.Match(pattern, entry.Name()); ok {
				paths = append(paths, filepath.Join(dir, entry.Name()))
			}
		}
	}

	for _, path := range paths {
		if len(args) == 1 || args[1] != "md5" {
			fmt.Fprintln(r.out, filepath.Base(path))
		}
		if len(args) > 1 {
			data, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			if args[1] == "md5" {
				fmt.Fprintf(r.out, "%x %s\n", md5.Sum(data), filepath.Base(path))
				continue
			}
			if args[1] == "sorted_contents" && len(data) > 0 {
				lines := bytes.Split(bytes.TrimSuffix(data, []byte("\n")), []byte("\n"))
				sort.Slice(lines, func(i, j int) bool { return bytes.Compare(lines[i], lines[j]) < 0 })
				data = append(bytes.Join(lines, []byte("\n")), '\n')
			}
			if _, err := r.out.Write(data); err != nil {
				return err
			}
		}
	}
	return nil
}

func sourceFilename(arg string) (string, error) {
	arg = strings.TrimSpace(arg)
	if arg == "" {
		return "", scriptErrorf("source requires a filename")
	}
	name, rest, _ := strings.Cut(arg, " ")
	if strings.ContainsRune("'\"`", rune(arg[0])) {
		var closed bool
		name, rest, closed = strings.Cut(arg[1:], arg[:1])
		if !closed {
			return "", scriptErrorf("unterminated quoted source filename")
		}
	}
	if rest = strings.TrimSpace(rest); rest != "" && !strings.HasPrefix(rest, "#") {
		return "", scriptErrorf("unexpected argument after source filename: %q", rest)
	}
	return name, nil
}

func (r *interpreter) fileCommand(op, arg, body string, expect errorList) error {
	fields := strings.Fields(arg)
	if len(fields) != 1 && !(op == "write_file" && len(fields) == 2) {
		return scriptErrorf("invalid %s arguments %q", op, arg)
	}
	name, err := r.expand(fields[0])
	if err != nil {
		return err
	}
	if name == "" {
		return scriptErrorf("%s requires a filename", op)
	}
	if op == "require" {
		r.require = r.files.readable(name)
		return nil
	}
	if op == "cat_file" || op == "hex_file" {
		var data []byte
		data, err = os.ReadFile(r.files.readable(name))
		if err == nil {
			if op == "hex_file" {
				_, err = fmt.Fprintf(r.out, "%x\n", data)
			} else {
				_, err = r.out.Write(bytes.ReplaceAll(data, []byte("\r\n"), []byte("\n")))
			}
			if err != nil {
				return err
			}
		}
	} else {
		path, pathErr := r.files.writable(name)
		if pathErr != nil {
			return pathErr
		}
		if op == "remove_file" {
			err = os.Remove(path)
		} else {
			f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
			if err != nil {
				return err
			}
			_, err = io.WriteString(f, body)
			return errors.Join(err, f.Close())
		}
	}
	code := 0
	if err != nil {
		code = 1
	}
	if len(expect) > 0 {
		if !expect.matches(code, "") {
			return fmt.Errorf("%s %q: expected error %s, got %d (%v)", op, name, expect, code, err)
		}
		return nil
	}
	if r.continueOnError {
		return nil
	}
	return err
}

func (r *interpreter) requiredQuery(ctx context.Context, text string) error {
	path := r.require
	r.require = ""
	expected, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	var actual bytes.Buffer
	out := r.out
	r.out = bufio.NewWriter(&actual)
	err = r.sql(ctx, text)
	if err == nil {
		err = r.out.Flush()
	}
	r.out = out
	if err != nil {
		var sqlErr *pgconn.PgError
		if errors.As(err, &sqlErr) && !strings.HasPrefix(sqlErr.Code, "08") {
			return &SkipError{Reason: fmt.Sprintf("require %s: %v", path, err)}
		}
		return err
	}
	if !bytes.Equal(expected, actual.Bytes()) {
		return &SkipError{Reason: fmt.Sprintf("require %s: query output differs", path)}
	}
	return nil
}

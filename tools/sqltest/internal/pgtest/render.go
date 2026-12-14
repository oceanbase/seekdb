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
	"fmt"
	"io"
	"regexp"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/jackc/pgx/v5/pgconn"
)

// CALL and EXECUTE can return multiple sets from a single statement.
var multipleSets = regexp.MustCompile(`(?i)^\s*(?:call|execute)\b|;`)

const leadingComment = `(?is)^\s*(?:/\*(?:[^*]|\*+[^*/])*\*+/\s*)?`

var plainResult = regexp.MustCompile(leadingComment + `(?:show|explain)\b`)

var explainStatement = regexp.MustCompile(leadingComment + `explain\s`)

var explainable = regexp.MustCompile(leadingComment + `(?:select|delete|insert|update|replace)\s`)

type queryResponse struct {
	conn    *session
	text    string
	results *pgconn.MultiResultReader
	expect  errorList
	before  byte
}

// Exec flushes the simple query before returning. Defer reading its
// response until --reap so another connection can release a held lock.
func (s *session) submit(ctx context.Context, text string) *queryResponse {
	s.notices = nil
	return &queryResponse{conn: s, text: text, before: s.TxStatus(), results: s.Exec(ctx, text)}
}

func executeSQL(ctx context.Context, conn *session, text string, f resultFormat, resultLog, warnings bool, out *bufio.Writer) error {
	return conn.submit(ctx, text).render(f, resultLog, warnings, out)
}

func textValues(raw [][]byte) []string {
	values := make([]string, len(raw))
	for i, v := range raw {
		if v == nil {
			values[i] = "NULL"
		} else {
			values[i] = string(v)
		}
	}
	return values
}

func (q *queryResponse) render(f resultFormat, resultLog, warnings bool, out *bufio.Writer) error {
	if !resultLog {
		return q.results.Close()
	}
	if f.version >= 3 && plainResult.MatchString(q.text) {
		f.version = 2
	}
	body := displayRows{out: out, scores: f.scores, delayed: multipleSets.MatchString(q.text), sorted: f.sorted}
	var footers strings.Builder
	for q.results.NextResult() {
		rows := q.results.ResultReader()
		fields := rows.FieldDescriptions()
		cols := make([]string, len(fields))
		types := make([]uint32, len(fields))
		widths := make([]int, len(fields))
		for i, field := range fields {
			cols[i], types[i] = field.Name, field.DataTypeOID
		}
		// Only table and metadata output need the maximum width of every field.
		buffer := f.version >= 3 || f.metadata
		body.columns = nil
		if !buffer {
			body.header(cols, f)
		}
		var count int64
		var records [][]string
		for rows.NextRow() {
			count++
			values := textValues(rows.Values())
			if !buffer {
				body.write(plainRow(cols, values, f))
				continue
			}
			for i, v := range values {
				widths[i] = max(widths[i], len(v))
			}
			records = append(records, values)
		}
		tag, err := rows.Close()
		if err != nil {
			_ = q.results.Close()
			return err
		}
		if f.metadata && len(cols) > 0 {
			fmt.Fprintln(out, "Column\tTable OID\tColumn ID\tType OID\tLength\tMax length\tType modifier\tFormat")
			for i, d := range fields {
				fmt.Fprintln(out, f.replace(fmt.Sprintf("%s\t%d\t%d\t%d\t%d\t%d\t%d\t%d", d.Name, d.TableOID, d.TableAttributeNumber, d.DataTypeOID, d.DataTypeSize, widths[i], d.TypeModifier, d.Format)))
			}
		}
		if f.version >= 3 && len(cols) > 0 {
			writeTable(out, &body, &footers, cols, types, records, widths, f)
		} else if buffer {
			body.header(cols, f)
			for _, values := range records {
				body.write(plainRow(cols, values, f))
			}
		}
		if f.commandTag {
			fmt.Fprintln(&footers, tag.String())
		}
		if f.info {
			affected := tag.RowsAffected()
			if len(cols) > 0 {
				affected = count
			}
			fmt.Fprintln(&footers, "affected rows:", affected)
		}
	}
	if err := q.results.Close(); err != nil {
		return err
	}
	body.flush()
	out.WriteString(footers.String())
	// PostgreSQL reports transaction state in ReadyForQuery.
	if after := q.conn.TxStatus(); f.track && after != q.before {
		fmt.Fprintf(out, "transaction status: %c\n", after)
	}
	if warnings && len(q.conn.notices) > 0 {
		fmt.Fprintln(out, "Warnings:")
		for _, notice := range q.conn.notices {
			fmt.Fprintln(out, f.replace(notice))
		}
	}
	return nil
}

// pgtest emits all headings, then the combined rows, then the footers.
type displayRows struct {
	out     *bufio.Writer
	delayed bool
	sorted  bool
	sortEnd bool
	lines   []displayRow
	scores  *scoreOutput
	columns scoreColumns
	width   int
}
type displayRow struct {
	text string
	cols scoreColumns
}

func (d *displayRows) write(line string) {
	cols := d.columns
	if len(cols) > 0 && (strings.ContainsAny(line, "\n\x00") || strings.Count(line, "\t")+1 != d.width) {
		cols = nil
	}
	if d.sorted {
		// The native sorter treats NUL as a line terminator and stops
		// when a new line begins with NUL.
		for !d.sortEnd {
			if strings.HasPrefix(line, "\x00") {
				d.sortEnd = true
				break
			}
			i := strings.IndexAny(line, "\n\x00")
			if i < 0 {
				d.lines = append(d.lines, displayRow{line, cols})
				break
			}
			d.lines = append(d.lines, displayRow{line[:i], cols})
			line = line[i+1:]
		}
	} else if d.delayed {
		d.lines = append(d.lines, displayRow{line, cols})
	} else {
		d.print(displayRow{line, cols})
	}
}
func (d *displayRows) print(row displayRow) {
	if len(row.cols) > 0 {
		d.scores.rows[d.scores.written+int64(d.out.Buffered())] = row.cols
	}
	fmt.Fprintln(d.out, row.text)
}
func (d *displayRows) flush() {
	if d.sorted {
		sort.SliceStable(d.lines, func(i, j int) bool { return d.lines[i].text < d.lines[j].text })
	}
	for _, s := range d.lines {
		d.print(s)
	}
}

func (d *displayRows) header(cols []string, f resultFormat) {
	if f.vertical || len(cols) == 0 {
		return
	}
	if f.scores != nil {
		d.columns = namedScoreColumns(cols)
		d.width = len(cols)
	}
	out := d.out
	for i, c := range cols {
		if i > 0 {
			out.WriteByte('\t')
		}
		out.WriteString(f.replace(c))
	}
	out.WriteByte('\n')
}

func plainRow(cols, values []string, f resultFormat) string {
	var b strings.Builder
	for i, v := range values {
		if f.vertical {
			if i > 0 {
				b.WriteByte('\n')
			}
			b.WriteString(cols[i])
			b.WriteByte('\t')
		} else if i > 0 {
			b.WriteByte('\t')
		}
		if replacement, ok := f.columns[i]; ok {
			v = replacement
		}
		b.WriteString(f.replace(v))
	}
	return b.String()
}

func numericType(oid uint32) bool {
	switch oid {
	case 20, 21, 23, 26, 700, 701, 1700:
		return true
	}
	return false
}

// Double-width BMP characters recognized by pgtest's utf8mb3 charset.
var wideCharacters = &unicode.RangeTable{R16: []unicode.Range16{
	{0x1100, 0x1159, 1},
	{0x115f, 0x115f, 1},
	{0x2329, 0x232a, 1},
	{0x2e80, 0x2e99, 1},
	{0x2e9b, 0x2ef3, 1},
	{0x2f00, 0x2fd5, 1},
	{0x2ff0, 0x2ffb, 1},
	{0x3000, 0x303e, 1},
	{0x3041, 0x3096, 1},
	{0x3099, 0x30ff, 1},
	{0x3105, 0x312c, 1},
	{0x3131, 0x318e, 1},
	{0x3190, 0x31b7, 1},
	{0x31f0, 0x321e, 1},
	{0x3220, 0x3243, 1},
	{0x3250, 0x327d, 1},
	{0x327f, 0x32fe, 1},
	{0x3300, 0x4db5, 1},
	{0x4e00, 0x9fa5, 1},
	{0xa000, 0xa48c, 1},
	{0xa490, 0xa4c6, 1},
	{0xac00, 0xd7a3, 1},
	{0xf900, 0xfa2d, 1},
	{0xfa30, 0xfa6a, 1},
	{0xfe30, 0xfe52, 1},
	{0xfe54, 0xfe66, 1},
	{0xfe68, 0xfe6b, 1},
	{0xff01, 0xff60, 1},
	{0xffe0, 0xffe6, 1},
}}

// The original runner sizes a table cell in bytes and pads it by its display width.
func cellWidth(s string) int {
	width := 0
	for len(s) > 0 {
		r, n := utf8.DecodeRuneInString(s)
		s = s[n:]
		switch {
		case r == utf8.RuneError && n == 1:
			continue
		case r < 0x1100:
			width++
		case unicode.Is(wideCharacters, r):
			width += 2
		case utf8.RuneLen(r) == 4: // pgtest's utf8mb3 formatter
		default:
			width++
		}
	}
	return width
}

func writeTable(out *bufio.Writer, body *displayRows, tail io.Writer, cols []string, types []uint32, records [][]string, widths []int, f resultFormat) {
	right := make([]bool, len(cols))
	var sep strings.Builder
	sep.WriteByte('+')
	for i, c := range cols {
		widths[i] = max(widths[i], len(c))
		right[i] = numericType(types[i])
		sep.WriteString(strings.Repeat("-", widths[i]+2))
		sep.WriteByte('+')
	}
	line := func(values []string, head bool) string {
		var b strings.Builder
		b.WriteByte('|')
		for i, v := range values {
			if !head {
				if val, ok := f.columns[i]; ok {
					v = val
				}
				v = strings.ReplaceAll(f.applyRegex(v), "\x00", " ")
			}
			pad := strings.Repeat(" ", max(0, min(widths[i], 1024)-cellWidth(v)))
			b.WriteByte(' ')
			if !head && right[i] {
				b.WriteString(pad)
				b.WriteString(v)
			} else {
				b.WriteString(v)
				b.WriteString(pad)
			}
			b.WriteString(" |")
		}
		return b.String()
	}
	fmt.Fprintln(out, sep.String())
	fmt.Fprintln(out, line(cols, true))
	fmt.Fprintln(out, sep.String())
	for _, r := range records {
		body.write(line(r, false))
	}
	fmt.Fprintln(tail, sep.String())
}

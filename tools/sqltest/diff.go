package main

import (
	"fmt"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"sqltest/internal/pgtest"
)

func resultDiff(m *pgtest.ResultMismatch, reject string, color bool) string {
	want, got := m.ExpectedLine, m.ActualLine
	common := 0
	for common < len(want) && common < len(got) && want[common] == got[common] {
		common++
	}
	// Leave some context when a difference occurs late in a long line.
	start := max(0, common-80)
	for start > 0 && !utf8.RuneStart(want[start]) {
		start--
	}
	hunkRange := func(value string) string {
		if value == "" {
			return fmt.Sprintf("%d,0", m.LineNumber-1)
		}
		return strconv.Itoa(m.LineNumber)
	}
	lines := []string{
		"--- " + m.ExpectedFile,
		"+++ " + reject,
		fmt.Sprintf("@@ -%s +%s @@", hunkRange(want), hunkRange(got)),
	}
	addLine := func(prefix, value, ansi string) {
		if value == "" {
			return
		}
		content := strings.TrimSuffix(value, "\n")
		end := min(len(content), start+240)
		for end < len(content) && !utf8.RuneStart(content[end]) {
			end++
		}
		var b strings.Builder
		if color {
			b.WriteString(ansi)
		}
		b.WriteString(prefix)
		if start > 0 {
			b.WriteString("…")
		}
		for _, r := range content[start:end] {
			if r != '\t' && !unicode.IsPrint(r) {
				b.WriteString(strings.Trim(strconv.QuoteRuneToGraphic(r), "'"))
			} else {
				b.WriteRune(r)
			}
		}
		if end < len(content) {
			b.WriteString("…")
		}
		if color {
			b.WriteString("\x1b[0m")
		}
		lines = append(lines, b.String())
		if content == value {
			lines = append(lines, "\\ No newline at end of file")
		}
	}
	addLine("-", want, "\x1b[91m")
	addLine("+", got, "\x1b[92m")
	return strings.Join(lines, "\n")
}

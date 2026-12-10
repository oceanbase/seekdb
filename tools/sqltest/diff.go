package main

import (
	"bytes"
	"fmt"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

func resultDiff(m *resultMismatch, reject string) string {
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
	addLine := func(prefix, value string) {
		if value == "" {
			return
		}
		content := strings.TrimSuffix(value, "\n")
		end := min(len(content), start+240)
		for end < len(content) && !utf8.RuneStart(content[end]) {
			end++
		}
		var b strings.Builder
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
		lines = append(lines, b.String())
		if content == value {
			lines = append(lines, "\\ No newline at end of file")
		}
	}
	addLine("-", want)
	addLine("+", got)
	return strings.Join(lines, "\n")
}

type resultMismatch struct {
	ExpectedFile             string
	LineNumber               int
	ExpectedLine, ActualLine string
}

func compareResult(path string, expected, actual []byte) *resultMismatch {
	if bytes.Equal(expected, actual) {
		return nil
	}
	want, got := string(expected), string(actual)
	for line := 1; want != "" || got != ""; line++ {
		wantLine, remainingWant := firstLine(want)
		gotLine, remainingGot := firstLine(got)
		if wantLine != gotLine {
			return &resultMismatch{path, line, wantLine, gotLine}
		}
		want, got = remainingWant, remainingGot
	}
	return nil
}

func firstLine(text string) (string, string) {
	at := strings.IndexByte(text, '\n')
	if at == -1 {
		return text, ""
	}
	return text[:at+1], text[at+1:]
}

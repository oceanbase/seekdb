package main

import (
	"bufio"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
)

func rooted(root, path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	return filepath.Join(root, path)
}

func selectCases(root string, selectors []string, list string) ([]caseFiles, error) {
	if list != "" {
		f, err := os.Open(rooted(root, list))
		if err != nil {
			return nil, err
		}
		defer f.Close()
		lines := bufio.NewScanner(f)
		for lines.Scan() {
			line := strings.TrimSpace(lines.Text())
			if line != "" && !strings.HasPrefix(line, "#") {
				selectors = append(selectors, line)
			}
		}
		if err := lines.Err(); err != nil {
			return nil, err
		}
		if len(selectors) == 0 {
			return nil, fmt.Errorf("empty case list: %s", list)
		}
	}
	base := filepath.Join(root, "cases")
	var cases []caseFiles
	seen := map[string]bool{}
	add := func(suite, stem string) error {
		dir := filepath.Join(base, suite)
		test := filepath.Join(dir, "t", stem+".test")
		if seen[test] {
			return nil
		}
		name := stem
		if suite != "." && suite != "" {
			name = filepath.ToSlash(suite) + "." + stem
		}
		c := caseFiles{name, test, filepath.Join(dir, "r", stem+".result")}
		if err := validateCase(c); err != nil {
			return err
		}
		seen[test] = true
		cases = append(cases, c)
		return nil
	}
	discover := func(dir string) error {
		info, err := os.Stat(dir)
		if err != nil {
			return err
		}
		if !info.IsDir() {
			return fmt.Errorf("expected case directory at %s", dir)
		}
		found := false
		err = filepath.WalkDir(dir, func(path string, d fs.DirEntry, err error) error {
			if err != nil {
				return err
			}
			if d.IsDir() || !strings.HasSuffix(d.Name(), ".test") || filepath.Base(filepath.Dir(path)) != "t" {
				return nil
			}
			suite, err := filepath.Rel(base, filepath.Dir(filepath.Dir(path)))
			if err != nil {
				return err
			}
			found = true
			return add(suite, strings.TrimSuffix(d.Name(), ".test"))
		})
		if err == nil && !found {
			return fmt.Errorf("no cases found in %s", dir)
		}
		return err
	}
	if len(selectors) == 0 {
		err := discover(base)
		return cases, err
	}
	for _, selector := range selectors {
		path := strings.TrimSuffix(selector, "/")
		if _, err := filepath.Localize(path); err != nil || path == "." {
			return nil, fmt.Errorf("invalid case selector %q", selector)
		}
		if path != selector {
			if err := discover(filepath.Join(base, path)); err != nil {
				return nil, err
			}
			continue
		}
		parent, leaf := filepath.Split(path)
		suite, stem, qualified := strings.Cut(leaf, ".")
		if !qualified {
			suite, stem = "", leaf
		}
		if stem == "" || (qualified && suite == "") || (parent != "" && !qualified) {
			return nil, fmt.Errorf("invalid case name %q", selector)
		}
		if err := add(filepath.Join(parent, suite), stem); err != nil {
			return nil, err
		}
	}
	return cases, nil
}

type caseFiles struct{ name, test, result string }

func validateCase(c caseFiles) error {
	for _, p := range []string{c.test, c.result} {
		info, err := os.Stat(p)
		if err != nil {
			return err
		}
		if !info.Mode().IsRegular() {
			return fmt.Errorf("expected file at %s", p)
		}
	}
	return nil
}

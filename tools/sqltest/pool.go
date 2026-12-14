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
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"sqltest/internal/pgtest"
)

var errCasesFailed = errors.New("cases failed")

type caseFiles struct{ name, test, result string }

type caseSetup struct {
	parameters         []string
	timeout            time.Duration
	testRoot           string
	started            time.Time
	compare            pgtest.ResultOptions
	suiteScoreDecimals map[string]int
	sessionInit        map[string]string
	files              []string
	user, password     string
}

// Interactive progress shares one counter across workers. Redirected stderr
// retains the event format used by CI log readers.
type progress struct {
	mu                         sync.Mutex
	done, total                int
	progressWidth, workerWidth int
	interactive, color         bool
}

func (p *progress) event(id int, c *caseResult, status, detail string, final bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if final {
		p.done++
	}
	counter := fmt.Sprintf("[%*d/%d]", p.progressWidth, p.done, p.total)
	worker := fmt.Sprintf("w%0*d", p.workerWidth, id)
	elapsed := "-"
	if status != "RUN" {
		if c.elapsed < 10*time.Millisecond {
			elapsed = fmt.Sprintf("%dus", c.elapsed.Microseconds())
		} else {
			elapsed = fmt.Sprintf("%.2fs", c.elapsed.Seconds())
		}
	}
	p.row(counter, status, worker, fmt.Sprintf("%d/2", c.attempts), elapsed, c.name, detail)
}

func (p *progress) row(counter, status, worker, attempt, elapsed, name, detail string) {
	// Brackets and the slash add three characters to the two numeric fields.
	prefix := fmt.Sprintf("%-*s  ", max(2*p.progressWidth+3, len("PROGRESS")), counter)
	label := fmt.Sprintf("%-11s", status)
	suffix := fmt.Sprintf("  %-*s  %-7s  %9s  ", max(p.workerWidth+1, len("WORKER")), worker, attempt, elapsed)
	indent := len(prefix) + len(label) + len(suffix)
	if p.color {
		code := "96"
		switch status {
		case "PASS", "RECOVERED":
			code = "92"
		case "RETRY":
			code = "95"
		case "SKIP":
			code = "93"
		case "FAIL":
			code = "91"
		}
		label = "\x1b[1;" + code + "m" + label + "\x1b[0m"
	}
	fmt.Fprintln(os.Stderr, prefix+label+suffix+name)
	if detail != "" {
		padding := strings.Repeat(" ", indent)
		fmt.Fprintln(os.Stderr, padding+strings.ReplaceAll(detail, "\n", "\n"+padding))
	}
}

func runPool(ctx context.Context, binary, dir string, jobs int, cases []caseFiles, setup caseSetup) error {
	results := make([]caseResult, len(cases))
	queue := make(chan *caseResult, len(cases))
	for i, c := range cases {
		results[i] = caseResult{caseFiles: c, status: "NOT RUN"}
		queue <- &results[i]
	}
	close(queue)
	count := min(jobs, len(cases))
	ports, err := workerPorts(count)
	if err != nil {
		return err
	}
	terminal, statErr := os.Stderr.Stat()
	progress := progress{total: len(cases), progressWidth: len(strconv.Itoa(len(cases))), workerWidth: len(strconv.Itoa(count)), interactive: statErr == nil && terminal.Mode()&os.ModeCharDevice != 0}
	_, noColor := os.LookupEnv("NO_COLOR")
	progress.color = progress.interactive && !noColor && os.Getenv("TERM") != "dumb"
	if progress.interactive {
		fmt.Fprintf(os.Stderr, "Running %d cases on %d workers\n", len(cases), count)
		progress.row("PROGRESS", "STATUS", "WORKER", "ATTEMPT", "ELAPSED", "CASE", "")
	}
	done := make(chan error, count)
	startErrors := make([]int, count)
	for id := 1; id <= count; id++ {
		go func(id int) {
			err := worker(ctx, binary, dir, id, ports[id-1], queue, &startErrors[id-1], setup, &progress)
			done <- err
		}(id)
	}
	for i := 0; i < count; i++ {
		workerErr := <-done
		if ctx.Err() != nil && cancellationOnly(workerErr) {
			continue
		}
		err = errors.Join(err, workerErr)
	}
	if progress.interactive && ctx.Err() != nil {
		fmt.Fprintln(os.Stderr)
	}
	retried, recovered := 0, 0
	var failures []string
	counts := make(map[string]int)
	for _, r := range results {
		counts[r.status]++
		if r.attempts == 2 {
			retried++
			if r.status == "PASS" {
				recovered++
			}
		}
		if len(results) > 1 && r.status == "FAIL" {
			failures = append(failures, r.name)
		}
	}
	if len(failures) > 0 {
		fmt.Fprintln(os.Stderr, "FAILS:", strings.Join(failures, ","))
	}
	startFailures := 0
	for _, n := range startErrors {
		startFailures += n
	}
	fmt.Fprintf(os.Stderr, "[SUMMARY] total=%d passed=%d failed=%d skipped=%d interrupted=%d not_run=%d startup_errors=%d retried=%d recovered=%d elapsed=%s\n",
		len(results), counts["PASS"], counts["FAIL"], counts["SKIP"], counts["INTERRUPTED"], counts["NOT RUN"], startFailures, retried, recovered, time.Since(setup.started).Round(time.Millisecond))
	if ctx.Err() != nil {
		return errors.Join(errors.New("interrupted"), err)
	}
	if counts["FAIL"] > 0 && err == nil {
		return errCasesFailed
	}
	return err
}

// A canceled worker can also report an independent cleanup failure.
func cancellationOnly(err error) bool {
	switch e := err.(type) {
	case interface{ Unwrap() []error }:
		for _, child := range e.Unwrap() {
			if !cancellationOnly(child) {
				return false
			}
		}
		return true
	case interface{ Unwrap() error }:
		return cancellationOnly(e.Unwrap())
	default:
		return err == context.Canceled
	}
}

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

type caseResult struct {
	caseFiles
	status   string
	attempts int
	elapsed  time.Duration
}

func worker(ctx context.Context, binary, root string, id, port int, queue <-chan *caseResult, startErrors *int, setup caseSetup, progress *progress) (err error) {
	var db *instance

	workerDir := filepath.Join(root, fmt.Sprintf("worker-%d", id))
	dir := workerDir
	retire := func(remove, afterFailure bool) error {
		if db == nil {
			return nil
		}
		var e error
		if afterFailure {
			e = db.CloseAfterFailure()
		} else {
			e = db.Close()
		}
		db = nil
		if e == nil && remove {
			e = os.RemoveAll(dir)
		}
		return e
	}
	defer func() { err = errors.Join(err, retire(err == nil, false)) }()
	startOnce := func() error {
		if err := os.Mkdir(dir, 0700); err != nil {
			return err
		}
		var startErr error
		db, startErr = openInstance(ctx, binary, dir, port, setup.parameters, setup.password)
		if startErr == nil && len(setup.files) > 0 {
			startErr = pgtest.Initialize(ctx, db.config(), setup.files)
		}
		return startErr
	}
	start := func() error {
		const maxAttempts = 3
		for attempt := 1; ; attempt++ {
			if err := ctx.Err(); err != nil {
				return err
			}
			startErr := startOnce()
			if startErr == nil {
				return nil
			}
			if err := ctx.Err(); err != nil {
				return err
			}
			(*startErrors)++
			startErr = fmt.Errorf("worker %d start %s: %w", id, dir, startErr)
			if attempt == maxAttempts {
				return fmt.Errorf("startup failed after %d attempts: %w", maxAttempts, startErr)
			}
			if closeErr := retire(false, true); closeErr != nil {
				return errors.Join(startErr, closeErr)
			}
			fmt.Fprintf(os.Stderr, "[STARTUP RETRY] [worker=%d attempt=%d/%d] %v\n", id, attempt, maxAttempts, startErr)
			// Keep failed startup logs and give the next instance a fresh directory.
			dir = fmt.Sprintf("%s-retry-%d", workerDir, *startErrors)
		}
	}
	for len(queue) > 0 {
		if db != nil && !db.Running() {
			if err := retire(true, false); err != nil {
				return err
			}
		}
		if db == nil {
			if err := start(); err != nil {
				return err
			}
		}
		c, ok := <-queue
		if !ok {
			break
		}
		for attempt := 1; attempt <= 2; attempt++ {
			if err = ctx.Err(); err != nil {
				return err
			}
			c.status = "INTERRUPTED"
			c.attempts = attempt
			prefix := fmt.Sprintf("[worker=%d %s attempt=%d]", id, c.name, attempt)

			if progress.interactive {
				progress.event(id, c, "RUN", "", false)
			} else {
				fmt.Fprintf(os.Stderr, "[RUN] %s instance=%s\n", prefix, dir)
			}
			cfg := db.config()
			cfg.User = setup.user
			rejectName := strings.TrimSuffix(filepath.Base(c.result), filepath.Ext(c.result)) + ".reject"
			path := filepath.Join(dir, "case-output.tmp")
			attemptCtx, cancel := context.WithTimeout(ctx, setup.timeout)
			attemptStarted := time.Now()
			suite, _, _ := strings.Cut(c.name, ".")
			compare := setup.compare
			if digits, ok := setup.suiteScoreDecimals[suite]; ok {
				compare.ScoreDecimals = digits
			}
			e := pgtest.Run(attemptCtx, db, cfg, setup.testRoot, c.test, c.result, path, setup.sessionInit[suite], compare)
			c.elapsed = time.Since(attemptStarted)
			cancel()
			if e == nil {
				c.status = "PASS"
				if progress.interactive {
					label := "PASS"
					if attempt == 2 {
						label = "RECOVERED"
					}
					progress.event(id, c, label, "", true)
				} else if attempt == 2 {
					fmt.Fprintln(os.Stderr, "[PASS AFTER RETRY]", prefix)
				} else {
					fmt.Fprintln(os.Stderr, "[PASS]", prefix)
				}
				break
			}
			if ctx.Err() != nil {
				return ctx.Err()
			}
			var skipped *pgtest.SkipError
			if errors.As(e, &skipped) {
				c.status = "SKIP"
				if progress.interactive {
					progress.event(id, c, "SKIP", e.Error(), true)
				} else {
					fmt.Fprintf(os.Stderr, "[SKIP] %s %v\n", prefix, e)
				}
				break
			}
			c.status = "FAIL"
			detail := e.Error()
			var mismatch *pgtest.ResultMismatch
			if errors.As(e, &mismatch) {
				suite, err := filepath.Rel(filepath.Join(setup.testRoot, "cases"), filepath.Dir(filepath.Dir(c.test)))
				if err != nil {
					return err
				}
				archive := filepath.Join(setup.testRoot, "rejects", suite)
				if err := os.MkdirAll(archive, 0700); err != nil {
					return errors.Join(e, err)
				}
				reject := filepath.Join(archive, rejectName)
				if err := saveReject(path, reject); err != nil {
					return errors.Join(e, err)
				}
				if attempt == 2 {
					detail = resultDiff(mismatch, reject, progress.color)
				}
			}
			var scriptErr *pgtest.ScriptError
			if errors.As(e, &scriptErr) {
				if progress.interactive {
					progress.event(id, c, "FAIL", detail, true)
				} else {
					fmt.Fprintf(os.Stderr, "[FAIL] %s %s\n", prefix, detail)
				}
				break
			}
			if attempt == 1 {
				if progress.interactive {
					progress.event(id, c, "RETRY", "", false)
				} else {
					fmt.Fprintf(os.Stderr, "[RETRY] %s elapsed=%s\n", prefix, c.elapsed.Round(time.Microsecond))
				}
			} else if progress.interactive {
				progress.event(id, c, "FAIL", detail, true)
			} else if mismatch != nil {
				fmt.Fprintf(os.Stderr, "[FAIL] %s\n%s\n", prefix, detail)
			} else {
				fmt.Fprintf(os.Stderr, "[FAIL] %s %s\n", prefix, detail)
			}
			err = retire(true, true)
			if err == nil && attempt == 1 {
				err = start()
			}
			if err != nil {
				if attempt == 1 {
					if progress.interactive {
						progress.event(id, c, "FAIL", "instance rebuild failed: "+err.Error(), true)
					} else {
						fmt.Fprintf(os.Stderr, "[FAIL] %s instance rebuild failed: %v\n", prefix, err)
					}
					return fmt.Errorf("%s retry: %w", c.name, err)
				}
				return err
			}
		}
	}
	return nil
}

// Publish on the destination filesystem even when worker storage is on another volume.
func saveReject(actual, reject string) error {
	src, err := os.Open(actual)
	if err != nil {
		return err
	}
	defer src.Close()
	tmp, err := os.CreateTemp(filepath.Dir(reject), ".reject-*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	_, err = io.Copy(tmp, src)
	if err = errors.Join(err, tmp.Close()); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), reject)
}

package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "sqltest:", err)
		os.Exit(1)
	}
}

func run(ctx context.Context, args []string) error {
	flags := flag.NewFlagSet("sqltest", flag.ContinueOnError)
	root := flags.String("test-root", "tests/pgtest", "directory containing cases")
	list := flags.String("case-list", "", "read case selectors from a file")
	listOnly := flags.Bool("list-cases", false, "list selected cases")
	binary := flags.String("seekdb", "", "start a fresh local instance per case using this binary")
	runBase := flags.String("run-dir", "", "parent directory for case logs and rejects")
	jobs := flags.Int("j", 1, "maximum number of cases to run in parallel")
	timeout := flags.Duration("timeout", time.Minute, "timeout per case, including instance startup")
	if err := flags.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return nil
		}
		return err
	}
	if *jobs < 1 {
		return errors.New("-j must be positive")
	}
	cases, err := selectCases(*root, flags.Args(), *list)
	if err != nil {
		return err
	}
	if *listOnly {
		for _, test := range cases {
			fmt.Println(test.name)
		}
		return nil
	}
	if *timeout <= 0 {
		return errors.New("timeout must be positive")
	}
	if *binary == "" {
		return errors.New("--seekdb is required to run cases")
	}
	*binary, err = filepath.Abs(*binary)
	if err != nil {
		return err
	}
	if *runBase != "" {
		if err := os.MkdirAll(*runBase, 0700); err != nil {
			return err
		}
	}
	ports, err := workerPorts(min(*jobs, len(cases)))
	if err != nil {
		return err
	}
	work, err := os.MkdirTemp(*runBase, "sqltest-")
	if err != nil {
		return err
	}
	queue := make(chan caseFiles, len(cases))
	for _, test := range cases {
		queue <- test
	}
	close(queue)
	var workers sync.WaitGroup
	var failures atomic.Int64
	for _, port := range ports {
		workers.Go(func() {
			for test := range queue {
				if ctx.Err() != nil {
					return
				}
				if err := runCase(ctx, *binary, work, port, *timeout, test); err != nil {
					failures.Add(1)
					fmt.Fprintf(os.Stderr, "FAIL %s\n%s\n", test.name, err)
				} else {
					fmt.Printf("PASS %s\n", test.name)
				}
			}
		})
	}
	workers.Wait()
	if err := ctx.Err(); err != nil {
		fmt.Fprintf(os.Stderr, "artifacts: %s\n", work)
		return err
	}
	failed := int(failures.Load())
	fmt.Printf("%d passed, %d failed\n", len(cases)-failed, failed)
	if failed != 0 {
		return fmt.Errorf("%d case(s) failed, artifacts: %s", failed, work)
	}
	if *runBase != "" {
		fmt.Printf("artifacts: %s\n", work)
		return nil
	}
	return os.RemoveAll(work)
}

func runCase(ctx context.Context, binary, work string, port int, timeout time.Duration, test caseFiles) error {
	dir, err := os.MkdirTemp(work, "case-")
	if err != nil {
		return fmt.Errorf("create case directory in %s: %w", work, err)
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	source, err := os.ReadFile(test.test)
	if err != nil {
		return err
	}
	script, err := parseScript(string(source))
	if err != nil {
		return fmt.Errorf("%s:%w", test.test, err)
	}
	want, err := os.ReadFile(test.result)
	if err != nil {
		return err
	}
	actual, err := executeCase(ctx, binary, dir, port, script)
	if err != nil {
		return fmt.Errorf("%s:%w", test.test, err)
	}

	want = bytes.ReplaceAll(want, []byte("\r\n"), []byte("\n"))
	actual = bytes.ReplaceAll(actual, []byte("\r\n"), []byte("\n"))
	if mismatch := compareResult(test.result, want, actual); mismatch != nil {
		reject := filepath.Join(dir, "output.reject")
		if err := os.WriteFile(reject, actual, 0600); err != nil {
			return err
		}
		return errors.New(resultDiff(mismatch, reject))
	}
	return nil
}

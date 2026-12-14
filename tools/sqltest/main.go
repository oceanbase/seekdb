package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

type endpoint struct {
	host     string
	port     int
	user     string
	database string
	sslmode  string
}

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
	timeout := flags.Duration("timeout", time.Minute, "timeout per case, including instance startup")
	address := endpoint{}
	flags.StringVar(&address.host, "host", "127.0.0.1", "existing PostgreSQL server host")
	flags.IntVar(&address.port, "port", 5432, "existing PostgreSQL server port")
	flags.StringVar(&address.user, "user", "root", "existing PostgreSQL server user")
	flags.StringVar(&address.database, "database", "test", "existing PostgreSQL database")
	flags.StringVar(&address.sslmode, "sslmode", "disable", "libpq SSL mode for the existing server")
	if err := flags.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return nil
		}
		return err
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
	if *timeout <= 0 || address.port < 1 || address.port > 65535 {
		return errors.New("timeout must be positive and port must be between 1 and 65535")
	}
	if *binary != "" {
		*binary, err = filepath.Abs(*binary)
		if err != nil {
			return err
		}
	}
	psql, err := exec.LookPath("psql")
	if err != nil {
		return fmt.Errorf("find PostgreSQL client: %w", err)
	}
	if *runBase != "" {
		if err := os.MkdirAll(*runBase, 0700); err != nil {
			return err
		}
	}
	work, err := os.MkdirTemp(*runBase, "sqltest-")
	if err != nil {
		return err
	}
	var failed int
	for _, test := range cases {
		if ctx.Err() != nil {
			fmt.Fprintf(os.Stderr, "artifacts: %s\n", work)
			return ctx.Err()
		}
		caseDir, err := os.MkdirTemp(work, "case-")
		if err != nil {
			return fmt.Errorf("create case directory in %s: %w", work, err)
		}
		caseContext, cancel := context.WithTimeout(ctx, *timeout)
		err = runCase(caseContext, psql, *binary, caseDir, address, test)
		cancel()
		if err != nil {
			failed++
			fmt.Fprintf(os.Stderr, "FAIL %s\n%s\n", test.name, err)
		} else {
			fmt.Printf("PASS %s\n", test.name)
		}
	}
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

func runCase(ctx context.Context, psql, binary, dir string, address endpoint, test caseFiles) (err error) {
	if binary != "" {
		instance, openErr := openInstance(ctx, binary, dir)
		if openErr != nil {
			return openErr
		}
		defer func() { err = errors.Join(err, instance.close()) }()
		address = instance.endpoint
	}

	query, err := filepath.Abs(test.test)
	if err != nil {
		return err
	}
	want, err := os.ReadFile(test.result)
	if err != nil {
		return err
	}

	cmd := exec.CommandContext(ctx, psql,
		"--no-psqlrc", "--no-password", "--quiet", "--no-align",
		"--field-separator", "\t", "--pset", "footer=off", "--pset", "null=NULL",
		"--set", "ON_ERROR_STOP=1", "--set", "VERBOSITY=verbose",
		"--host", address.host, "--port", strconv.Itoa(address.port),
		"--username", address.user, "--dbname", address.database, "--file", query,
	)
	cmd.Dir = dir
	cmd.Env = setEnv(os.Environ(), "PGSSLMODE", address.sslmode)
	var diagnostics bytes.Buffer
	cmd.Stderr = &diagnostics
	actual, runErr := cmd.Output()
	if runErr != nil {
		if ctx.Err() != nil {
			runErr = ctx.Err()
		}
		return fmt.Errorf("%s: %w\n%s", test.test, runErr, strings.TrimSpace(diagnostics.String()))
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

func setEnv(env []string, key, value string) []string {
	env = slices.DeleteFunc(env, func(entry string) bool {
		name, _, _ := strings.Cut(entry, "=")
		return strings.EqualFold(name, key)
	})
	return append(env, key+"="+value)
}

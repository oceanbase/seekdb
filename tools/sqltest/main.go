package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"sqltest/internal/pgtest"
)

func runQuery(ctx context.Context, binary, dir, statement string, parameters []string) (err error) {
	ports, err := workerPorts(1)
	if err != nil {
		return err
	}
	db, err := openInstance(ctx, binary, dir, ports[0], parameters, "")
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, db.Close()) }()
	fmt.Fprintf(os.Stderr, "sqltest: endpoint=127.0.0.1:%d directory=%s\n", db.port, dir)
	return pgtest.Query(ctx, db.config(), statement, os.Stdout)
}

func main() {
	started := time.Now()
	var parameters []string
	flag.Func("parameter", "seekdb parameter name=value (repeatable)", func(value string) error {
		parameters = append(parameters, value)
		return nil
	})
	seekdb := flag.String("seekdb", "", "required path to the seekdb executable")
	testRoot := flag.String("test-root", "tests/pgtest", "root containing cases, includes and sqltest.yaml")
	runDir := flag.String("run-dir", "", "parent directory for instance data (default: system temporary directory)")
	statement := flag.String("query", "SELECT 1", "SQL statement to execute")
	caseTimeout := flag.Duration("case-timeout", 10*time.Minute, "time limit per case attempt")
	jobs := flag.Int("j", 1, "number of case workers")
	listCases := flag.Bool("list-cases", false, "print selected case names without running them")
	list := flag.String("case-list", "", "manifest of case names or suite directories, relative to test-root")
	ignoreTrailingSpace := flag.Bool("ignore-trailing-space", false, "ignore trailing spaces and tabs when comparing result lines")
	initFiles := flag.String("init-files", "", "comma-separated SQL files to run on every new case instance")
	user := flag.String("user", "root", "case connection user")
	password := flag.String("password", "", "case connection password")
	flag.Usage = func() {
		fmt.Fprintln(os.Stderr, "Usage: sqltest --seekdb /path/to/seekdb [--run-dir DIR] [-j N] [CASE ...]")
		fmt.Fprintln(os.Stderr, "Select cases by name or suite/. Without selectors, discover all cases.")
		fmt.Fprintln(os.Stderr, "Examples:")
		fmt.Fprintln(os.Stderr, "  sqltest --seekdb /path/to/seekdb --run-dir /data/test -j 12")
		fmt.Fprintln(os.Stderr, "  sqltest --seekdb /path/to/seekdb --run-dir /data/test basic/ index.unique")
		fmt.Fprintln(os.Stderr, "  sqltest --seekdb /path/to/seekdb --run-dir /data/test --query 'SELECT 1'")
		fmt.Fprintln(os.Stderr, "Options:")
		flag.PrintDefaults()
	}
	flag.DurationVar(caseTimeout, "timeout", *caseTimeout, "alias for --case-timeout")
	flag.Parse()
	explicit := make(map[string]bool)
	flag.Visit(func(f *flag.Flag) { explicit[f.Name] = true })
	querySet := explicit["query"]
	if *listCases {
		if explicit["query"] || (explicit["case-list"] && (*list == "" || flag.NArg() > 0)) {
			fmt.Fprintln(os.Stderr, "--list-cases requires a case selection or no selectors for all cases")
			os.Exit(2)
		}
		selected, err := selectCases(*testRoot, flag.Args(), *list)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(2)
		}
		for _, c := range selected {
			fmt.Println(c.name)
		}
		return
	}

	if *seekdb == "" {
		fmt.Fprintln(os.Stderr, "--seekdb is required")
		os.Exit(2)
	}
	binary, err := filepath.Abs(*seekdb)
	if err == nil {
		binary, err = exec.LookPath(binary)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	if *runDir != "" {
		if err := os.MkdirAll(*runDir, 0700); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(2)
		}
	}
	if explicit["case-list"] && (*list == "" || flag.NArg() > 0) {
		fmt.Fprintln(os.Stderr, "provide a nonempty --case-list or positional selectors")
		os.Exit(2)
	}
	if querySet && (explicit["init-files"] || explicit["user"] || explicit["password"]) {
		fmt.Fprintln(os.Stderr, "--init-files, --user and --password apply to cases")
		os.Exit(2)
	}
	if *caseTimeout <= 0 || *jobs < 1 || (querySet && (*jobs != 1 || flag.NArg() != 0 || explicit["case-list"])) {
		flag.Usage()
		os.Exit(2)
	}
	root, err := filepath.Abs(*testRoot)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	setup := caseSetup{started: started, testRoot: root, timeout: *caseTimeout, parameters: parameters}
	if !querySet {
		cfg, err := readSuiteConfig(root)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(2)
		}
		if explicit["user"] {
			cfg.User = *user
		}
		if explicit["password"] {
			cfg.Password = *password
		}
		if explicit["ignore-trailing-space"] {
			cfg.IgnoreTrailingSpace = *ignoreTrailingSpace
		}
		if explicit["init-files"] {
			cfg.InitFiles = nil
			if *initFiles != "" {
				cfg.InitFiles = strings.Split(*initFiles, ",")
			}
		}
		for i, path := range cfg.InitFiles {
			cfg.InitFiles[i] = rooted(root, path)
		}
		setup.user, setup.password, setup.files = cfg.User, cfg.Password, cfg.InitFiles
		setup.compare.IgnoreTrailingSpace = cfg.IgnoreTrailingSpace
		setup.compare.ScoreDecimals = cfg.ScoreDecimals
		setup.suiteScoreDecimals = cfg.SuiteScoreDecimals
		setup.sessionInit = cfg.SessionInit
	}
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()
	var cases []caseFiles
	if !querySet {
		cases, err = selectCases(root, flag.Args(), *list)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(2)
		}
	}
	dir, err := os.MkdirTemp(*runDir, "sqltest-")
	if err == nil {
		dir, err = filepath.Abs(dir)
		if err == nil {
			err = executeRun(ctx, binary, dir, *jobs, cases, *statement, setup)
		}
		if err == nil {
			err = os.RemoveAll(dir)
		}
	}
	if err != nil {
		if err != errCasesFailed {
			fmt.Fprintf(os.Stderr, "sqltest: %v (run directory %s)\n", err, dir)
		}
		os.Exit(1)
	}
}

func executeRun(ctx context.Context, binary, dir string, jobs int, cases []caseFiles, statement string, setup caseSetup) (err error) {
	if len(cases) > 0 {
		fmt.Fprintln(os.Stderr, "run directory:", dir)
		return runPool(ctx, binary, dir, jobs, cases, setup)
	}
	return runQuery(ctx, binary, dir, statement, setup.parameters)
}

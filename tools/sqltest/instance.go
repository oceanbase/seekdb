package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"sqltest/internal/pgtest"
)

// An instance owns one data directory across cases and explicit restarts.
type instance struct {
	binary   string
	password string
	dir      string
	starts   int
	process  *process
}

type process struct {
	port    uint16
	cmd     *exec.Cmd
	done    chan struct{}
	exitErr error
	logPath string
}

var parameterPattern = regexp.MustCompile("^[A-Za-z_][a-zA-Z0-9_.-]*=[a-zA-Z0-9_./:+-]+$")
var commandPattern = regexp.MustCompile("^[a-z][a-z0-9_-]*$")

func writeSettings(dir string, settings []string) error {
	if len(settings) == 0 {
		return nil
	}
	etc := filepath.Join(dir, "etc")
	if err := os.Mkdir(etc, 0700); err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(etc, "seekdb.conf"), []byte(strings.Join(settings, "\n")+"\n"), 0600)
}

func openInstance(ctx context.Context, binary, dir string, parameters []string, password string) (*instance, error) {
	ctx, cancel := context.WithTimeout(ctx, time.Minute)
	defer cancel()
	data := filepath.Join(dir, "instance")
	if err := os.Mkdir(data, 0700); err != nil {
		return nil, err
	}
	var settings []string
	positions := map[string]int{}
	for _, param := range parameters {
		key, value, _ := strings.Cut(param, "=")
		key = strings.ReplaceAll(strings.ToLower(key), "-", "_")
		if !parameterPattern.MatchString(param) || key == "port" || key == "ipv6" {
			return nil, fmt.Errorf("invalid or reserved seekdb parameter %q", param)
		}
		entry := key + "=" + value
		if pos, ok := positions[key]; ok {
			settings[pos] = entry
		} else {
			positions[key] = len(settings)
			settings = append(settings, entry)
		}
	}
	if err := writeSettings(data, settings); err != nil {
		return nil, err
	}
	db := &instance{binary: binary, dir: data, password: password}
	if err := db.Start(ctx); err != nil {
		return nil, errors.Join(err, db.CloseAfterFailure())
	}
	return db, nil
}

func (s *instance) config() pgtest.Config {
	return pgtest.Config{Port: s.Port(), User: "root", Password: s.password, Database: "test"}
}
func (s *instance) Port() uint16  { return s.process.port }
func (s *instance) Running() bool { return s.process != nil }
func (s *instance) Close() error {
	if !s.Running() {
		return nil
	}
	return s.Stop(context.Background(), false)
}

// An unexpected exit is already part of the failed attempt. Only report
// errors from releasing the child, so a crash cannot prevent the retry.
func (s *instance) CloseAfterFailure() error {
	p := s.process
	if p == nil {
		return nil
	}
	s.process = nil
	err := p.cmd.Process.Kill()
	<-p.done
	if errors.Is(err, os.ErrProcessDone) {
		return nil
	}
	return err
}

// ExpectStartError uses a disposable directory so even an unexpectedly
// accepted option cannot change the worker's configuration or stored data.
func (s *instance) ExpectStartError(ctx context.Context, setting, message string) error {
	if !commandPattern.MatchString(setting) && !parameterPattern.MatchString(strings.TrimPrefix(setting, "--")) {
		return fmt.Errorf("invalid startup setting %q", setting)
	}
	dir, err := os.MkdirTemp(filepath.Dir(s.dir), "startup-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	var args []string
	if strings.HasPrefix(setting, "--") || !strings.Contains(setting, "=") {
		args = []string{setting}
	} else if err := writeSettings(dir, []string{setting}); err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, s.binary, args...)
	cmd.Dir = dir
	output, err := cmd.CombinedOutput()
	var exit *exec.ExitError
	if ctx.Err() != nil || !errors.As(err, &exit) || exit.ExitCode() <= 0 || !bytes.Contains(output, []byte(message)) {
		return fmt.Errorf("expected startup failure containing %q, got %v: %s", message, err, output)
	}
	return nil
}

func (s *instance) Start(ctx context.Context) error {
	if s.process != nil {
		return errors.New("instance is already running")
	}
	s.starts++
	path := filepath.Join(filepath.Dir(s.dir), fmt.Sprintf("console-%d.log", s.starts))
	log, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	defer log.Close()
	cmd := exec.Command(s.binary, "--port=0")
	cmd.Dir = s.dir
	isolateProcess(cmd)
	cmd.Env = append(os.Environ(), "SEEKDB_ROOT_PASSWORD="+s.password)
	cmd.Stdout, cmd.Stderr = log, log
	if err := cmd.Start(); err != nil {
		return err
	}
	p := &process{cmd: cmd, done: make(chan struct{}), logPath: path}
	s.process = p
	go func() {
		p.exitErr = cmd.Wait()
		close(p.done)
	}()

	lock := filepath.Join(s.dir, "run", "instance.lock")
	prefix := strconv.Itoa(cmd.Process.Pid) + "\n"
	ticker := time.NewTicker(25 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return fmt.Errorf("wait for SeekDB: %w, see %s", ctx.Err(), path)
		case <-p.done:
			s.process = nil
			return fmt.Errorf("SeekDB exited before listening (%v), see %s", p.exitErr, path)
		case <-ticker.C:
			record, err := os.ReadFile(lock)
			if errors.Is(err, os.ErrNotExist) {
				continue
			}
			if err != nil {
				return err
			}
			// A crash can leave the previous PID and port until the child takes the lock.
			value, current := strings.CutPrefix(string(record), prefix)
			value, complete := strings.CutSuffix(value, "\n")
			if !current || !complete {
				continue
			}
			port, err := strconv.ParseUint(value, 10, 16)
			if err != nil || port == 0 {
				return fmt.Errorf("invalid port %q in %s", value, lock)
			}
			p.port = uint16(port)
			return pgtest.Ping(ctx, s.config())
		}
	}
}

func (s *instance) Stop(ctx context.Context, force bool) error {
	sig := syscall.SIGTERM
	if force {
		sig = syscall.SIGKILL
	}
	p := s.process
	if p == nil {
		return errors.New("instance is stopped")
	}
	s.process = nil
	select {
	case <-p.done:
		return fmt.Errorf("SeekDB exited unexpectedly (%v), see %s", p.exitErr, p.logPath)
	default:
	}
	err := p.cmd.Process.Signal(sig)
	if err == nil {
		select {
		case <-p.done:
			if sig == syscall.SIGTERM && p.exitErr == nil {
				return nil
			}
			status := p.cmd.ProcessState.Sys().(syscall.WaitStatus)
			if sig == syscall.SIGKILL && status.Signaled() && status.Signal() == sig {
				return nil
			}
			return fmt.Errorf("expected %s, got %s, see %s", sig, p.cmd.ProcessState, p.logPath)
		case <-ctx.Done():
			err = ctx.Err()
		case <-time.After(5 * time.Second):
			err = errors.New("SeekDB shutdown timed out")
		}
	}
	killErr := p.cmd.Process.Kill()
	<-p.done
	return errors.Join(err, killErr)
}

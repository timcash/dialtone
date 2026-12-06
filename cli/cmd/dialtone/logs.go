package main

import (
	"context"
	"fmt"
	"io"
	"os"
	"os/signal"
	"syscall"

	"github.com/timcash/dialtone/cli/internal/applogs"
)

func runLogs(args []string, stdout, stderr io.Writer) error {
	opts, err := applogs.ParseArgs(args)
	if err != nil {
		return &exitCodeError{code: 2, err: fmt.Errorf("logs: %w", err)}
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	code := applogs.Run(ctx, applogs.DefaultEnv(), opts, stdout, stderr)
	if code != 0 {
		return &exitCodeError{code: code}
	}
	return nil
}

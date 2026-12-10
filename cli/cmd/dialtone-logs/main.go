package main

import (
	"context"
	"os"
	"os/signal"
	"syscall"

	"github.com/timcash/dialtone/cli/internal/applogs"
	"github.com/timcash/dialtone/cli/internal/logfmt"
)

func main() {
	opts, err := applogs.ParseArgs(os.Args[1:])
	if err != nil {
		logfmt.Error(os.Stderr, "dialtone logs: %v", err)
		os.Exit(2)
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	code := applogs.Run(ctx, applogs.DefaultEnv(), opts, os.Stdout, os.Stderr)
	os.Exit(code)
}

package main

import (
	"context"
	"fmt"
	"os"
	"os/signal"
	"syscall"

	"github.com/timcash/dialtone/cli/internal/applogs"
)

func main() {
	opts, err := applogs.ParseArgs(os.Args[1:])
	if err != nil {
		_, _ = fmt.Fprintf(os.Stderr, "dialtone logs: %v\n", err)
		os.Exit(2)
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	code := applogs.Run(ctx, applogs.DefaultEnv(), opts, os.Stdout, os.Stderr)
	os.Exit(code)
}

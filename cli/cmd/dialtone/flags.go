package main

import (
	"flag"
	"strings"
)

type boolFlag interface {
	IsBoolFlag() bool
}

// parseFlexibleFlags parses flags on fs even when flags appear after positional arguments
// (for example: "dialtone tag v0.7.0 --dry-run" or "dialtone build logs --json").
func parseFlexibleFlags(fs *flag.FlagSet, args []string) error {
	var flagsPart []string
	var posPart []string

	for i := 0; i < len(args); i++ {
		arg := args[i]
		if arg == "--" {
			posPart = append(posPart, args[i+1:]...)
			break
		}
		if len(arg) < 2 || arg[0] != '-' {
			posPart = append(posPart, arg)
			continue
		}

		trimmed := strings.TrimLeft(arg, "-")
		if trimmed == "" {
			posPart = append(posPart, arg)
			continue
		}
		name := trimmed
		hasEq := false
		if eq := strings.IndexByte(trimmed, '='); eq >= 0 {
			name = trimmed[:eq]
			hasEq = true
		}

		flagsPart = append(flagsPart, arg)
		if hasEq {
			continue
		}
		f := fs.Lookup(name)
		if f == nil {
			// Let fs.Parse report the unknown flag error.
			continue
		}
		if bf, ok := f.Value.(boolFlag); ok && bf.IsBoolFlag() {
			continue
		}
		if i+1 < len(args) {
			i++
			flagsPart = append(flagsPart, args[i])
		}
	}

	reordered := append(flagsPart, posPart...)
	return fs.Parse(reordered)
}

func isHelpArg(args []string) bool {
	for _, a := range args {
		if a == "--" {
			return false
		}
		if a == "-h" || a == "--help" || a == "help" {
			return true
		}
	}
	return false
}

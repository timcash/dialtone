package applogs

import (
	"bufio"
	"bytes"
	"context"
	"fmt"
	"io"
	"os"
	"strings"
	"time"
)

const tailChunkSize int64 = 64 * 1024

// TailLines reads the last n lines of path by seeking from the end of the file
// in chunks so large files are never read in full.
func TailLines(path string, n int) ([]string, error) {
	lines, _, err := tailLinesWithStats(path, n)
	return lines, err
}

func tailLinesWithStats(path string, n int) ([]string, int64, error) {
	if n <= 0 {
		return nil, 0, nil
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, 0, err
	}
	defer f.Close()

	size, err := f.Seek(0, io.SeekEnd)
	if err != nil {
		return nil, 0, err
	}
	if size == 0 {
		return nil, 0, nil
	}

	var (
		offset    = size
		chunks    [][]byte
		totalRead int64
		newlines  int
		skipTrail = true
	)

	for offset > 0 {
		readSize := tailChunkSize
		if offset < readSize {
			readSize = offset
		}
		offset -= readSize
		buf := make([]byte, readSize)
		if _, err := f.ReadAt(buf, offset); err != nil && err != io.EOF {
			return nil, totalRead, err
		}
		totalRead += readSize

		scanBuf := buf
		if skipTrail && len(scanBuf) > 0 && scanBuf[len(scanBuf)-1] == '\n' {
			scanBuf = scanBuf[:len(scanBuf)-1]
		}
		skipTrail = false
		newlines += bytes.Count(scanBuf, []byte{'\n'})
		chunks = append(chunks, buf)

		if newlines >= n {
			break
		}
	}

	// Reassemble chunks in forward order.
	combined := make([]byte, 0, totalRead)
	for i := len(chunks) - 1; i >= 0; i-- {
		combined = append(combined, chunks[i]...)
	}

	// Trim a single trailing newline so splitting produces exact lines.
	combined = bytes.TrimSuffix(combined, []byte{'\n'})
	rawLines := bytes.Split(combined, []byte{'\n'})
	if len(rawLines) > n {
		rawLines = rawLines[len(rawLines)-n:]
	}

	out := make([]string, 0, len(rawLines))
	for _, b := range rawLines {
		out = append(out, strings.TrimSuffix(string(b), "\r"))
	}
	return out, totalRead, nil
}

// FollowFile prints the initial tail of path and then streams appended lines until ctx is canceled.
func FollowFile(ctx context.Context, path string, initialLines int, format OutputFormat, out io.Writer) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()

	info, err := f.Stat()
	if err != nil {
		return err
	}
	offset := info.Size()

	redactor := NewLineRedactor()
	if initialLines > 0 {
		if err := emitTailedLines(path, initialLines, format, redactor, out); err != nil {
			return err
		}
	}

	if _, err := f.Seek(offset, io.SeekStart); err != nil {
		return err
	}

	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()

	var partial string
	buf := make([]byte, 32*1024)

	for {
		select {
		case <-ctx.Done():
			if strings.TrimSpace(partial) != "" {
				emitOneLine(partial, format, redactor, out)
			}
			return nil
		case <-ticker.C:
			st, err := os.Stat(path)
			if err != nil {
				continue
			}
			if st.Size() < offset {
				// File rotated or truncated.
				if _, err := f.Seek(0, io.SeekStart); err == nil {
					offset = 0
					partial = ""
				}
			}
			if st.Size() == offset {
				continue
			}
			for {
				n, readErr := f.Read(buf)
				if n > 0 {
					offset += int64(n)
					chunk := partial + string(buf[:n])
					parts := strings.Split(chunk, "\n")
					partial = parts[len(parts)-1]
					for _, raw := range parts[:len(parts)-1] {
						emitOneLine(strings.TrimSuffix(raw, "\r"), format, redactor, out)
					}
				}
				if readErr == io.EOF || n == 0 {
					break
				}
				if readErr != nil {
					return readErr
				}
			}
		}
	}
}

func emitTailedLines(path string, n int, format OutputFormat, redactor *LineRedactor, out io.Writer) error {
	if format == FormatClaudeJSONL && strings.EqualFold(fileExt(path), ".jsonl") {
		// Read a slightly larger tail window in case there are blank lines.
		fetch := n + 10
		if fetch < n*2 {
			fetch = n * 2
		}
		lines, err := TailLines(path, fetch)
		if err != nil {
			return err
		}
		var formatted []string
		for _, raw := range lines {
			if summary, ok := FormatClaudeJSONLLine(raw); ok {
				formatted = append(formatted, summary)
			}
		}
		if len(formatted) > n {
			formatted = formatted[len(formatted)-n:]
		}
		w := bufio.NewWriter(out)
		for _, line := range formatted {
			_, _ = fmt.Fprintln(w, line)
		}
		return w.Flush()
	}

	lines, err := TailLines(path, n)
	if err != nil {
		return err
	}
	w := bufio.NewWriter(out)
	for _, raw := range lines {
		if redacted, emit := redactor.RedactLine(raw); emit {
			_, _ = fmt.Fprintln(w, redacted)
		}
	}
	return w.Flush()
}

func emitOneLine(raw string, format OutputFormat, redactor *LineRedactor, out io.Writer) {
	if format == FormatClaudeJSONL {
		if summary, ok := FormatClaudeJSONLLine(raw); ok {
			_, _ = fmt.Fprintln(out, summary)
		}
		return
	}
	if redacted, emit := redactor.RedactLine(raw); emit {
		_, _ = fmt.Fprintln(out, redacted)
	}
}

func fileExt(path string) string {
	idx := strings.LastIndex(path, ".")
	if idx < 0 {
		return ""
	}
	return path[idx:]
}

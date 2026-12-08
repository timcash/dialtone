package applogs

import (
	"bufio"
	"bytes"
	"context"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"strings"
	"time"
	"unicode/utf16"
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

	// Reassemble chunks in forward order and normalize UTF-16LE / BOMs (e.g. PowerShell redirection logs).
	combined := make([]byte, 0, totalRead)
	for i := len(chunks) - 1; i >= 0; i-- {
		combined = append(combined, chunks[i]...)
	}
	combined = normalizeTextBytes(combined)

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

// normalizeTextBytes decodes UTF-16LE (common in Windows PowerShell redirected .out/.err logs)
// and strips UTF-8/UTF-16 BOMs so line splitting and redaction work cleanly on plain text.
func normalizeTextBytes(data []byte) []byte {
	if len(data) == 0 {
		return data
	}
	if bytes.HasPrefix(data, []byte{0xef, 0xbb, 0xbf}) {
		return data[3:]
	}
	isUTF16LE := bytes.HasPrefix(data, []byte{0xff, 0xfe})
	if isUTF16LE {
		data = data[2:]
	} else if len(data) >= 4 && bytes.IndexByte(data, 0) >= 0 {
		// Detect BOM-less UTF-16LE (e.g. when tailing mid-file): ASCII chars have 0x00 in odd byte positions.
		sampleLen := len(data)
		if sampleLen > 256 {
			sampleLen = 256
		}
		evenZeros, oddZeros := 0, 0
		for i := 0; i < sampleLen; i++ {
			if data[i] == 0 {
				if i%2 == 0 {
					evenZeros++
				} else {
					oddZeros++
				}
			}
		}
		if oddZeros > sampleLen/4 && evenZeros < oddZeros/4 {
			isUTF16LE = true
		} else if evenZeros > sampleLen/4 && oddZeros < evenZeros/4 {
			// Started on an odd byte offset in a UTF-16LE file; drop the leading byte to realign.
			data = data[1:]
			isUTF16LE = true
		}
	}
	if !isUTF16LE {
		return data
	}
	if len(data)%2 == 1 {
		data = data[:len(data)-1]
	}
	u16 := make([]uint16, len(data)/2)
	for i := range u16 {
		u16[i] = binary.LittleEndian.Uint16(data[2*i : 2*i+2])
	}
	return []byte(string(utf16.Decode(u16)))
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

package applogs

import (
	"regexp"
	"strings"
)

const redactedMarker = "[redacted]"

var (
	rePrivateKeyBlock = regexp.MustCompile(`(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----`)
	rePrivateKeyBegin = regexp.MustCompile(`-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----`)
	rePrivateKeyEnd   = regexp.MustCompile(`-----END [A-Z0-9 ]*PRIVATE KEY-----`)

	reJWT = regexp.MustCompile(`\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\b`)

	reBearer = regexp.MustCompile(`(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}`)

	reAuthScheme = regexp.MustCompile(`(?i)\b(Authorization\s*:\s*)(?:Basic|Token|Digest|ApiKey)\s+[A-Za-z0-9._~+/=-]{6,}`)

	// Matches HTTP Cookie / Set-Cookie header lines (unquoted value through end of line).
	reCookieHeader = regexp.MustCompile(`(?i)(\b(?:Set-)?Cookie\s*:\s*)([^"'\r\n][^\r\n]*)`)

	reAPIKeyPrefixes = regexp.MustCompile(
		`\b(?:` +
			`sk-[A-Za-z0-9_-]{16,}` +
			`|AIza[0-9A-Za-z_-]{20,}` +
			`|gh[pousr]_[A-Za-z0-9]{20,}` +
			`|github_pat_[A-Za-z0-9_]{20,}` +
			`|xai-[A-Za-z0-9_-]{16,}` +
			`|AKIA[0-9A-Z]{16}` +
			`|xox[baprs]-[A-Za-z0-9-]{10,}` +
			`|dt-[A-Za-z0-9_-]{16,}` +
			`|dialtone-invite-v2:[A-Za-z0-9._~+/=-]+` +
			`|iroh-blobs://ticket/[A-Za-z0-9#:/._-]+` +
			`)`,
	)

	// Matches key=value, key: value, or JSON "key": "value" where the key name contains
	// token, password, passwd, secret, key, credential, or cookie.
	reKVSecret = regexp.MustCompile(`(?i)(\b[A-Za-z0-9_.-]*(?:token|password|passwd|secret|key|credential|cookie)[A-Za-z0-9_.-]*"?)(\s*[=:]\s*)("[^"\r\n]*"|'[^'\r\n]*'|[^\s,;"'}\]]+)`)
)

// RedactText redacts private key blocks, JWTs, bearer tokens, API keys, cookies, and
// sensitive key=value pairs from a possibly multi-line string.
func RedactText(input string) string {
	if input == "" {
		return ""
	}
	out := rePrivateKeyBlock.ReplaceAllString(input, redactedMarker)
	out = redactSingleLine(out)
	return out
}

func redactSingleLine(line string) string {
	out := reJWT.ReplaceAllString(line, redactedMarker)
	out = reBearer.ReplaceAllString(out, "${1}"+redactedMarker)
	out = reAuthScheme.ReplaceAllString(out, "${1}"+redactedMarker)
	out = reCookieHeader.ReplaceAllString(out, "${1}"+redactedMarker)
	out = reAPIKeyPrefixes.ReplaceAllString(out, redactedMarker)
	out = reKVSecret.ReplaceAllStringFunc(out, func(match string) string {
		sub := reKVSecret.FindStringSubmatch(match)
		if len(sub) < 4 {
			return redactedMarker
		}
		val := strings.Trim(sub[3], `"'`)
		if val == "" || val == redactedMarker {
			return match
		}
		if strings.HasPrefix(sub[3], `"`) && strings.HasSuffix(sub[3], `"`) {
			return sub[1] + sub[2] + `"` + redactedMarker + `"`
		}
		return sub[1] + sub[2] + redactedMarker
	})
	return out
}

// LineRedactor redacts streaming or tailed lines while tracking multi-line PEM private key blocks.
type LineRedactor struct {
	inPrivateKey bool
}

// NewLineRedactor returns a new stateful LineRedactor.
func NewLineRedactor() *LineRedactor {
	return &LineRedactor{}
}

// RedactLine redacts one line and returns (redactedLine, emit).
// For multi-line PEM private key blocks, it emits "[redacted]" once at the start
// of the block and suppresses the secret body lines until the END line.
func (r *LineRedactor) RedactLine(line string) (string, bool) {
	if r.inPrivateKey {
		if rePrivateKeyEnd.MatchString(line) {
			r.inPrivateKey = false
			loc := rePrivateKeyEnd.FindStringIndex(line)
			if loc != nil {
				tail := strings.TrimSpace(line[loc[1]:])
				if tail != "" {
					return redactSingleLine(tail), true
				}
			}
		}
		return "", false
	}

	if rePrivateKeyBegin.MatchString(line) {
		if rePrivateKeyEnd.MatchString(line) {
			replaced := rePrivateKeyBlock.ReplaceAllString(line, redactedMarker)
			return redactSingleLine(replaced), true
		}
		r.inPrivateKey = true
		loc := rePrivateKeyBegin.FindStringIndex(line)
		prefix := ""
		if loc != nil {
			prefix = redactSingleLine(line[:loc[0]])
		}
		return prefix + redactedMarker, true
	}

	return redactSingleLine(line), true
}

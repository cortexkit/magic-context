import { homedir, userInfo } from "node:os";

function escapeRegex(value: string): string {
    return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

// Whole-segment match: the key (or its components when split on common
// separators) must BE one of these words, not merely contain them as a
// substring. Bare substring matching wrongly redacts benign fields like
// `pin_key_files`, `token_budget`, and `injection_budget_tokens`.
const SECRET_WORDS = [
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "auth",
    "authorization",
    "bearer",
    "credential",
];
const SECRET_SEGMENT_PATTERN = new RegExp(
    `^(?:${SECRET_WORDS.map((w) => `${w}s?`).join("|")})$`,
    "i",
);
const TRAILING_DESCRIPTORS = new Set(["id", "ids", "value", "values", "header", "headers"]);

function redactionTypeForKey(key: string): string {
    const normalized = key
        // A key inside JSON-encoded text ends in the backslash of its escaped quote.
        .replace(/\\/g, "")
        .trim()
        .toLowerCase()
        .replace(/[^a-z0-9_.-]+/g, "_");
    const suffix = normalized.split(".").filter(Boolean).at(-1) ?? normalized;
    return suffix || "secret";
}

// The key-based patterns (the `name=value` / `"name":"value"` forms below) match
// any KEY that merely contains a word like "token". A numeric or boolean VALUE
// there is a count or flag, not a secret, and must stay readable in logs:
// `tokens.input=45000`, `hasUsageTokens=true`, `max_tokens=4096`. A number is a
// secret only when the key names one, as in `password=48151623`; the numeric rule
// at the start of SECRET_TEXT_PATTERNS hides those before this exemption applies.
// Diagnostic placeholders a log writes where a measurement is missing
// (`proxy_tokens=unavailable`). A fixed set, so a real secret that happens to
// be a plain word is still redacted.
const NON_SECRET_PLACEHOLDERS = new Set([
    "true",
    "false",
    "null",
    "undefined",
    "unavailable",
    "unknown",
    "none",
]);

// Integer or decimal, optional sign/exponent — token counts, ports, sizes —
// optionally followed by a duration/size unit (`tokenAccounting=0.4ms`,
// `12s`, `3kb`, `50%`).
const NUMERIC_VALUE_SOURCE = String.raw`[+-]?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?(?:ns|us|µs|ms|s|m|min|h|b|kb|mb|gb|kib|mib|gib|%)?`;
const NUMERIC_VALUE = new RegExp(`^${NUMERIC_VALUE_SOURCE}$`, "i");

function isNonSecretScalarValue(value: string): boolean {
    const v = value.trim();
    return NON_SECRET_PLACEHOLDERS.has(v) || NUMERIC_VALUE.test(v);
}

// Structural delimiters that end a `key=value` value in prose: `count=41555;`,
// `(chunkTokens=12000)`, `[x=1]`, `a=1, b=2`. They are not part of the value, so
// they are left in place and excluded from the scalar check. A trailing backslash
// belongs to the escaped quote that follows the value in JSON-encoded text.
const TRAILING_VALUE_DELIMITERS = /[;,)\]\\]+$/;

const SECRET_QUALIFIERS = new Set([
    "api",
    "access",
    "private",
    "client",
    "auth",
    "authorization",
    "secret",
    "bearer",
    "session",
    "refresh",
    "service",
    "x",
    "openai",
    "anthropic",
    "google",
    "github",
    "huggingface",
    "aws",
    "azure",
    // OpenID Connect `id_token`.
    "id",
]);

/**
 * Words that name a secret on their own. `key` and `token` need a qualifier
 * (`api_key`, `access_token`) because `max_tokens` or `cache_key` are not
 * secrets, but `db_password`, `secret_value` or `aws_credentials` are secrets
 * whatever comes before them.
 */
const UNQUALIFIED_SECRET_SEGMENT_PATTERN =
    /^(?:password|passwd|secret|credential|bearer|authorization)s?$/;

/**
 * Words whose number can only be the secret itself, also with a prefix written
 * together (`PGPASSWORD`). `key` and `token` are missing because their numbers
 * are mostly counts or IDs; they need a qualifier (`api_key`, `access_token`).
 */
const NUMERIC_SECRET_SEGMENT_PATTERN =
    /(?:password|passwd|secret|credential)s?$|^(?:pwd|pin|bearer|authorization)$/;

function keySegments(key: string): string[] {
    return key
        .replace(/([a-z0-9])([A-Z])/g, "$1_$2")
        .toLowerCase()
        .split(/[._-]+/)
        .filter(Boolean);
}

/**
 * Whether a number under this key is a secret rather than a count. Words after
 * the secret word make it something else (`secret_count`, `password_min_length`),
 * except descriptors of the value itself (`secret_value`).
 */
function namesNumericSecret(key: string): boolean {
    const segments = keySegments(key);
    while (segments.length > 1 && TRAILING_DESCRIPTORS.has(segments.at(-1) ?? "")) segments.pop();
    const last = segments.pop();
    if (last === undefined) return false;
    if (NUMERIC_SECRET_SEGMENT_PATTERN.test(last)) return true;
    // The plural counts them: `session_tokens=45000`.
    return /^(?:key|token)$/.test(last) && segments.some((word) => SECRET_QUALIFIERS.has(word));
}

export function isSecretKey(key: string): boolean {
    const segments = keySegments(key);
    if (segments.length === 0) return false;

    if (segments.length === 1) {
        const first = segments[0];
        return Boolean(first && SECRET_SEGMENT_PATTERN.test(first));
    }

    for (let i = 0; i < segments.length; i++) {
        const seg = segments[i];
        if (!seg || !SECRET_SEGMENT_PATTERN.test(seg)) continue;

        let trailingOk = true;
        for (let j = i + 1; j < segments.length; j++) {
            const tail = segments[j];
            if (!tail) continue;
            if (TRAILING_DESCRIPTORS.has(tail)) continue;
            if (SECRET_SEGMENT_PATTERN.test(tail)) continue;
            trailingOk = false;
            break;
        }
        if (!trailingOk) continue;
        if (UNQUALIFIED_SECRET_SEGMENT_PATTERN.test(seg)) return true;

        for (let k = i - 1; k >= 0; k--) {
            const lead = segments[k];
            if (lead && SECRET_QUALIFIERS.has(lead)) return true;
        }
    }
    return false;
}

export function sanitizePathString(value: string): string {
    const home = process.env.HOME || process.env.USERPROFILE || homedir();
    const username = userInfo().username;
    let sanitized = value;
    if (home) {
        sanitized = sanitized.replace(new RegExp(escapeRegex(home), "g"), "~");
    }
    sanitized = sanitized.replace(/\/Users\/[^/]+\//g, "/Users/<USER>/");
    sanitized = sanitized.replace(/\/home\/[^/]+\//g, "/home/<USER>/");
    sanitized = sanitized.replace(/C:\\Users\\[^\\]+\\/g, "C:\\Users\\<USER>\\");
    if (username) {
        const word = "[\\p{L}\\p{M}\\p{N}_]";
        sanitized = sanitized.replace(
            new RegExp(`(?<!${word})${escapeRegex(username)}(?!${word})`, "gu"),
            "<USER>",
        );
    }
    return sanitized;
}

type SecretTextPattern = {
    pattern: RegExp;
    replacement: string | ((match: string, ...groups: string[]) => string);
};

// A value an earlier rule or pass already replaced.
function isRedactionPlaceholder(value: string): boolean {
    return /^<[^<>]*REDACTED[^<>]*>$/.test(value.trim());
}

// A quoted value on one line. A backslash escape does not end it, and a missing
// closing quote (a cut-off log line) extends it to the end of the line. The second
// form is the same value inside JSON-encoded text, where its quotes are `\"` and a
// quote within it is `\\\"`; a bare `"` there ends the enclosing string.
const QUOTED_VALUE_SOURCES = [
    String.raw`(?<open>["'])(?<value>(?:\\[^\r\n]?|(?!\k<open>)[^\\\r\n])*)(?<close>\k<open>?)`,
    String.raw`(?<open>\\")(?<value>(?:\\{4}|\\{3}"|\\(?!")|[^"\\\r\n])*)(?<close>(?:\\")?)`,
];

/**
 * Builds the rules for `prefixSource` (which must capture `key`) before a quoted
 * value. Prefixes find the secret word with a lookahead and take the key in one
 * piece, so a long run of key characters is scanned once.
 */
function quotedValuePatterns(
    prefixSource: string,
    typeFor: (key: string, separator: string | undefined) => string | null,
): SecretTextPattern[] {
    return QUOTED_VALUE_SOURCES.map((valueSource) => ({
        pattern: new RegExp(`(?<prefix>${prefixSource})${valueSource}`, "gi"),
        replacement: (full: string, ...args: unknown[]) => {
            const { prefix, key, separator, open, value, close } = args.at(-1) as Record<
                "prefix" | "key" | "open" | "value" | "close",
                string
            > & {
                // Only the unquoted-key prefix captures its separator.
                separator?: string;
            };
            const type = typeFor(key, separator);
            if (
                type === null ||
                value.trim() === "" ||
                isNonSecretScalarValue(value) ||
                // Keep the label an earlier rule or pass gave. A quoted key always
                // sets its own label, which is the same on every pass.
                (separator !== undefined && isRedactionPlaceholder(value))
            ) {
                return full;
            }
            return `${prefix}${open}<REDACTED:${type}>${close}`;
        },
    }));
}

// Like the unquoted `key=value` rule, any key that contains a secret word counts,
// so secrets under unlisted names are caught. Two shapes are not credentials: a
// bare `key: "x"` (`Unknown key: "embedding"`) and `pwd="/some/dir"`, the working
// directory. The unquoted rules keep both too.
function quotedCredentialType(key: string, separator: string | undefined): string | null {
    if (separator === "=") return /^(?:.*[_.-])?pwd$/i.test(key) ? null : redactionTypeForKey(key);
    return /^keys?$/i.test(key) ? null : "credential";
}

// Words after "bearer" in prose ("Bearer authentication failed"). A token has a
// digit, mixed case or a longer run of letters.
const BEARER_PROSE = /^(?:[A-Z]?[a-z]{1,14}|[A-Z]{1,14})(?:[-_/.](?:[A-Z]?[a-z]{1,14})?)*$/;

const SECRET_TEXT_PATTERNS: SecretTextPattern[] = [
    {
        // A number under a key that names a secret (`password=48151623`,
        // `"pin": 4815`). The rules below read every number as a count, so this one
        // runs first. Quotes may be escaped, as in JSON-encoded text. The key is
        // taken in one piece, so a long run of key characters is scanned once.
        pattern: new RegExp(
            String.raw`(?=[A-Za-z0-9_])(?<![A-Za-z0-9_][.-]*)(?=[A-Za-z0-9_.-]*(?:key|token|secret|password|passwd|pwd|pin|bearer|authorization|credential))(?<key>[A-Za-z0-9_][A-Za-z0-9_.-]*)(?<separator>(?:\\?["'])?\s*[:=]\s*(?:\\?["'])?)(?<value>${NUMERIC_VALUE_SOURCE})(?=\\?["']|[\s,;&)\]}\\<>]|[.!?](?:\s|$)|$)`,
            "gi",
        ),
        replacement: (full: string, key: string, separator: string) =>
            namesNumericSecret(key)
                ? `${key}${separator}<REDACTED:${/^\s*:/.test(separator) ? "credential" : redactionTypeForKey(key)}>`
                : full,
    },
    {
        pattern: /\bsk-ant-(?:api03-)?[A-Za-z0-9_-]{32,}/g,
        replacement: "<ANTHROPIC_API_KEY_REDACTED>",
    },
    {
        pattern: /\bsk-(?:proj-)?[A-Za-z0-9_-]{12,}/g,
        replacement: "<OPENAI_API_KEY_REDACTED>",
    },
    {
        pattern: /\bgithub_pat_[A-Za-z0-9_]{20,}/g,
        replacement: "<GITHUB_PAT_REDACTED>",
    },
    {
        pattern: /\b(?:gh[opsu]|ghr)_[A-Za-z0-9_-]{30,}/g,
        replacement: "<GITHUB_TOKEN_REDACTED>",
    },
    {
        pattern: /\bhf_[A-Za-z0-9]{30,}/g,
        replacement: "<HUGGINGFACE_TOKEN_REDACTED>",
    },
    {
        pattern: /\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/g,
        replacement: "<AWS_ACCESS_KEY_ID_REDACTED>",
    },
    {
        pattern: /\bxox[abprsuvc]-[A-Za-z0-9-]{10,}/g,
        replacement: "<SLACK_TOKEN_REDACTED>",
    },
    {
        pattern: /\bAIza[A-Za-z0-9_-]{35}\b/g,
        replacement: "<GOOGLE_API_KEY_REDACTED>",
    },
    {
        pattern: /\b(Authorization\s*:\s*Bearer\s+)([A-Za-z0-9._~+/=-]{8,})/gi,
        replacement: (_full: string, prefix: string) => `${prefix}<REDACTED:bearer>`,
    },
    {
        // Other Authorization schemes carry credentials too; Basic is just
        // base64 of user:password.
        pattern:
            /\b((?:Proxy-)?Authorization\s*:\s*(?:Basic|Digest|Token|Negotiate|NTLM)\s+)([A-Za-z0-9._~+/=-]{4,})/gi,
        replacement: (_full: string, prefix: string) => `${prefix}<REDACTED:authorization>`,
    },
    {
        // Digest credentials are a comma-separated `name=value` list.
        pattern:
            /(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]*authorization\s*=\s*)Digest[ \t]+[\w-]+=(?:\\?"[^"\\\r\n]*\\?"|[^\s,"'\\]+)(?:[ \t]*,[ \t]*[\w-]+=(?:\\?"[^"\\\r\n]*\\?"|[^\s,"'\\]+))*/gi,
        replacement: (_full: string, prefix: string) => `${prefix}<REDACTED:authorization>`,
    },
    {
        // `authorization=Bearer <token>`: the scheme and its credential are one
        // value. A following `name=value` pair is a separate field, but `=` before a
        // delimiter or a closing quote is Base64 padding.
        pattern:
            /(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]*authorization\s*=\s*)(?:Bearer|Basic|Digest|Token|Negotiate|NTLM)[ \t]+(?![A-Za-z_][\w.-]*=(?:[^\s=.;,)\]}"'<>\\]|["'][^\s.;,)\]}]))([^\s'"`<>\\]+)/gi,
        replacement: (_full: string, prefix: string, value: string) =>
            `${prefix}<REDACTED:authorization>${value.match(TRAILING_VALUE_DELIMITERS)?.[0] ?? ""}`,
    },
    {
        // A bearer token without the `Authorization:` prefix. Challenge parameters
        // (`Bearer resource_metadata="..."`) and `name=value` fields are not tokens.
        pattern:
            /\b((?:[Bb]earer|BEARER)[ \t]+)(?![A-Za-z_]+=\w|[a-z]+(?:_[a-z]+)*="[^"\s,\]}])([A-Za-z0-9._~+/-]{6,}=*)/g,
        replacement: (full: string, prefix: string, value: string) =>
            BEARER_PROSE.test(value) ? full : `${prefix}<REDACTED:bearer>`,
    },
    {
        // API-key style headers (`x-api-key: ...`), which the `name=value`
        // pattern below does not reach because of the colon separator.
        pattern:
            /\b((?:x-)?(?:api-?key|api-?token|auth-?token|access-?token)\s*:\s*)([^\s'"`,;<>]{6,})/gi,
        replacement: (full: string, prefix: string, value: string) =>
            isNonSecretScalarValue(value) ? full : `${prefix}<REDACTED:api_key>`,
    },
    {
        // Unquoted diagnostic prose also uses colon-delimited credentials. A word
        // that names nothing else counts at the end of a longer key, too
        // (`db_password: ...`, `PGPASSWORD: ...`).
        pattern:
            /((?:\b(?:api[_-]?key|client[_-]?secret|access[_-]?token|token)|(?<![A-Za-z0-9_.-])[A-Za-z0-9_.-]{0,64}(?:secret|password|passwd|pwd))\s*:\s*)([^\s'"`,;<>]{6,})/gi,
        replacement: (full: string, prefix: string, value: string) =>
            isNonSecretScalarValue(value) ? full : `${prefix}<REDACTED:credential>`,
    },
    {
        // Credentials embedded in a URL: scheme://user:password@host.
        pattern: /\b([a-z][a-z0-9+.-]{0,63}:\/\/[^\s/:@]+:)([^\s/@]+)(@)/gi,
        replacement: (_full: string, prefix: string, _password: string, at: string) =>
            `${prefix}<REDACTED:password>${at}`,
    },
    {
        pattern: /\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+/g,
        replacement: "<JWT_REDACTED>",
    },
    {
        // A quoted value that spans lines, such as a PEM key. Its closing quote is
        // followed by space, punctuation or the end; a quote followed by anything
        // else opens a string on a later line, so the value was cut off and the next
        // rules handle it. The end is checked first, so a long value is scanned once.
        pattern:
            /(["'])(?=[^"']*(?:key|token|secret|password|auth|bearer|credential))([^"']*)\1(\s*:\s*)(["'])(?=[^"'\r\n]*[\r\n])(?=(?:\\[\s\S]|[^"'\\])*\4(?:[\s,;.!?)}\]]|$))((?:\\[\s\S]|[^"'\\])*)\4/gi,
        replacement: (
            full: string,
            quote: string,
            key: string,
            separator: string,
            valueQuote: string,
            value: string,
        ) =>
            isNonSecretScalarValue(value)
                ? full
                : `${quote}${key}${quote}${separator}${valueQuote}<REDACTED:${redactionTypeForKey(key)}>${valueQuote}`,
    },
    // A numeric/boolean value matched only because the KEY contains a secret word
    // (e.g. "max_tokens": "4096") is a count, not a secret.
    ...quotedValuePatterns(
        String.raw`(?<keyQuote>["'])(?=[^"']*(?:key|token|secret|password|passwd|auth|bearer|credential))(?<key>[^"']*)\k<keyQuote>\s*:\s*`,
        (key) => redactionTypeForKey(key),
    ),
    ...quotedValuePatterns(
        String.raw`(?=[A-Za-z0-9_])(?<![A-Za-z0-9_][.-]*)(?=[A-Za-z0-9_.-]*(?:key|token|secret|password|passwd|pwd|auth|bearer|credential))(?<key>[A-Za-z0-9_][A-Za-z0-9_.-]*)\s*(?<separator>[:=])\s*`,
        quotedCredentialType,
    ),
    {
        // A JSON object value (`tokens={"input":1}`, `{}`) is structure, not one
        // secret: the quoted-pair rule above already redacts any secret field
        // inside it, so the object is left intact. Only `{"` and `{}` count as an
        // object; any other brace-led value (`password={hunter2}`) is redacted.
        pattern:
            /(?=[A-Za-z0-9_])(?<![A-Za-z0-9_][.-]*)(?=[A-Za-z0-9_.-]*(?:key|token|secret|password|passwd|auth|bearer|credential))([A-Za-z0-9_][A-Za-z0-9_.-]*)\s*=\s*(?!\{\s*["}]|\\")([^\s'"`]+)/gi,
        replacement: (full: string, key: string, value: string) => {
            const delimiters = value.match(TRAILING_VALUE_DELIMITERS)?.[0] ?? "";
            const core = value.slice(0, value.length - delimiters.length);
            // tokens.input=45000 / hasUsageTokens=true are diagnostics, not
            // secrets — keep them readable. Real secret values are still caught
            // by the value-shaped patterns above.
            if (core === "" || isNonSecretScalarValue(core)) return full;
            return `${key}=<REDACTED:${redactionTypeForKey(key)}>${delimiters}`;
        },
    },
];

export function redactSecretText(value: string): string {
    let redacted = value;
    for (const { pattern, replacement } of SECRET_TEXT_PATTERNS) {
        if (typeof replacement === "string") {
            redacted = redacted.replace(pattern, replacement);
        } else {
            redacted = redacted.replace(
                pattern,
                replacement as (match: string, ...groups: string[]) => string,
            );
        }
    }
    return redacted;
}

export function sanitizeDiagnosticText(value: string): string {
    return redactSecretText(sanitizePathString(value));
}

// Extra shareability-only signals — patterns that mark text as unsafe to share
// with teammates but that the diagnostic sanitizer (tuned for secret/path
// REDACTION, not share-gating) does not rewrite. Kept here, NOT in
// sanitizeDiagnosticText, so diagnostic redaction output is unchanged.
const SHAREABILITY_SENSITIVE_PATTERNS: RegExp[] = [
    // Windows user home, forward- OR back-slash (sanitizePathString only rewrites
    // the backslash form).
    /\bC:\/Users\/[^/\s]+/i,
    // A `~`-rooted home path (personal/local).
    /(?:^|\s)~\/[^\s]+/,
    // Inline `key: value` / `key=value` secrets the keyed redactor misses in free
    // text (it keys on config OBJECT keys, not prose).
    /\b(?:api[_-]?key|secret|token|password|passwd|pwd|client[_-]?secret|access[_-]?key)\b\s*[:=]\s*\S+/i,
    // Local / private endpoints — environment-specific, not a shared truth.
    /\b(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\])(?::\d+)?\b/i,
    /\b(?:10|127)\.\d{1,3}\.\d{1,3}\.\d{1,3}\b/,
    /\b192\.168\.\d{1,3}\.\d{1,3}\b/,
    /\b172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}\b/,
];

export function hasShareabilitySensitiveText(text: string): boolean {
    try {
        if (sanitizeDiagnosticText(text) !== text) return true;
        return SHAREABILITY_SENSITIVE_PATTERNS.some((pattern) => pattern.test(text));
    } catch {
        return true;
    }
}

export function sanitizeConfigValue(value: unknown, keyPath: string[] = []): unknown {
    if (value === null || typeof value === "boolean") return value;
    const key = keyPath.at(-1) ?? "";
    const numeric =
        typeof value === "number" ||
        (typeof value === "string" && NUMERIC_VALUE.test(value.trim()));
    if (
        key &&
        ((typeof value !== "number" && isSecretKey(key)) || (numeric && namesNumericSecret(key)))
    ) {
        return `<REDACTED:${redactionTypeForKey(key)}>`;
    }
    if (typeof value === "number") return value;
    if (typeof value === "string") return sanitizeDiagnosticText(value);
    if (Array.isArray(value)) {
        return value.map((entry, index) => sanitizeConfigValue(entry, [...keyPath, String(index)]));
    }
    if (value && typeof value === "object") {
        return Object.fromEntries(
            Object.entries(value).map(([entryKey, entry]) => [
                entryKey,
                sanitizeConfigValue(entry, [...keyPath, entryKey]),
            ]),
        );
    }
    return value;
}

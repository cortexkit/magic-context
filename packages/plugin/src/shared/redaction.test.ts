/// <reference types="bun-types" />

import { describe, expect, test } from "bun:test";
import { userInfo } from "node:os";

import {
    hasShareabilitySensitiveText,
    isSecretKey,
    redactSecretText,
    sanitizeConfigValue,
    sanitizePathString,
} from "./redaction";

test("redacts the login at word boundaries but preserves it inside words", () => {
    const { username } = userInfo();
    const insideWord = `pre${username}suffix`;
    expect(
        sanitizePathString(`${insideWord} ${username} ${username}- ${username}. ${username}@`),
    ).toBe(`${insideWord} <USER> <USER>- <USER>. <USER>@`);
});

describe("redactSecretText — token counts and scalar diagnostics stay visible", () => {
    test("keeps numeric/boolean values whose key merely contains a secret word", () => {
        // These log shapes are counts/flags, not secrets, so they must stay readable.
        expect(redactSecretText("tokens.input=45000 cache.read=0 cache.write=0")).toBe(
            "tokens.input=45000 cache.read=0 cache.write=0",
        );
        expect(redactSecretText("hasUsageTokens=true")).toBe("hasUsageTokens=true");
        expect(redactSecretText("totalInputTokens=132000")).toBe("totalInputTokens=132000");
        expect(redactSecretText("max_tokens=4096")).toBe("max_tokens=4096");
    });

    test("keeps quoted numeric values matched only on the key word", () => {
        expect(redactSecretText('"max_tokens": "4096"')).toBe('"max_tokens": "4096"');
    });

    test("still redacts real secret string values", () => {
        // High-entropy / non-scalar values must always be redacted; only bare
        // numeric/boolean scalars are exempt from the key-based match.
        expect(redactSecretText("api_key=sk-abc123XYZsecretvalue")).toContain("<REDACTED:");
        expect(redactSecretText("api_key=sk-abc123XYZsecretvalue")).not.toContain(
            "sk-abc123XYZsecretvalue",
        );
        expect(redactSecretText('"auth_token": "tok_live_9f8e7d6c5b"')).toContain("<REDACTED:");
    });

    test("value-shaped secret patterns still fire independent of key name", () => {
        // A bearer/JWT value is caught by its own pattern even if its key is bland.
        expect(redactSecretText("Authorization: Bearer abc123def456ghi789")).toContain(
            "<REDACTED:bearer>",
        );
        expect(redactSecretText("blob=eyJhbGciOi.eyJzdWIiOiIx.SflKxwRJSMeKKF2QT4")).toContain(
            "<JWT_REDACTED>",
        );
    });
});

describe("redactSecretText — a number under a key that names a secret", () => {
    test("hides digits, quoted or not", () => {
        for (const [line, expected] of [
            ["password=48151623", "password=<REDACTED:password>"],
            ["password: 4815", "password: <REDACTED:credential>"],
            ['"password":"48151623"', '"password":"<REDACTED:password>"'],
            ['"password":48151623,"n":1', '"password":<REDACTED:password>,"n":1'],
            ["{ password: '4815' }", "{ password: '<REDACTED:credential>' }"],
            ["passwd=4815;", "passwd=<REDACTED:passwd>;"],
            ["passwd=hunter2", "passwd=<REDACTED:passwd>"],
            ["PGPASSWORD=48151623", "PGPASSWORD=<REDACTED:pgpassword>"],
            ["dbPassword=12s", "dbPassword=<REDACTED:dbpassword>"],
            ["client_secret=-48.15", "client_secret=<REDACTED:client_secret>"],
            ["secret_value=4815", "secret_value=<REDACTED:secret_value>"],
            ['credential="4815"', 'credential="<REDACTED:credential>"'],
            ["my pin=4815.", "my pin=<REDACTED:pin>."],
            ['"card_pin": "4815"', '"card_pin": "<REDACTED:card_pin>"'],
            ["https://a.test/?pin=4815&n=1", "https://a.test/?pin=<REDACTED:pin>&n=1"],
            ["api_key=48151623", "api_key=<REDACTED:api_key>"],
            ["x-api-key: 48151623", "x-api-key: <REDACTED:credential>"],
            ["sent Bearer 48151623", "sent Bearer <REDACTED:bearer>"],
            [
                String.raw`{"m":"password=\"4815\" x"}`,
                String.raw`{"m":"password=\"<REDACTED:password>\" x"}`,
            ],
            [String.raw`"{\"pin\":4815}"`, String.raw`"{\"pin\":<REDACTED:pin>}"`],
        ]) {
            const once = redactSecretText(line!);
            expect(once).toBe(expected!);
            expect(redactSecretText(once)).toBe(once);
        }
    });

    test("keeps flags, missing values and counts", () => {
        for (const line of [
            "password=null secret=undefined credential=true passwd=false",
            '"password":null,"pin":false',
            "secret_count=3 password_min_length=8 pin_key_files=2 credential_checks=4",
            "tokens=45000 session_tokens=45000 token=12 cache_key=7 key: 1234567",
            "ping=12 mapping: 1234567 pinned=3 spin_ms=4",
        ]) {
            expect(redactSecretText(line)).toBe(line);
        }
    });

    test("config dumps hide digits written as a string or as a number", () => {
        expect(
            sanitizeConfigValue({
                password: 48151623,
                passwd: "hunter2",
                pin: "4815",
                api_key: 4815,
                secret_count: 3,
                token: 5,
                port: 8080,
                secret: false,
            }),
        ).toEqual({
            password: "<REDACTED:password>",
            passwd: "<REDACTED:passwd>",
            pin: "<REDACTED:pin>",
            api_key: "<REDACTED:api_key>",
            secret_count: 3,
            token: 5,
            port: 8080,
            secret: false,
        });
    });
});

describe("hasShareabilitySensitiveText", () => {
    test("safe project facts are shareable", () => {
        expect(hasShareabilitySensitiveText(`pre${userInfo().username}suffix`)).toBe(false);
    });

    test("flags inline key:value / key=value secrets the keyed redactor misses in prose", () => {
        expect(hasShareabilitySensitiveText("Set api_key: sk-live-abc123 in the env.")).toBe(true);
        expect(hasShareabilitySensitiveText("password=hunter2 for the staging box")).toBe(true);
        expect(hasShareabilitySensitiveText("client_secret = abcdef in the OAuth app")).toBe(true);
    });

    test("flags Windows forward-slash home (sanitizePathString only rewrites backslash form)", () => {
        expect(hasShareabilitySensitiveText("logs are under C:/Users/example/AppData/mc")).toBe(
            true,
        );
    });

    test("flags ~/ rooted personal paths", () => {
        expect(hasShareabilitySensitiveText("config lives at ~/.config/opencode/x.jsonc")).toBe(
            true,
        );
    });

    test("flags local / private endpoints", () => {
        expect(hasShareabilitySensitiveText("embed endpoint is http://localhost:1234/v1")).toBe(
            true,
        );
        expect(hasShareabilitySensitiveText("the box answers on 127.0.0.1:8080")).toBe(true);
        expect(hasShareabilitySensitiveText("LAN host 192.168.1.42 runs the model")).toBe(true);
        expect(hasShareabilitySensitiveText("internal 10.0.0.5 endpoint")).toBe(true);
    });

    test("a public IP / port alone is not flagged by the private-range rules", () => {
        // 8.8.8.8 is public; no private-range or localhost pattern should match.
        expect(hasShareabilitySensitiveText("DNS resolver at 8.8.8.8")).toBe(false);
    });
});

describe("redaction gaps: unambiguous secret key names and header/URL credentials", () => {
    test("object keys naming a password, secret, credential or ID token are redacted", () => {
        for (const key of [
            "db_password",
            "id_token",
            "secret_value",
            "smtp_password",
            "aws_credentials",
        ]) {
            expect(isSecretKey(key)).toBe(true);
            expect(sanitizeConfigValue({ [key]: "hunter2-value" })).toEqual({
                [key]: expect.stringContaining("<REDACTED:"),
            });
        }
    });

    test("ambiguous key/token compounds that are counts or labels stay visible", () => {
        for (const key of [
            "max_tokens",
            "input_tokens",
            "cache_key",
            "sort_key",
            "password_min_length",
        ]) {
            expect(isSecretKey(key)).toBe(false);
        }
    });

    test("URL userinfo credentials are redacted", () => {
        const redacted = redactSecretText(
            "connecting to https://alice:s3cretPass@db.example.com/x",
        );
        expect(redacted).not.toContain("s3cretPass");
        expect(redacted).toContain("db.example.com");
    });

    test("Basic authorization and API-key headers are redacted", () => {
        const basic = redactSecretText("Authorization: Basic YWxpY2U6czNjcmV0UGFzcw==");
        expect(basic).not.toContain("YWxpY2U6czNjcmV0UGFzcw==");
        const apiKey = redactSecretText("x-api-key: live_9f8e7d6c5b4a3");
        expect(apiKey).not.toContain("live_9f8e7d6c5b4a3");
        expect(apiKey).toContain("x-api-key");
    });
});

describe("redactSecretText — diagnostic metric shapes stay visible (issue 1129)", () => {
    test("keeps a number with a duration or size unit", () => {
        expect(
            redactSecretText(
                "transform stages: prepare=1.2ms tokenAccounting=0.4ms runPipeline=24.2ms",
            ),
        ).toBe("transform stages: prepare=1.2ms tokenAccounting=0.4ms runPipeline=24.2ms");
        expect(redactSecretText("tokenWait=12s tokenBytes=3kb tokenShare=50%")).toBe(
            "tokenWait=12s tokenBytes=3kb tokenShare=50%",
        );
        expect(redactSecretText('"tokenAccounting": "0.4ms"')).toBe('"tokenAccounting": "0.4ms"');
    });

    test("leaves a key={...} object intact", () => {
        const line =
            'dreamer-reviewer response_chars=766 tokens={"input":2221,"output":1882,"max_tokens":null,"finish_reason":"stop"}';
        expect(redactSecretText(line)).toBe(line);
    });

    test("does not swallow trailing delimiters into the value", () => {
        expect(redactSecretText("historianChunkTokens=41555; boundaryDiagnostics={}")).toBe(
            "historianChunkTokens=41555; boundaryDiagnostics={}",
        );
        expect(redactSecretText("historian prompt fit: (trim; requestedChunkTokens=12000)")).toBe(
            "historian prompt fit: (trim; requestedChunkTokens=12000)",
        );
        expect(redactSecretText("[tokens=3] a_token=4, b_token=5")).toBe(
            "[tokens=3] a_token=4, b_token=5",
        );
    });

    test("keeps fixed missing-value placeholders", () => {
        expect(
            redactSecretText(
                "raw_fallback_over_context_limit proxy_bytes=100 proxy_tokens=unavailable limit=1000",
            ),
        ).toBe(
            "raw_fallback_over_context_limit proxy_bytes=100 proxy_tokens=unavailable limit=1000",
        );
        expect(redactSecretText("token=unknown auth=none")).toBe("token=unknown auth=none");
    });

    test("still redacts secrets, keeping the delimiter outside the placeholder", () => {
        expect(redactSecretText("token=abc123secretvalue")).toBe("token=<REDACTED:token>");
        expect(redactSecretText("tokens=abc123secretvalue")).toBe("tokens=<REDACTED:tokens>");
        expect(redactSecretText("password=hunter2; next=1")).toBe(
            "password=<REDACTED:password>; next=1",
        );
        expect(redactSecretText("(auth_token=tok_live_9f8e7d6c5b)")).toBe(
            "(auth_token=<REDACTED:auth_token>)",
        );
        // A digit-led secret is not a unit-suffixed number.
        expect(redactSecretText("token=12345abcdef")).toBe("token=<REDACTED:token>");
        // A placeholder word inside a longer value is not a placeholder.
        expect(redactSecretText("secret=unavailable-x9f8")).toBe("secret=<REDACTED:secret>");
        // Secret fields inside an object are redacted by the quoted-pair rule.
        expect(redactSecretText('creds={"api_key":"tok_live_9f8e7d6c5b","n":1}')).toBe(
            'creds={"api_key":"<REDACTED:api_key>","n":1}',
        );
        // A brace-led value that is not a JSON object is still one secret.
        expect(redactSecretText("password={hunter2}")).toBe("password=<REDACTED:password>");
        expect(redactSecretText("api_key={tok_live_9f8e7d6c5b};")).toBe(
            "api_key=<REDACTED:api_key>;",
        );
    });
});

describe("public diagnostic credential shapes", () => {
    test("redacts an unquoted colon credential at the end of a longer key", () => {
        expect(
            redactSecretText("db_password: hunter2 PGPASSWORD: s3cr3t! x.y-secret: abc123"),
        ).toBe(
            "db_password: <REDACTED:credential> PGPASSWORD: <REDACTED:credential> x.y-secret: <REDACTED:credential>",
        );
        // A longer word that goes on names something else.
        expect(redactSecretText("password_hint: grandma secret_store: keychain")).toBe(
            "password_hint: grandma secret_store: keychain",
        );
    });

    test("redacts unquoted colon credentials without removing scalar diagnostics", () => {
        expect(redactSecretText("password: colonSecret700 token: anotherSecret700")).toBe(
            "password: <REDACTED:credential> token: <REDACTED:credential>",
        );
        expect(redactSecretText("token: 1234567 secret: false")).toBe(
            "token: 1234567 secret: false",
        );
    });
    test("redacts hyphenated and underscored GitHub token payloads completely", () => {
        expect(redactSecretText("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890-extra_payload")).toBe(
            "<GITHUB_TOKEN_REDACTED>",
        );
    });
});

describe("quoted credential values (issue 1111)", () => {
    test("redacts quoted values after `=` and `:` and keeps the quote style", () => {
        expect(redactSecretText('password="hunter2secret"')).toBe('password="<REDACTED:password>"');
        expect(redactSecretText("api_key = 'abcdef123456'")).toBe("api_key = '<REDACTED:api_key>'");
        expect(redactSecretText('token: "abcdef123456"')).toBe('token: "<REDACTED:credential>"');
        expect(redactSecretText('--password="two words" --verbose')).toBe(
            '--password="<REDACTED:password>" --verbose',
        );
    });

    test("redacts JS object literals and leaves the other fields readable", () => {
        expect(
            redactSecretText(`{ user: 'bob', password: 'hunter2', accessToken: "a b", n: 1 }`),
        ).toBe(
            `{ user: 'bob', password: '<REDACTED:credential>', accessToken: "<REDACTED:credential>", n: 1 }`,
        );
        // Unlisted key names that contain a secret word are covered too.
        expect(redactSecretText("{ encryptionKey: 'abc123' }")).toBe(
            "{ encryptionKey: '<REDACTED:credential>' }",
        );
        expect(redactSecretText('Unknown key: "embedding"')).toBe('Unknown key: "embedding"');
    });

    test("an escaped quote or the other quote character does not end the value", () => {
        expect(redactSecretText(String.raw`password="ab\"cd ef" next=1`)).toBe(
            'password="<REDACTED:password>" next=1',
        );
        expect(redactSecretText(String.raw`{ secret: 'ab\'cd', n: 1 }`)).toBe(
            "{ secret: '<REDACTED:credential>', n: 1 }",
        );
        expect(redactSecretText(`password="it's-secret"`)).toBe('password="<REDACTED:password>"');
        expect(redactSecretText(String.raw`{"password":"ab\"cd","n":1}`)).toBe(
            '{"password":"<REDACTED:password>","n":1}',
        );
        // An escaped backslash before the quote does end it.
        expect(redactSecretText(String.raw`password="ab\\" next="ok"`)).toBe(
            'password="<REDACTED:password>" next="ok"',
        );
    });

    test("a value without a closing quote is redacted to the end of its line", () => {
        expect(redactSecretText('password="cut off val\nnext line "ok"')).toBe(
            'password="<REDACTED:password>\nnext line "ok"',
        );
        expect(redactSecretText("token: 'cut\\")).toBe("token: '<REDACTED:credential>");
        expect(redactSecretText('{"password":"cut off\n{"token":"madeUp2x"}')).toBe(
            '{"password":"<REDACTED:password>\n{"token":"<REDACTED:token>"}',
        );
    });

    test("redacts quoted values inside JSON-encoded text", () => {
        expect(redactSecretText(String.raw`{"message":"bad api_key=\"ab cd\" here"}`)).toBe(
            String.raw`{"message":"bad api_key=\"<REDACTED:api_key>\" here"}`,
        );
        expect(redactSecretText(String.raw`"{\"password\":\"ab\\\"cd\",\"n\":1}"`)).toBe(
            String.raw`"{\"password\":\"<REDACTED:password>\",\"n\":1}"`,
        );
        expect(redactSecretText(String.raw`{"message":"password=\"cut off"}`)).toBe(
            String.raw`{"message":"password=\"<REDACTED:password>"}`,
        );
    });

    test("still redacts a quoted field whose value spans lines", () => {
        expect(redactSecretText('{"private_key":"line one\nline two","n":1}')).toBe(
            '{"private_key":"<REDACTED:private_key>","n":1}',
        );
        // With a backslash in the value, or prose after the closing quote.
        expect(redactSecretText('{"secret":"first\\part\nsecond","n":1}')).toBe(
            '{"secret":"<REDACTED:secret>","n":1}',
        );
        expect(redactSecretText('{"secret":"first\nsecond" trailing prose')).toBe(
            '{"secret":"<REDACTED:secret>" trailing prose',
        );
    });

    test("keeps numbers, booleans, empty and already redacted values", () => {
        for (const line of [
            'max_tokens="4096"',
            "useToken='true' token: \"false\"",
            "password=\"\" secret: ''",
            'password="<REDACTED:password>"',
            'api_key: "<OPENAI_API_KEY_REDACTED>"',
            'pwd="/srv/app"',
        ]) {
            expect(redactSecretText(line)).toBe(line);
        }
        // A quoted key keeps setting its own label.
        expect(redactSecretText('"api_key":"<OPENAI_API_KEY_REDACTED>"')).toBe(
            '"api_key":"<REDACTED:api_key>"',
        );
    });
});

describe("bearer tokens without an `Authorization:` header (issue 1111)", () => {
    test("authorization=Bearer hides the token, not just the word", () => {
        expect(redactSecretText("authorization=Bearer abcdef1234567890 status=401")).toBe(
            "authorization=<REDACTED:authorization> status=401",
        );
        expect(redactSecretText("(authorization=Bearer madeuptoken)")).toBe(
            "(authorization=<REDACTED:authorization>)",
        );
        expect(redactSecretText('authorization="Bearer abcdef1234567890"')).toBe(
            'authorization="<REDACTED:authorization>"',
        );
        // The next field is not the credential.
        expect(redactSecretText("authorization=bearer status=401")).toBe(
            "authorization=<REDACTED:authorization> status=401",
        );
    });

    test("Base64 padding is part of the credential, not the start of a field", () => {
        for (const [open, close] of [
            ["(", ")"],
            ['"', '"'],
            ['{"m":"', '","n":1}'],
            ['{"m":"x \\"', '\\" y"}'],
        ]) {
            const redacted = redactSecretText(`${open}authorization=Basic bWFkZXVwOng=${close}`);
            expect(redacted).toBe(`${open}authorization=<REDACTED:authorization>${close}`);
        }
        expect(redactSecretText("authorization=Basic bWFkZXVwOng=.")).toBe(
            "authorization=<REDACTED:authorization>",
        );
    });

    test("authorization=Digest hides every parameter", () => {
        expect(
            redactSecretText(
                'authorization=Digest username="alice", realm="r", response="abc123" status=401',
            ),
        ).toBe("authorization=<REDACTED:authorization> status=401");
        expect(
            redactSecretText(
                String.raw`{"m":"authorization=Digest username=\"alice\", response=\"abc123\" end"}`,
            ),
        ).toBe('{"m":"authorization=<REDACTED:authorization> end"}');
        expect(redactSecretText("authorization=Digest username=alice, response=abc123")).toBe(
            "authorization=<REDACTED:authorization>",
        );
    });

    test("a bare Bearer token is redacted", () => {
        expect(redactSecretText("sent Bearer abcdef1234567890xyz, got 401")).toBe(
            "sent Bearer <REDACTED:bearer>, got 401",
        );
        expect(redactSecretText('["Bearer bWFkZXVwMQ="]')).toBe('["Bearer <REDACTED:bearer>"]');
        expect(redactSecretText("Bearer abcdefghijklmnopqrst")).toBe("Bearer <REDACTED:bearer>");
    });

    test("prose and challenge parameters after bearer stay readable", () => {
        for (const line of [
            "Bearer authentication failed; bearer token missing",
            'WWW-Authenticate: Bearer resource_metadata="https://example.test/a", error="invalid_token"',
            "bearer requestId=12345",
        ]) {
            expect(redactSecretText(line)).toBe(line);
        }
    });

    test("redacting twice gives the same text", () => {
        const once = redactSecretText(
            `DB_PASSWORD="p4ss w0rd" secret: 'abcdef123456' authorization=Bearer abc123def456 Bearer abc123def456 {"token":"x\\"y`,
        );
        expect(once).not.toMatch(/p4ss|w0rd|abcdef|abc123|x\\/);
        expect(redactSecretText(once)).toBe(once);
    });
});

describe("long runs of one character (issue 1111)", () => {
    // Quadratic matching would take seconds here; there is no tight limit on purpose.
    test("a line of 40,000 dashes comes back unchanged", () => {
        const line = "-".repeat(40_000);
        expect(redactSecretText(line)).toBe(line);
        expect(redactSecretText(`${line}password="hunter2"`)).toBe(
            `${line}password="<REDACTED:password>"`,
        );
    });

    test.each([
        ["a-", 20_000],
        ["key-", 10_000],
        ["key", 20_000],
        ["a.", 20_000],
    ])("%s repeated comes back unchanged, also after a quote", (part, count) => {
        for (const text of [part.repeat(count), `"${part.repeat(count)}`]) {
            expect(redactSecretText(text)).toBe(text);
        }
    });

    test("an unclosed quoted value with 40,000 line breaks comes back", () => {
        const text = `"key":"${"\n".repeat(40_000)}`;
        expect(redactSecretText(text)).toBe(text);
    });
});

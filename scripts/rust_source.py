"""Rust source tokens for static checks that do not compile the crate."""

import re
from typing import NamedTuple

RAW_STRING = re.compile(r'(?:br|cr|r)(#*)"')


class Token(NamedTuple):
    text: str
    start: int
    end: int


def tokens(source: str) -> list[Token]:
    """Tokenize enough Rust to match module braces without reading literal contents."""
    result = []
    i = 0
    while i < len(source):
        start = i
        if source[i].isspace():
            i += 1
            continue
        if source.startswith("//", i):
            end = source.find("\n", i)
            i = len(source) if end < 0 else end
            continue
        if source.startswith("/*", i):
            depth = 1
            i += 2
            while i < len(source) and depth:
                if source.startswith("/*", i):
                    depth += 1
                    i += 2
                elif source.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            if depth:
                raise ValueError("unterminated block comment")
            continue

        raw = RAW_STRING.match(source, i)
        if raw:
            closing = '"' + raw.group(1)
            end = source.find(closing, raw.end())
            if end < 0:
                raise ValueError("unterminated raw string")
            i = end + len(closing)
            result.append(Token("literal", start, i))
            continue
        if source[i] == '"':
            i += 1
            while i < len(source) and source[i] != '"':
                i += 2 if source[i] == "\\" else 1
            if i >= len(source):
                raise ValueError("unterminated string")
            i += 1
            result.append(Token("literal", start, i))
            continue
        if source[i] == "'":
            # A lifetime has no closing quote after one character or escape.
            end = i + 1
            if source.startswith("\\u{", end):
                close = source.find("}", end + 3)
                end = len(source) if close < 0 else close + 1
            elif source.startswith("\\x", end):
                end += 4
            elif source.startswith("\\", end):
                end += 2
            else:
                end += 1
            if end < len(source) and source[end] == "'":
                i = end + 1
                result.append(Token("literal", start, i))
                continue
        if source[i].isalpha() or source[i] == "_":
            if source.startswith("r#", i):
                i += 2  # A raw identifier is not a raw string, but is one module name.
            i += 1
            while i < len(source) and (source[i].isalnum() or source[i] == "_"):
                i += 1
        else:
            i += 1
        result.append(Token(source[start:i], start, i))
    return result


def group_end(items: list[Token], start: int, opening: str, closing: str) -> int:
    depth = 0
    for i in range(start, len(items)):
        if items[i].text == opening:
            depth += 1
        elif items[i].text == closing:
            depth -= 1
            if depth == 0:
                return i + 1
    raise ValueError(f"unclosed {opening}")

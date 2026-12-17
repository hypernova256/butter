#!/usr/bin/env python3
"""Converts Betterleaks' default rules to the gitleaks format butter reads.

Usage: convert.py BETTERLEAKS_TOML COMMIT > default.toml

Betterleaks filters findings with Expr expressions; a true filter discards the
finding. This keeps the parts that map onto gitleaks rules and drops the rest:

- `entropy(finding["secret"]) < N` or `<= N` becomes `entropy = N`.
- `matchesAny(finding["secret"], [...])` becomes an allowlist of regexes.
- `containsAny(finding["secret"], [...])` becomes allowlist stopwords.
- Anything else, such as `tokenRatio`, is dropped.

Every dropped filter only discards findings, so dropping one makes butter
redact more than Betterleaks would report, never less. Validation, analysis,
and revocation are dropped: butter never sends a finding anywhere.

Rules that only help other rules (`skipReport`) and rules scoped to file
paths are skipped, since timeline text has no path.
"""

import json
import re
import sys
import tomllib


def split_top_level(expr, separator):
    """Splits `expr` on `separator` outside brackets, parentheses, and strings."""
    parts, depth, quote, start, i = [], 0, None, 0, 0
    while i < len(expr):
        char = expr[i]
        if quote:
            if char == "\\" and quote == '"':
                i += 1
            elif char == quote:
                quote = None
        elif char in "`\"":
            quote = char
        elif char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
        elif depth == 0 and expr.startswith(separator, i):
            parts.append(expr[start:i])
            start = i + len(separator)
            i = start
            continue
        i += 1
    parts.append(expr[start:])
    return [part.strip() for part in parts]


def string_list(text):
    """The string literals in an Expr list: backtick-raw or JSON-like quoted."""
    items = []
    for raw, quoted in re.findall(r'`([^`]*)`|"((?:[^"\\]|\\.)*)"', text):
        items.append(raw if raw or not quoted else json.loads(f'"{quoted}"'))
    return items


def strip_parens(expr):
    """Removes parentheses that enclose all of `expr`."""
    while expr.startswith("(") and expr.endswith(")"):
        depth, quote, index = 0, None, 0
        while index < len(expr):
            char = expr[index]
            if quote:
                if char == "\\" and quote == '"':
                    index += 1
                elif char == quote:
                    quote = None
            elif char in "`\"":
                quote = char
            elif char in "([{":
                depth += 1
            elif char in ")]}":
                depth -= 1
                if depth == 0 and index < len(expr) - 1:
                    return expr
            index += 1
        expr = expr[1:-1].strip()
    return expr


ENTROPY = re.compile(r'^entropy\(finding\["secret"\]\)\s*<=?\s*([0-9.]+)$')
MATCHES = re.compile(r'^matchesAny\(finding\["secret"\],\s*\[(.*)\]\)$', re.S)
CONTAINS = re.compile(r'^containsAny\(finding\["secret"\],\s*\[(.*)\]\)$', re.S)


def convert_filter(expr):
    """Returns (entropy, allowlist regexes, stopwords, dropped clause count)."""
    entropy, regexes, stopwords, dropped = None, [], [], 0
    expr = "\n".join(
        line for line in expr.splitlines() if not line.strip().startswith("//")
    ).strip()
    if not expr:
        return entropy, regexes, stopwords, dropped
    if re.search(r"\blet\b", expr):
        return entropy, regexes, stopwords, 1
    for clause in split_top_level(strip_parens(expr), "||"):
        clause = strip_parens(clause)
        if match := ENTROPY.match(clause):
            entropy = float(match.group(1))
        elif match := MATCHES.match(clause):
            regexes += string_list(match.group(1))
        elif match := CONTAINS.match(clause):
            stopwords += string_list(match.group(1))
        else:
            dropped += 1
    return entropy, regexes, stopwords, dropped


def toml_string(value):
    return json.dumps(value, ensure_ascii=False)


def toml_list(values):
    return "[" + ", ".join(toml_string(value) for value in values) + "]"


def main():
    path, commit = sys.argv[1], sys.argv[2]
    with open(path, "rb") as file:
        config = tomllib.load(file)

    out = [
        "# Butter's default secret rules, converted from Betterleaks",
        f"# (https://github.com/betterleaks/betterleaks, commit {commit}) by",
        "# convert.py. Do not edit by hand. Betterleaks is MIT-licensed; see",
        "# LICENSE-betterleaks.",
        "",
    ]
    _, regexes, stopwords, _ = convert_filter(config.get("filter", ""))
    out += ["[allowlist]", f"regexes = {toml_list(regexes)}", f"stopwords = {toml_list(stopwords)}", ""]

    kept = skipped = dropped_filters = 0
    for rule in config["rules"]:
        if rule.get("skipReport") or "path" in rule or not rule.get("regex"):
            skipped += 1
            continue
        entropy, regexes, stopwords, dropped = convert_filter(rule.get("filter", ""))
        dropped_filters += dropped > 0
        out += [
            "[[rules]]",
            f"id = {toml_string(rule['id'])}",
            f"description = {toml_string(rule['description'])}",
            f"regex = {toml_string(rule['regex'])}",
        ]
        if "valueGroup" in rule:
            out.append(f"secretGroup = {rule['valueGroup']}")
        if entropy is not None:
            out.append(f"entropy = {entropy}")
        out.append(f"keywords = {toml_list(rule.get('keywords', []))}")
        if regexes or stopwords:
            out.append("[[rules.allowlists]]")
            if regexes:
                out += ['regexTarget = "secret"', f"regexes = {toml_list(regexes)}"]
            if stopwords:
                out.append(f"stopwords = {toml_list(stopwords)}")
        out.append("")
        kept += 1

    sys.stdout.write("\n".join(out))
    print(
        f"kept {kept} rules, skipped {skipped}, "
        f"dropped some filtering from {dropped_filters}",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()

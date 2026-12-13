#!/usr/bin/env python3
"""Strict whole-tree i18n gate for Blockfield Launcher (RU / UK / EN).

Checks:
1. PO catalog integrity for native/app/lang/{eng,ukr}/LC_MESSAGES/blockfield-native.po:
   - Valid gettext syntax (multiline msgid/msgstr, msgctxt, plural msgid_plural/msgstr[0..n]).
   - No duplicate (msgctxt, msgid) entries, no empty translations, no fuzzy or obsolete entries.
   - 100% key and msgid_plural parity between eng and ukr catalogs.
   - Matching placeholder multisets ({}, {0}, {name}, %s, %d, ...) across RU, UK, and EN.
2. Canonical glossary and tone rules from docs/i18n-glossary.json across:
   - Russian msgid/msgid_plural, Ukrainian msgstr, and English msgstr in .po catalogs.
   - Russian, Ukrainian, and English arms of Rust tr!(ru, uk, en) calls and [&str; 3] tables.
3. Static coverage and stale-key detection:
   - Every @tr(...) in native/app/ui/*.slint and every gettext tr("...") / trn("...", "...")
     in native/app/src/**/*.rs and core/*/src/**/*.rs exists in both eng and ukr .po catalogs.
   - Every non-header msgid in both .po catalogs is referenced (no unused/stale keys).
   - No unwrapped Cyrillic string literals in native/app/ui/*.slint (except explicit autonyms
     in lang.slint or lines marked `// i18n-ignore: <reason>`).
4. Whole-tree Rust hardcoded-Cyrillic guard across production native/app/src and core/*/src:
   - Lexer-based scanner that skips comments, #[cfg(test)] items, fixtures/e2e harnesses
     (fixtures.rs, settings_fixtures.rs, main_e2e.rs), log/print macros, tr!(...) calls,
     and `// i18n-ignore: <reason>` annotations.
   - Validates tr!(ru, uk, en) arity, placeholder parity, and glossary compliance.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

GLOSSARY_REL = "docs/i18n-glossary.json"
PO_FILES = {
    "en": "native/app/lang/eng/LC_MESSAGES/blockfield-native.po",
    "uk": "native/app/lang/ukr/LC_MESSAGES/blockfield-native.po",
}
SLINT_DIR = "native/app/ui"
RUST_SOURCE_GLOBS = (
    "native/app/src/**/*.rs",
    "core/*/src/**/*.rs",
)
EXCLUDED_RUST_FILES = frozenset(
    {
        "fixtures.rs",
        "settings_fixtures.rs",
        "main_e2e.rs",
    }
)
# Language autonyms in the language picker (native/app/ui/lang.slint) are intentionally
# written in their own script rather than translated.
SLINT_AUTONYM_FILE = "native/app/ui/lang.slint"
SLINT_AUTONYMS = frozenset({"Русский", "Українська"})

LOG_MACROS = frozenset(
    {
        "eprintln",
        "println",
        "eprint",
        "print",
        "dbg",
        "trace",
        "debug",
        "info",
        "warn",
        "error",
    }
)

CYRILLIC_RE = re.compile(r"[А-Яа-яЁёІіЇїЄєҐґ]")
PLACEHOLDER_RE = re.compile(
    r"\{\{|\}\}|%%"
    r"|(?P<token>\{[A-Za-z0-9_.-]*(?::[^}]*)?\}"
    r"|%(?:\d+\$)?[-+#0,(]*\d*(?:\.\d+)?[sdfegxcbohaSDFEGXCBOHA])"
)
PLURAL_COUNT_RE = re.compile(r"nplurals\s*=\s*(\d+)")
I18N_IGNORE_RE = re.compile(r"//\s*i18n-ignore:\s*\S+")
I18N_IGNORE_START_RE = re.compile(r"//\s*i18n-ignore-start:\s*\S+")
I18N_IGNORE_END_RE = re.compile(r"//\s*i18n-ignore-end\b")
RUST_RAW_STR_RE = re.compile(r"(?:[bc])?r(#*)\"")
RUST_CHAR_RE = re.compile(
    r"b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'"
)
PO_PLURAL_INDEX_RE = re.compile(r"^msgstr\[(\d+)\]\s+(.*)$")

PoKey = tuple[str | None, str]


@dataclass(frozen=True)
class GlossaryRule:
    id: str
    locales: tuple[str, ...]
    pattern: re.Pattern[str]
    preferred: str
    reason: str


@dataclass
class PoEntry:
    msgctxt: str | None = None
    msgid: str | None = None
    msgid_plural: str | None = None
    msgstr: str | None = None
    msgstr_plural: dict[int, str] = field(default_factory=dict)
    fuzzy: bool = False
    line: int = 0

    @property
    def key(self) -> PoKey:
        assert self.msgid is not None
        return (self.msgctxt, self.msgid)


@dataclass(frozen=True)
class PoCatalog:
    path: Path
    nplurals: int | None
    entries: dict[PoKey, PoEntry]
    header_fuzzy: bool


@dataclass(frozen=True)
class TrRef:
    msgctxt: str | None
    msgid: str
    msgid_plural: str | None
    rel_path: str
    line: int

    @property
    def key(self) -> PoKey:
        return (self.msgctxt, self.msgid)


@dataclass(frozen=True)
class Token:
    kind: str  # "ident", "str", "char", "punct", "comment"
    value: str
    line: int
    raw: str = ""


def _short(text: str, limit: int = 90) -> str:
    compact = text.replace("\n", "\\n")
    if len(compact) <= limit:
        return repr(compact)
    return repr(compact[: limit - 1] + "…")


def _format_key(key: PoKey) -> str:
    msgctxt, msgid = key
    if msgctxt is None:
        return _short(msgid)
    return f"{_short(msgctxt)} => {_short(msgid)}"


def extract_placeholders(text: str) -> Counter[str]:
    """Return multiset of format placeholders ({}, {0}, {name}, %s, %d, ...)."""
    return Counter(
        m.group("token")
        for m in PLACEHOLDER_RE.finditer(text)
        if m.group("token") is not None
    )


def _unescape_c_string(raw_quoted: str, *, context: str) -> str:
    """Decode a double-quoted PO/Slint/Rust-style string literal."""
    if len(raw_quoted) < 2 or raw_quoted[0] != '"' or raw_quoted[-1] != '"':
        raise ValueError(f"{context}: malformed string literal {raw_quoted!r}")
    body = raw_quoted[1:-1]
    out: list[str] = []
    i = 0
    n = len(body)
    simple = {
        "\\": "\\",
        '"': '"',
        "'": "'",
        "n": "\n",
        "r": "\r",
        "t": "\t",
        "v": "\v",
        "f": "\f",
        "a": "\a",
        "b": "\b",
        "0": "\0",
    }
    while i < n:
        ch = body[i]
        if ch != "\\":
            out.append(ch)
            i += 1
            continue
        if i + 1 >= n:
            raise ValueError(f"{context}: trailing backslash in {raw_quoted!r}")
        nxt = body[i + 1]
        if nxt in simple:
            out.append(simple[nxt])
            i += 2
        elif nxt == "\n":
            # Rust/Slint escaped newline trims leading horizontal whitespace on next line.
            i += 2
            while i < n and body[i] in (" ", "\t"):
                i += 1
        elif nxt == "u" and i + 2 < n and body[i + 2] == "{":
            close = body.find("}", i + 3)
            if close == -1:
                raise ValueError(
                    f"{context}: unterminated unicode escape in {raw_quoted!r}"
                )
            code = int(body[i + 3 : close].replace("_", ""), 16)
            out.append(chr(code))
            i = close + 1
        elif nxt == "x" and i + 3 < n:
            code = int(body[i + 2 : i + 4], 16)
            out.append(chr(code))
            i += 4
        else:
            out.append("\\" + nxt)
            i += 2
    return "".join(out)


def load_glossary(root: Path, errors: list[str]) -> list[GlossaryRule]:
    path = root / GLOSSARY_REL
    if not path.is_file():
        errors.append(f"[glossary] Missing {GLOSSARY_REL}")
        return []
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        errors.append(f"[glossary] Failed to read {GLOSSARY_REL}: {exc}")
        return []
    rules: list[GlossaryRule] = []
    for item in data.get("forbiddenTerms", []):
        flags = 0 if item.get("caseSensitive") else re.IGNORECASE
        rules.append(
            GlossaryRule(
                id=item["id"],
                locales=tuple(item["locales"]),
                pattern=re.compile(item["pattern"], flags),
                preferred=item.get("preferred", ""),
                reason=item.get("reason", ""),
            )
        )
    return rules


def check_glossary_text(
    text: str,
    locale: str,
    rules: list[GlossaryRule],
    *,
    location: str,
    errors: list[str],
    skip_legal: bool = False,
) -> None:
    for rule in rules:
        if locale not in rule.locales:
            continue
        if skip_legal and rule.id in ("formal_vy_ru", "formal_vy_uk"):
            continue
        match = rule.pattern.search(text)
        if match:
            errors.append(
                f"[glossary:{rule.id}] {location} ({locale}): matched "
                f"{match.group(0)!r} in {_short(text)} — {rule.reason} "
                f"(preferred: {rule.preferred})"
            )


def parse_po(path: Path, rel_path: str, errors: list[str]) -> PoCatalog | None:
    if not path.is_file():
        errors.append(f"[po] Missing catalog {rel_path}")
        return None
    try:
        content = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        errors.append(f"[po] Cannot read {rel_path} as UTF-8: {exc}")
        return None

    entries: dict[PoKey, PoEntry] = {}
    nplurals: int | None = None
    header_fuzzy = False

    cur: PoEntry | None = None
    active_field: tuple[str, int | None] | None = None
    pending_fuzzy = False

    def flush() -> None:
        nonlocal cur, active_field, nplurals, header_fuzzy
        if cur is None:
            return
        entry = cur
        cur = None
        active_field = None
        if entry.msgid is None:
            return
        if entry.msgid == "" and entry.msgctxt is None:
            if entry.fuzzy:
                header_fuzzy = True
                errors.append(f"[po] {rel_path}:{entry.line}: header entry is fuzzy")
            header_text = entry.msgstr or ""
            m = PLURAL_COUNT_RE.search(header_text)
            if m:
                nplurals = int(m.group(1))
            return

        if entry.fuzzy:
            errors.append(
                f"[po] {rel_path}:{entry.line}: fuzzy translation for "
                f"{_format_key(entry.key)}"
            )

        if entry.key in entries:
            prev = entries[entry.key]
            errors.append(
                f"[po] {rel_path}:{entry.line}: duplicate msgid "
                f"{_format_key(entry.key)} (first seen at line {prev.line})"
            )
            return

        if entry.msgid_plural is not None:
            if entry.msgstr is not None:
                errors.append(
                    f"[po] {rel_path}:{entry.line}: plural entry "
                    f"{_format_key(entry.key)} mixes singular msgstr with msgid_plural"
                )
            expected = nplurals if nplurals is not None else 2
            expected_indices = list(range(expected))
            missing_idx = [
                idx for idx in expected_indices if idx not in entry.msgstr_plural
            ]
            if missing_idx:
                errors.append(
                    f"[po] {rel_path}:{entry.line}: plural entry "
                    f"{_format_key(entry.key)} missing msgstr indices {missing_idx}"
                )
            for idx, val in sorted(entry.msgstr_plural.items()):
                if val == "":
                    errors.append(
                        f"[po] {rel_path}:{entry.line}: empty msgstr[{idx}] for "
                        f"{_format_key(entry.key)}"
                    )
        else:
            if entry.msgstr_plural:
                errors.append(
                    f"[po] {rel_path}:{entry.line}: msgstr[n] without msgid_plural for "
                    f"{_format_key(entry.key)}"
                )
            if entry.msgstr is None or entry.msgstr == "":
                errors.append(
                    f"[po] {rel_path}:{entry.line}: empty translation for "
                    f"{_format_key(entry.key)}"
                )

        entries[entry.key] = entry

    def ensure_entry(lineno: int) -> PoEntry:
        nonlocal cur, pending_fuzzy
        if cur is None:
            cur = PoEntry(fuzzy=pending_fuzzy, line=lineno)
            pending_fuzzy = False
        return cur

    for lineno, raw_line in enumerate(content.splitlines(), 1):
        line = raw_line.strip()
        if not line:
            flush()
            pending_fuzzy = False
            continue
        if line.startswith("#~"):
            errors.append(
                f"[po] {rel_path}:{lineno}: obsolete commented entry (#~) must be removed"
            )
            continue
        if line.startswith("#,"):
            flags = {part.strip() for part in line[2:].split(",")}
            if "fuzzy" in flags:
                if cur is not None:
                    cur.fuzzy = True
                else:
                    pending_fuzzy = True
            continue
        if line.startswith("#"):
            continue

        try:
            if line.startswith("msgctxt "):
                if cur is not None and (
                    cur.msgid is not None or cur.msgstr is not None or cur.msgstr_plural
                ):
                    flush()
                entry = ensure_entry(lineno)
                entry.msgctxt = _unescape_c_string(
                    line[len("msgctxt ") :].strip(), context=f"{rel_path}:{lineno}"
                )
                active_field = ("msgctxt", None)
            elif line.startswith("msgid_plural "):
                entry = ensure_entry(lineno)
                entry.msgid_plural = _unescape_c_string(
                    line[len("msgid_plural ") :].strip(), context=f"{rel_path}:{lineno}"
                )
                active_field = ("msgid_plural", None)
            elif line.startswith("msgid "):
                if cur is not None and cur.msgid is not None:
                    flush()
                entry = ensure_entry(lineno)
                entry.line = lineno
                entry.msgid = _unescape_c_string(
                    line[len("msgid ") :].strip(), context=f"{rel_path}:{lineno}"
                )
                active_field = ("msgid", None)
            elif line.startswith("msgstr "):
                entry = ensure_entry(lineno)
                entry.msgstr = _unescape_c_string(
                    line[len("msgstr ") :].strip(), context=f"{rel_path}:{lineno}"
                )
                active_field = ("msgstr", None)
            elif m := PO_PLURAL_INDEX_RE.match(line):
                idx = int(m.group(1))
                entry = ensure_entry(lineno)
                entry.msgstr_plural[idx] = _unescape_c_string(
                    m.group(2).strip(), context=f"{rel_path}:{lineno}"
                )
                active_field = ("msgstr_plural", idx)
            elif line.startswith('"'):
                if cur is None or active_field is None:
                    errors.append(
                        f"[po] {rel_path}:{lineno}: stray quoted continuation line"
                    )
                    continue
                chunk = _unescape_c_string(line, context=f"{rel_path}:{lineno}")
                fname, fidx = active_field
                if fname == "msgctxt":
                    cur.msgctxt = (cur.msgctxt or "") + chunk
                elif fname == "msgid":
                    cur.msgid = (cur.msgid or "") + chunk
                elif fname == "msgid_plural":
                    cur.msgid_plural = (cur.msgid_plural or "") + chunk
                elif fname == "msgstr":
                    cur.msgstr = (cur.msgstr or "") + chunk
                elif fname == "msgstr_plural" and fidx is not None:
                    cur.msgstr_plural[fidx] = cur.msgstr_plural.get(fidx, "") + chunk
            else:
                errors.append(
                    f"[po] {rel_path}:{lineno}: unrecognized PO directive {line!r}"
                )
        except ValueError as exc:
            errors.append(f"[po] {exc}")

    flush()
    return PoCatalog(
        path=path,
        nplurals=nplurals,
        entries=entries,
        header_fuzzy=header_fuzzy,
    )


def validate_po_catalogs(
    catalogs: dict[str, PoCatalog],
    rules: list[GlossaryRule],
    errors: list[str],
) -> None:
    if set(catalogs) != {"en", "uk"}:
        return
    en = catalogs["en"]
    uk = catalogs["uk"]
    en_keys = set(en.entries)
    uk_keys = set(uk.entries)

    for key in sorted(en_keys - uk_keys, key=lambda k: (k[0] or "", k[1])):
        entry = en.entries[key]
        errors.append(
            f"[po-parity] Key {_format_key(key)} present in eng "
            f"(line {entry.line}) but missing in ukr"
        )
    for key in sorted(uk_keys - en_keys, key=lambda k: (k[0] or "", k[1])):
        entry = uk.entries[key]
        errors.append(
            f"[po-parity] Key {_format_key(key)} present in ukr "
            f"(line {entry.line}) but missing in eng"
        )

    # Check shared keys: msgid_plural parity, placeholders, and glossary.
    shared = sorted(en_keys & uk_keys, key=lambda k: (k[0] or "", k[1]))
    for key in shared:
        en_e = en.entries[key]
        uk_e = uk.entries[key]
        if en_e.msgid_plural != uk_e.msgid_plural:
            errors.append(
                f"[po-parity] Key {_format_key(key)}: msgid_plural differs between "
                f"eng ({en_e.msgid_plural!r}) and ukr ({uk_e.msgid_plural!r})"
            )

        skip_legal = key[0] == "legal"
        # Russian source text checked once against glossary.
        assert en_e.msgid is not None
        check_glossary_text(
            en_e.msgid,
            "ru",
            rules,
            location=f"{PO_FILES['en']}:{en_e.line} msgid",
            errors=errors,
            skip_legal=skip_legal,
        )
        if en_e.msgid_plural is not None:
            check_glossary_text(
                en_e.msgid_plural,
                "ru",
                rules,
                location=f"{PO_FILES['en']}:{en_e.line} msgid_plural",
                errors=errors,
                skip_legal=skip_legal,
            )

        for loc, entry in (("en", en_e), ("uk", uk_e)):
            rel = PO_FILES[loc]
            if entry.msgid_plural is None:
                if entry.msgstr:
                    check_glossary_text(
                        entry.msgstr,
                        loc,
                        rules,
                        location=f"{rel}:{entry.line} msgstr",
                        errors=errors,
                        skip_legal=skip_legal,
                    )
                    src_ph = extract_placeholders(en_e.msgid)
                    dst_ph = extract_placeholders(entry.msgstr)
                    if src_ph != dst_ph:
                        errors.append(
                            f"[placeholders] {rel}:{entry.line} {_format_key(key)}: "
                            f"RU has {dict(src_ph)}, {loc.upper()} has {dict(dst_ph)}"
                        )
            else:
                src_singular_ph = extract_placeholders(en_e.msgid)
                src_plural_ph = extract_placeholders(entry.msgid_plural)
                for idx, val in sorted(entry.msgstr_plural.items()):
                    if not val:
                        continue
                    check_glossary_text(
                        val,
                        loc,
                        rules,
                        location=f"{rel}:{entry.line} msgstr[{idx}]",
                        errors=errors,
                        skip_legal=skip_legal,
                    )
                    dst_ph = extract_placeholders(val)
                    allowed = (
                        (src_singular_ph, src_plural_ph)
                        if idx == 0
                        else (src_plural_ph,)
                    )
                    if dst_ph not in allowed:
                        errors.append(
                            f"[placeholders] {rel}:{entry.line} {_format_key(key)} "
                            f"msgstr[{idx}]: expected {dict(src_plural_ph)}, "
                            f"{loc.upper()} has {dict(dst_ph)}"
                        )


def _ignore_lines_from_comments(tokens: list[Token]) -> set[int]:
    """Compute 1-based line numbers covered by i18n-ignore comments."""
    ignored: set[int] = set()
    in_block = False
    block_start = 0
    max_line = max((t.line for t in tokens), default=0)
    for tok in tokens:
        if tok.kind != "comment":
            continue
        if I18N_IGNORE_RE.search(tok.value):
            ignored.add(tok.line)
        if I18N_IGNORE_START_RE.search(tok.value):
            in_block = True
            block_start = tok.line
        elif I18N_IGNORE_END_RE.search(tok.value) and in_block:
            ignored.update(range(block_start, tok.line + 1))
            in_block = False
    if in_block:
        ignored.update(range(block_start, max_line + 1))
    return ignored


def lex_slint(src: str, rel_path: str, errors: list[str]) -> list[Token]:
    tokens: list[Token] = []
    i = 0
    n = len(src)
    line = 1
    while i < n:
        ch = src[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch in " \t\r":
            i += 1
            continue
        if src[i : i + 2] == "//":
            nl = src.find("\n", i)
            end = n if nl == -1 else nl
            tokens.append(Token("comment", src[i:end], line))
            i = end
            continue
        if src[i : i + 2] == "/*":
            start_line = line
            end = src.find("*/", i + 2)
            if end == -1:
                body = src[i:]
                line += body.count("\n")
                tokens.append(Token("comment", body, start_line))
                break
            body = src[i : end + 2]
            line += body.count("\n")
            tokens.append(Token("comment", body, start_line))
            i = end + 2
            continue
        if ch == '"':
            start_line = line
            j = i + 1
            while j < n and src[j] != '"':
                if src[j] == "\\" and j + 1 < n:
                    if src[j + 1] == "\n":
                        line += 1
                    j += 2
                else:
                    if src[j] == "\n":
                        line += 1
                    j += 1
            raw = src[i : j + 1] if j < n else src[i:]
            i = j + 1 if j < n else n
            try:
                val = _unescape_c_string(raw, context=f"{rel_path}:{start_line}")
            except ValueError as exc:
                errors.append(f"[slint] {exc}")
                val = raw
            tokens.append(Token("str", val, start_line, raw))
            continue
        if src[i : i + 2] == "=>":
            tokens.append(Token("punct", "=>", line))
            i += 2
            continue
        if ch == "@" and i + 1 < n and (src[i + 1].isalpha() or src[i + 1] == "_"):
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] in "_-"):
                j += 1
            tokens.append(Token("ident", src[i:j], line))
            i = j
            continue
        if ch.isalpha() or ch == "_":
            j = i
            while j < n and (src[j].isalnum() or src[j] in "_-"):
                j += 1
            tokens.append(Token("ident", src[i:j], line))
            i = j
            continue
        tokens.append(Token("punct", ch, line))
        i += 1
    return tokens


def scan_slint_file(
    path: Path, rel_path: str, errors: list[str]
) -> tuple[list[TrRef], list[tuple[int, str]]]:
    """Return (tr_refs, unwrapped_cyrillic_literals) for one .slint file."""
    src = path.read_text(encoding="utf-8")
    tokens = lex_slint(src, rel_path, errors)
    ignored_lines = _ignore_lines_from_comments(tokens)
    code = [t for t in tokens if t.kind != "comment"]

    refs: list[TrRef] = []
    consumed_indices: set[int] = set()
    i = 0
    while i < len(code):
        if (
            code[i].kind == "ident"
            and code[i].value == "@tr"
            and i + 1 < len(code)
            and code[i + 1].kind == "punct"
            and code[i + 1].value == "("
        ):
            call_line = code[i].line
            # Locate matching ')'
            depth = 1
            j = i + 2
            while j < len(code) and depth > 0:
                if code[j].kind == "punct" and code[j].value == "(":
                    depth += 1
                elif code[j].kind == "punct" and code[j].value == ")":
                    depth -= 1
                j += 1
            end_idx = j - 1
            inner = code[i + 2 : end_idx]
            for k in range(i, min(end_idx + 1, len(code))):
                consumed_indices.add(k)

            # Parse @tr([ctx =>] "singular" [| "plural" % n] [, args...])
            pos = 0
            msgctxt: str | None = None
            msgid: str | None = None
            msgid_plural: str | None = None
            if (
                pos + 2 < len(inner)
                and inner[pos].kind == "str"
                and inner[pos + 1].kind == "punct"
                and inner[pos + 1].value == "=>"
            ):
                msgctxt = inner[pos].value
                pos += 2
            if pos < len(inner) and inner[pos].kind == "str":
                msgid = inner[pos].value
                pos += 1
                if (
                    pos + 1 < len(inner)
                    and inner[pos].kind == "punct"
                    and inner[pos].value == "|"
                    and inner[pos + 1].kind == "str"
                ):
                    msgid_plural = inner[pos + 1].value
                    pos += 2
            if msgid is None:
                errors.append(
                    f"[slint] {rel_path}:{call_line}: @tr(...) does not start with a string literal"
                )
            else:
                refs.append(
                    TrRef(
                        msgctxt=msgctxt,
                        msgid=msgid,
                        msgid_plural=msgid_plural,
                        rel_path=rel_path,
                        line=call_line,
                    )
                )
            i = end_idx + 1
            continue
        i += 1

    unwrapped: list[tuple[int, str]] = []
    for idx, tok in enumerate(code):
        if idx in consumed_indices or tok.kind != "str":
            continue
        if tok.line in ignored_lines:
            continue
        if rel_path == SLINT_AUTONYM_FILE and tok.value in SLINT_AUTONYMS:
            continue
        if CYRILLIC_RE.search(tok.value):
            unwrapped.append((tok.line, tok.value))

    return refs, unwrapped


def lex_rust(src: str, rel_path: str, errors: list[str]) -> list[Token]:
    tokens: list[Token] = []
    i = 0
    n = len(src)
    line = 1
    while i < n:
        ch = src[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch in " \t\r":
            i += 1
            continue
        if src[i : i + 2] == "//":
            nl = src.find("\n", i)
            end = n if nl == -1 else nl
            tokens.append(Token("comment", src[i:end], line))
            i = end
            continue
        if src[i : i + 2] == "/*":
            start_line = line
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if src[j : j + 2] == "/*":
                    depth += 1
                    j += 2
                elif src[j : j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    if src[j] == "\n":
                        line += 1
                    j += 1
            tokens.append(Token("comment", src[i:j], start_line))
            i = j
            continue
        # Raw strings: r"...", r#"..."#, br"...", cr"..."
        if ch in ("r", "b", "c") and (m := RUST_RAW_STR_RE.match(src, i)):
            # Ensure we are not in the middle of an identifier (already handled since idents consume full words).
            hashes = m.group(1)
            start_line = line
            body_start = m.end()
            closer = '"' + hashes
            end = src.find(closer, body_start)
            if end == -1:
                val = src[body_start:]
                line += val.count("\n")
                i = n
                errors.append(
                    f"[rust] {rel_path}:{start_line}: unterminated raw string"
                )
            else:
                val = src[body_start:end]
                line += val.count("\n")
                i = end + len(closer)
            tokens.append(Token("str", val, start_line, val))
            continue
        # Byte/C/normal string literal: "...", b"...", c"..."
        if ch == '"' or (ch in ("b", "c") and i + 1 < n and src[i + 1] == '"'):
            start_line = line
            quote_start = i + (1 if ch in ("b", "c") else 0)
            j = quote_start + 1
            while j < n and src[j] != '"':
                if src[j] == "\\" and j + 1 < n:
                    if src[j + 1] == "\n":
                        line += 1
                    j += 2
                else:
                    if src[j] == "\n":
                        line += 1
                    j += 1
            raw = src[quote_start : j + 1] if j < n else src[quote_start:]
            i = j + 1 if j < n else n
            try:
                val = _unescape_c_string(raw, context=f"{rel_path}:{start_line}")
            except ValueError as exc:
                errors.append(f"[rust] {exc}")
                val = raw
            tokens.append(Token("str", val, start_line, raw))
            continue
        # Char / byte-char literal vs lifetime
        if (ch == "'" or (ch == "b" and i + 1 < n and src[i + 1] == "'")) and (
            mc := RUST_CHAR_RE.match(src, i)
        ):
            tokens.append(Token("char", mc.group(0), line))
            i = mc.end()
            continue
        if ch.isalpha() or ch == "_":
            j = i
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            tokens.append(Token("ident", src[i:j], line))
            i = j
            continue
        if src[i : i + 2] == "::":
            tokens.append(Token("punct", "::", line))
            i += 2
            continue
        tokens.append(Token("punct", ch, line))
        i += 1
    return tokens


def _cfg_test_indices(code: list[Token]) -> set[int]:
    """Return indices in `code` belonging to #[cfg(test)] or #[cfg(all(test, ...))] items."""
    skip: set[int] = set()
    i = 0
    n = len(code)
    while i < n:
        if (
            code[i].kind == "punct"
            and code[i].value == "#"
            and i + 1 < n
            and code[i + 1].kind == "punct"
            and code[i + 1].value == "["
        ):
            # Capture attribute [...]
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if code[j].kind == "punct" and code[j].value == "[":
                    depth += 1
                elif code[j].kind == "punct" and code[j].value == "]":
                    depth -= 1
                j += 1
            attr = code[i + 2 : j - 1]
            is_cfg_test = False
            if (
                len(attr) >= 4
                and attr[0].kind == "ident"
                and attr[0].value == "cfg"
                and attr[1].value == "("
            ):
                inner_idents = [t.value for t in attr[2:-1] if t.kind == "ident"]
                # Match #[cfg(test)] or #[cfg(all(test, ...))] but not #[cfg(not(test))]
                if "test" in inner_idents and "not" not in inner_idents:
                    is_cfg_test = True

            if is_cfg_test:
                start = i
                k = j
                # Skip any stacked attributes #[...]
                while (
                    k + 1 < n
                    and code[k].kind == "punct"
                    and code[k].value == "#"
                    and code[k + 1].value == "["
                ):
                    ad = 1
                    k += 2
                    while k < n and ad > 0:
                        if code[k].value == "[":
                            ad += 1
                        elif code[k].value == "]":
                            ad -= 1
                        k += 1
                # Advance to item body '{ ... }' or terminator ';'
                while k < n and not (
                    code[k].kind == "punct" and code[k].value in ("{", ";")
                ):
                    k += 1
                if k < n:
                    if code[k].value == ";":
                        end = k
                    else:
                        bd = 1
                        k += 1
                        while k < n and bd > 0:
                            if code[k].kind == "punct" and code[k].value == "{":
                                bd += 1
                            elif code[k].kind == "punct" and code[k].value == "}":
                                bd -= 1
                            k += 1
                        end = k - 1
                    skip.update(range(start, min(end + 1, n)))
                    i = end + 1
                    continue
        i += 1
    return skip


def _split_delimited_args(
    code: list[Token], open_idx: int
) -> tuple[int, list[list[int]]]:
    """Given index of '('/'['/ '{', return (close_idx, list of token-index lists per top-level arg)."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    closers = set(pairs.values())
    depth = 1
    p = open_idx + 1
    args: list[list[int]] = []
    cur_arg: list[int] = []
    while p < len(code) and depth > 0:
        tok = code[p]
        if tok.kind == "punct" and tok.value in pairs:
            depth += 1
            cur_arg.append(p)
        elif tok.kind == "punct" and tok.value in closers:
            depth -= 1
            if depth == 0:
                if cur_arg:
                    args.append(cur_arg)
                return p, args
            cur_arg.append(p)
        elif tok.kind == "punct" and tok.value == "," and depth == 1:
            args.append(cur_arg)
            cur_arg = []
        else:
            cur_arg.append(p)
        p += 1
    if cur_arg:
        args.append(cur_arg)
    return min(p, len(code) - 1), args


def _arm_format_string(code: list[Token], arm_indices: list[int]) -> str | None:
    """If an arm is a single string literal or format!(\"...\", ...), return that format string."""
    if len(arm_indices) == 1 and code[arm_indices[0]].kind == "str":
        return code[arm_indices[0]].value
    if (
        len(arm_indices) >= 4
        and code[arm_indices[0]].kind == "ident"
        and code[arm_indices[0]].value == "format"
        and code[arm_indices[1]].kind == "punct"
        and code[arm_indices[1]].value == "!"
        and code[arm_indices[2]].kind == "punct"
        and code[arm_indices[2]].value in ("(", "[", "{")
        and code[arm_indices[3]].kind == "str"
    ):
        return code[arm_indices[3]].value
    return None


def _find_tr_locale_tables(
    code: list[Token], skip: set[int]
) -> list[tuple[int, int, int]]:
    """Find [ru, uk, en] string-literal triples inside const declarations typed with `[&str; 3]`."""
    triples: list[tuple[int, int, int]] = []
    n = len(code)
    i = 0
    while i < n:
        if i in skip:
            i += 1
            continue
        if code[i].kind == "ident" and code[i].value == "const":
            # Scan type annotation between ':' and '='
            colon = i + 1
            while colon < n and not (
                code[colon].kind == "punct" and code[colon].value in (":", ";", "=")
            ):
                colon += 1
            if colon >= n or code[colon].value != ":":
                i += 1
                continue
            eq = colon + 1
            tdepth = 0
            while eq < n:
                if code[eq].kind == "punct" and code[eq].value in ("(", "[", "{"):
                    tdepth += 1
                elif code[eq].kind == "punct" and code[eq].value in (")", "]", "}"):
                    tdepth = max(0, tdepth - 1)
                elif (
                    tdepth == 0
                    and code[eq].kind == "punct"
                    and code[eq].value in ("=", ";")
                ):
                    break
                eq += 1
            if eq >= n or code[eq].value != "=":
                i += 1
                continue
            type_vals = [code[k].value for k in range(colon + 1, eq)]
            # Look for `[ & str ; 3 ]` in the const type annotation
            has_locale_array = False
            for k in range(len(type_vals) - 5):
                if type_vals[k : k + 6] == ["[", "&", "str", ";", "3", "]"]:
                    has_locale_array = True
                    break
                if (
                    k + 7 <= len(type_vals)
                    and type_vals[k : k + 2] == ["[", "&"]
                    and type_vals[k + 2] == "'"
                    and type_vals[k + 4 : k + 8] == ["str", ";", "3", "]"]
                ):
                    has_locale_array = True
                    break
            if has_locale_array:
                # Find the end ';' of the const initializer at bracket depth 0
                depth = 0
                k = eq + 1
                while k < n:
                    if code[k].kind == "punct" and code[k].value in ("(", "[", "{"):
                        depth += 1
                    elif code[k].kind == "punct" and code[k].value in (")", "]", "}"):
                        depth = max(0, depth - 1)
                    elif (
                        code[k].kind == "punct" and code[k].value == ";" and depth == 0
                    ):
                        break
                    k += 1
                init_end = k
                # Extract every 3-string literal array `[ "ru", "uk", "en" ]` inside initializer
                p = eq + 1
                while p < init_end:
                    if code[p].kind == "punct" and code[p].value == "[":
                        close_idx, args = _split_delimited_args(code, p)
                        non_empty = [a for a in args if a]
                        if len(non_empty) == 3 and all(
                            len(a) == 1 and code[a[0]].kind == "str" for a in non_empty
                        ):
                            triples.append(
                                (non_empty[0][0], non_empty[1][0], non_empty[2][0])
                            )
                            p = close_idx + 1
                            continue
                    p += 1
                i = init_end + 1
                continue
        i += 1
    return triples


def scan_rust_file(
    path: Path,
    rel_path: str,
    rules: list[GlossaryRule],
    errors: list[str],
) -> list[TrRef]:
    """Validate one production Rust file and return any gettext tr(...)/trn(...) refs."""
    src = path.read_text(encoding="utf-8")
    tokens = lex_rust(src, rel_path, errors)
    ignored_lines = _ignore_lines_from_comments(tokens)
    code = [t for t in tokens if t.kind != "comment"]
    skip = _cfg_test_indices(code)

    gettext_refs: list[TrRef] = []
    handled_str_indices: set[int] = set()

    # 1. Validate [&str; 3] const localization tables (e.g. errors.rs).
    for ru_i, uk_i, en_i in _find_tr_locale_tables(code, skip):
        handled_str_indices.update((ru_i, uk_i, en_i))
        tri = (("ru", code[ru_i]), ("uk", code[uk_i]), ("en", code[en_i]))
        for loc, tok in tri:
            if tok.line not in ignored_lines:
                check_glossary_text(
                    tok.value,
                    loc,
                    rules,
                    location=f"{rel_path}:{tok.line}",
                    errors=errors,
                )
        phs = [extract_placeholders(tok.value) for _, tok in tri]
        if not (phs[0] == phs[1] == phs[2]):
            errors.append(
                f"[placeholders] {rel_path}:{code[ru_i].line}: localized [&str; 3] "
                f"placeholders differ: RU={dict(phs[0])}, UK={dict(phs[1])}, EN={dict(phs[2])}"
            )

    # 2. Scan macro calls (tr!, log macros) and gettext function calls (tr(...), trn(...)).
    i = 0
    n = len(code)
    while i < n:
        if i in skip:
            i += 1
            continue
        tok = code[i]

        # Macro invocation: ident ! ( ... ) / [ ... ] / { ... }
        if (
            tok.kind == "ident"
            and i + 2 < n
            and code[i + 1].kind == "punct"
            and code[i + 1].value == "!"
            and code[i + 2].kind == "punct"
            and code[i + 2].value in ("(", "[", "{")
        ):
            macro_name = tok.value
            close_idx, args = _split_delimited_args(code, i + 2)
            if macro_name == "tr":
                for k in range(i, close_idx + 1):
                    handled_str_indices.add(k)
                non_empty = [a for a in args if a]
                if len(non_empty) != 3:
                    errors.append(
                        f"[rust-tr] {rel_path}:{tok.line}: tr! expects 3 arguments "
                        f"(ru, uk, en), found {len(non_empty)}"
                    )
                else:
                    for loc, arm in zip(("ru", "uk", "en"), non_empty):
                        for ti in arm:
                            if (
                                code[ti].kind == "str"
                                and code[ti].line not in ignored_lines
                            ):
                                check_glossary_text(
                                    code[ti].value,
                                    loc,
                                    rules,
                                    location=f"{rel_path}:{code[ti].line} tr!({loc})",
                                    errors=errors,
                                )
                    arm_strs = [_arm_format_string(code, arm) for arm in non_empty]
                    if all(s is not None for s in arm_strs):
                        ru_s, uk_s, en_s = (
                            arm_strs[0],
                            arm_strs[1],
                            arm_strs[2],
                        )
                        assert (
                            ru_s is not None and uk_s is not None and en_s is not None
                        )
                        if ru_s and (not uk_s or not en_s):
                            errors.append(
                                f"[rust-tr] {rel_path}:{tok.line}: empty translation arm in tr!"
                            )
                        ru_ph = extract_placeholders(ru_s)
                        uk_ph = extract_placeholders(uk_s)
                        en_ph = extract_placeholders(en_s)
                        if not (ru_ph == uk_ph == en_ph):
                            errors.append(
                                f"[placeholders] {rel_path}:{tok.line}: tr! placeholder "
                                f"mismatch RU={dict(ru_ph)}, UK={dict(uk_ph)}, EN={dict(en_ph)}"
                            )
                i = close_idx + 1
                continue

            if macro_name in LOG_MACROS:
                for k in range(i, close_idx + 1):
                    handled_str_indices.add(k)
                i = close_idx + 1
                continue

        # Gettext-style function calls: tr("...") or trn("...", "...") (not method calls `.tr(`)
        if (
            tok.kind == "ident"
            and tok.value in ("tr", "trn")
            and i + 1 < n
            and code[i + 1].kind == "punct"
            and code[i + 1].value == "("
            and not (i > 0 and code[i - 1].kind == "punct" and code[i - 1].value == ".")
            and not (
                i > 0 and code[i - 1].kind == "ident" and code[i - 1].value == "fn"
            )
        ):
            close_idx, args = _split_delimited_args(code, i + 1)
            non_empty = [a for a in args if a]
            if (
                tok.value == "tr"
                and len(non_empty) >= 1
                and len(non_empty[0]) == 1
                and code[non_empty[0][0]].kind == "str"
            ):
                handled_str_indices.add(non_empty[0][0])
                gettext_refs.append(
                    TrRef(
                        msgctxt=None,
                        msgid=code[non_empty[0][0]].value,
                        msgid_plural=None,
                        rel_path=rel_path,
                        line=tok.line,
                    )
                )
            elif (
                tok.value == "trn"
                and len(non_empty) >= 2
                and len(non_empty[0]) == 1
                and code[non_empty[0][0]].kind == "str"
                and len(non_empty[1]) == 1
                and code[non_empty[1][0]].kind == "str"
            ):
                handled_str_indices.add(non_empty[0][0])
                handled_str_indices.add(non_empty[1][0])
                gettext_refs.append(
                    TrRef(
                        msgctxt=None,
                        msgid=code[non_empty[0][0]].value,
                        msgid_plural=code[non_empty[1][0]].value,
                        rel_path=rel_path,
                        line=tok.line,
                    )
                )

        i += 1

    # 3. Whole-tree unwrapped Cyrillic guard on remaining production string literals.
    for idx, tok in enumerate(code):
        if idx in skip or idx in handled_str_indices or tok.kind != "str":
            continue
        if tok.line in ignored_lines:
            continue
        if CYRILLIC_RE.search(tok.value):
            errors.append(
                f"[rust-unwrapped] {rel_path}:{tok.line}: unwrapped Cyrillic literal "
                f"{_short(tok.value)} (wrap in tr!(ru, uk, en) or mark `// i18n-ignore: <reason>`)"
            )

    return gettext_refs


def validate_repo(root: Path) -> list[str]:
    errors: list[str] = []
    rules = load_glossary(root, errors)

    # 1. Parse and validate PO catalogs.
    catalogs: dict[str, PoCatalog] = {}
    for loc, rel in PO_FILES.items():
        cat = parse_po(root / rel, rel, errors)
        if cat is not None:
            catalogs[loc] = cat
    validate_po_catalogs(catalogs, rules, errors)

    # 2. Scan Slint UI files.
    all_refs: list[TrRef] = []
    slint_dir = root / SLINT_DIR
    if not slint_dir.is_dir():
        errors.append(f"[slint] Missing Slint UI directory {SLINT_DIR}")
    else:
        for slint_file in sorted(slint_dir.glob("*.slint")):
            rel = slint_file.relative_to(root).as_posix()
            refs, unwrapped = scan_slint_file(slint_file, rel, errors)
            all_refs.extend(refs)
            for ln, text in unwrapped:
                errors.append(
                    f"[slint-unwrapped] {rel}:{ln}: unwrapped Cyrillic literal "
                    f"{_short(text)} (wrap in @tr(...) or mark `// i18n-ignore: <reason>`)"
                )

    # 3. Scan Rust production files.
    rust_files: set[Path] = set()
    for pattern in RUST_SOURCE_GLOBS:
        rust_files.update(root.glob(pattern))
    for rs_file in sorted(rust_files):
        if not rs_file.is_file() or rs_file.name in EXCLUDED_RUST_FILES:
            continue
        rel = rs_file.relative_to(root).as_posix()
        refs = scan_rust_file(rs_file, rel, rules, errors)
        all_refs.extend(refs)

    # 4. Cross-check extracted @tr / tr / trn references against both PO catalogs.
    if catalogs:
        referenced_keys = {ref.key for ref in all_refs}
        for ref in all_refs:
            for loc, cat in sorted(catalogs.items()):
                entry = cat.entries.get(ref.key)
                if entry is None:
                    errors.append(
                        f"[po-missing] {ref.rel_path}:{ref.line}: key "
                        f"{_format_key(ref.key)} missing in {PO_FILES[loc]}"
                    )
                elif ref.msgid_plural != entry.msgid_plural:
                    errors.append(
                        f"[po-plural] {ref.rel_path}:{ref.line}: key "
                        f"{_format_key(ref.key)} has msgid_plural={ref.msgid_plural!r} "
                        f"but {PO_FILES[loc]}:{entry.line} has {entry.msgid_plural!r}"
                    )

        for loc, cat in sorted(catalogs.items()):
            for key, entry in sorted(
                cat.entries.items(), key=lambda kv: (kv[1].line, kv[0][1])
            ):
                if key not in referenced_keys:
                    errors.append(
                        f"[po-unused] {PO_FILES[loc]}:{entry.line}: unused/stale key "
                        f"{_format_key(key)}"
                    )

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="Repository root (defaults to parent of scripts/)",
    )
    args = parser.parse_args(argv)
    root = args.root.resolve()
    errors = validate_repo(root)
    if errors:
        print(f"i18n check failed with {len(errors)} violation(s):", file=sys.stderr)
        for err in errors:
            print(f"  {err}", file=sys.stderr)
        return 1
    print("i18n check passed (PO catalogs, glossary, Slint @tr, and Rust tr!).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

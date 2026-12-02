#!/usr/bin/env python3
"""Render what a change does to the test coverage, as markdown.

Usage: coverage_compare.py [--root DIR] [--diff DIFF] BASE_LCOV HEAD_LCOV [BASE_LABEL HEAD_LABEL]

Both files are lcov reports written by `cargo llvm-cov report --lcov`.
BASE_LCOV may be missing (nothing to compare against): the head's numbers
are then listed on their own.

DIR is where the sources were when the reports were made: file names are
shown relative to it.

DIFF is the output of `git diff -U0 BASE HEAD`. With it, the lines the
change adds that no test runs are listed. Only lines that hold code count:
a line the compiler made nothing of (a comment, a declaration) is in neither
report.
"""

import os
import re
import sys


def load(path, root):
    """{file: {"lines": {line: hits}, "fn": (hit, found)}}, or None if there is no report."""
    if not path or not os.path.exists(path) or os.path.getsize(path) == 0:
        return None
    files = {}
    cur = None
    with open(path) as f:
        for raw in f:
            key, _, val = raw.strip().partition(":")
            if key == "SF":
                name = val
                if root and name.startswith(root.rstrip("/") + "/"):
                    name = name[len(root.rstrip("/")) + 1 :]
                cur = files.setdefault(name, {"lines": {}, "fn": [0, 0]})
            elif cur is None:
                continue
            elif key == "DA":
                line, hits = val.split(",")[:2]
                cur["lines"][int(line)] = cur["lines"].get(int(line), 0) + int(hits)
            elif key == "FNF":
                cur["fn"][1] = int(val)
            elif key == "FNH":
                cur["fn"][0] = int(val)
    return files


def lines_of(entry):
    """(hit, found) for the lines of one file."""
    return (sum(1 for h in entry["lines"].values() if h > 0), len(entry["lines"]))


def total(files, what):
    hit = found = 0
    for entry in files.values():
        h, f = what(entry)
        hit += h
        found += f
    return (hit, found)


def pct(pair):
    hit, found = pair
    return 100.0 * hit / found if found else 100.0


def cell(base, head):
    """One table cell: the head's number, and what it was if that differs."""
    if head is None:
        return f"removed (was {pct(base):.2f}%)"
    text = f"{pct(head):.2f}% ({head[0]}/{head[1]})"
    if base is None or base == head:
        return text
    delta = pct(head) - pct(base)
    if abs(delta) < 0.005:
        return f"{text}, was {base[0]}/{base[1]}"
    return f"{text}, **{delta:+.2f}** from {pct(base):.2f}%"


def added_lines(path):
    """{file: [line, ...]} for the lines a `git diff -U0` adds."""
    added = {}
    name = None
    with open(path) as f:
        for raw in f:
            if raw.startswith("+++ "):
                target = raw[4:].strip()
                name = target[2:] if target.startswith("b/") else None
            elif raw.startswith("@@") and name is not None:
                m = re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", raw)
                if m:
                    start = int(m.group(1))
                    count = int(m.group(2)) if m.group(2) is not None else 1
                    added.setdefault(name, []).extend(range(start, start + count))
    return added


def ranges(lines):
    """[1, 2, 3, 7] -> "1-3, 7"."""
    out = []
    start = prev = None
    for n in sorted(lines):
        if prev is not None and n == prev + 1:
            prev = n
            continue
        if start is not None:
            out.append(str(start) if start == prev else f"{start}-{prev}")
        start = prev = n
    if start is not None:
        out.append(str(start) if start == prev else f"{start}-{prev}")
    return ", ".join(out)


def main(argv):
    root = diff = None
    args = []
    it = iter(argv[1:])
    for a in it:
        if a in ("--root", "--diff"):
            val = next(it, None)
            if val is None:
                sys.exit(__doc__)
            if a == "--root":
                root = val
            else:
                diff = val
        else:
            args.append(a)
    if len(args) not in (2, 4):
        sys.exit(__doc__)
    base = load(args[0], root)
    head = load(args[1], root)
    base_label, head_label = (args[2], args[3]) if len(args) == 4 else ("base", "head")
    if head is None:
        sys.exit(f"no coverage report at {args[1]}")

    out = []
    if base is None:
        out.append(f"Coverage of {head_label}. There is no report for the base to compare it against.")
    else:
        out.append(f"Coverage of {head_label}, and how it differs from {base_label}.")
    out.append("")
    out.append("| File | Lines | Functions |")
    out.append("|---|---|---|")
    for name in sorted(set(head) | set(base or {})):
        b = (base or {}).get(name)
        h = head.get(name)
        out.append(
            f"| `{name}` "
            f"| {cell(b and lines_of(b), h and lines_of(h))} "
            f"| {cell(b and tuple(b['fn']), h and tuple(h['fn']))} |"
        )
    fn = lambda entry: tuple(entry["fn"])
    out.append(
        "| **Total** "
        f"| {cell(base and total(base, lines_of), total(head, lines_of))} "
        f"| {cell(base and total(base, fn), total(head, fn))} |"
    )

    if diff is not None:
        out.append("")
        missed = {}
        counted = 0
        for name, lines in added_lines(diff).items():
            known = head.get(name)
            if known is None:
                continue
            code = [n for n in lines if n in known["lines"]]
            counted += len(code)
            not_run = [n for n in code if known["lines"][n] == 0]
            if not_run:
                missed[name] = not_run
        if counted == 0:
            out.append("This change adds no lines of code to the files measured.")
        elif not missed:
            out.append(f"All {counted} lines of code this change adds are run by a test.")
        else:
            n = sum(len(v) for v in missed.values())
            out.append(f"{n} of the {counted} lines of code this change adds are not run by any test:")
            out.append("")
            for name in sorted(missed):
                out.append(f"- `{name}`: {ranges(missed[name])}")
    print("\n".join(out))


if __name__ == "__main__":
    main(sys.argv)

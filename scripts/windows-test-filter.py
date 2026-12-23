#!/usr/bin/env python3
"""Run one Windows test binary and enforce a minimum pass count per filter."""

import re
import subprocess
import sys


def check_counts(output: str, minimums: dict[str, int]) -> None:
    passed = re.findall(r"^test (\S+) \.\.\. ok$", output, re.MULTILINE)
    for pattern, minimum in minimums.items():
        actual = sum(pattern in name for name in passed)
        if minimum < 1 or actual < minimum:
            raise ValueError(f"{pattern}: expected at least {minimum} passing tests, got {actual}")


def main(args: list[str]) -> int:
    split = args.index("--")
    filters = {}
    for spec in args[split + 1:]:
        name, count = spec.rsplit("=", 1)
        if not name or name in filters:
            raise ValueError("missing or duplicate test filter")
        filters[name] = int(count)
    if not filters:
        raise ValueError("missing required test counts")
    result = subprocess.run(
        ["cargo", "test", "--locked", *args[:split], "--", "--test-threads=1",
         "--format", "pretty", "--color", "never", *filters],
        stdout=subprocess.PIPE, text=True, encoding="utf-8", errors="replace",
    )
    sys.stdout.write(result.stdout)
    if result.returncode:
        return result.returncode
    check_counts(result.stdout, filters)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""Run discovered unittest cases in isolated interpreters, retaining load_tests selection."""
import argparse
import concurrent.futures
import os
from pathlib import Path
import subprocess
import sys
import unittest


def cases(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from cases(item)
        else:
            yield item


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-s", "--start-directory", required=True, type=Path)
    parser.add_argument("-p", "--pattern", required=True)
    parser.add_argument("-j", "--jobs", type=int, default=min(8, os.cpu_count() or 1))
    args = parser.parse_args()
    loader = unittest.TestLoader()
    suite = loader.discover(str(args.start_directory), pattern=args.pattern)
    if loader.errors:
        raise SystemExit("\n".join(loader.errors))
    names = [test.id() for test in cases(suite)]
    if not names or args.jobs < 1:
        parser.error("expected a nonempty suite and a positive worker count")
    workers = min(len(names), args.jobs)
    env = os.environ.copy()
    env["PYTHONPATH"] = os.pathsep.join(filter(None, (str(args.start_directory.resolve()), env.get("PYTHONPATH"))))

    def run(index):
        group = names[index::workers]
        return subprocess.run([sys.executable, "-m", "unittest", "-q", *group],
                              env=env, capture_output=True, text=True)

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(run, range(workers)))
    for result in results:
        if result.returncode:
            print(result.stdout + result.stderr, file=sys.stderr)
    failed = sum(bool(result.returncode) for result in results)
    print(f"{len(names)} cases, {failed}/{workers} workers failed")
    return int(bool(failed))


if __name__ == "__main__":
    sys.exit(main())

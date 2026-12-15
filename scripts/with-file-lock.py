#!/usr/bin/env python3
"""Run a command while holding an exclusive OS lock on a file.

Usage: with-file-lock.py LOCKFILE -- COMMAND [ARGS...]

The operating system releases the lock when the last process holding it exits,
however it exits, so a killed holder never leaves a lock behind to reclaim. On
POSIX the command inherits the locked descriptor and keeps the lock even if this
wrapper dies first. On Windows the lock is this wrapper's alone: killing the
wrapper, but not its command, releases it early. Exit status is the command's.
"""

from __future__ import annotations

import errno
import os
import subprocess
import sys


def lock(fd: int) -> None:
    if os.name == "nt":
        import msvcrt

        while True:
            try:
                msvcrt.locking(fd, msvcrt.LK_LOCK, 1)
                return
            except OSError as err:
                # LK_LOCK gives up after ten one-second retries; keep waiting
                # on contention, fail on anything else.
                if err.errno not in (errno.EDEADLOCK, errno.EACCES):
                    raise
    else:
        import fcntl

        fcntl.flock(fd, fcntl.LOCK_EX)


def main(argv: list[str]) -> int:
    if len(argv) < 3 or argv[1] != "--":
        print("usage: with-file-lock.py LOCKFILE -- COMMAND [ARGS...]", file=sys.stderr)
        return 2
    fd = os.open(argv[0], os.O_RDWR | os.O_CREAT, 0o600)
    lock(fd)
    inherit = () if os.name == "nt" else (fd,)
    code = subprocess.run(argv[2:], pass_fds=inherit).returncode
    # A command killed by signal N reports -N; exit the way a shell would.
    return 128 - code if code < 0 else code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

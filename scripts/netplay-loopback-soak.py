#!/usr/bin/env python3
"""Two real fn64 processes playing one ROM in lockstep through fn64-net-bridge.

    cargo build --release -p fn64-shell -p fn64-net
    scripts/netplay-loopback-soak.py --rom <path> --fields 36000

Each runner opens its normal window, muted, in its own empty profile and plays a
fixed input script on its own port. Passes only if both runners complete every
field, the bridge compared every committed poll, and no digest differed. The
report identifies the ROM by SHA-256 prefix and never prints its path.
"""

import argparse
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def free_ports(count: int) -> list[int]:
    held = [socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(count)]
    for sock in held:
        sock.bind(("127.0.0.1", 0))
    ports = [sock.getsockname()[1] for sock in held]
    for sock in held:
        sock.close()
    return ports


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--rom", type=Path, required=True)
    parser.add_argument("--guest-rom", type=Path, help="give the guest another ROM (expects a refusal)")
    parser.add_argument("--fields", type=int, default=36_000)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--log-dir", type=Path, help="keep logs here (they name the ROM)")
    parser.add_argument("runner_args", nargs="*", help="after --, passed to both runners")
    args = parser.parse_args()

    scratch = tempfile.TemporaryDirectory(prefix="fn64-netplay-soak-")
    logs = args.log_dir or Path(scratch.name)
    logs.mkdir(parents=True, exist_ok=True)
    session = secrets.token_hex(16)
    addresses = [f"127.0.0.1:{port}" for port in free_ports(4)]
    host_listen, host_runner, guest_listen, guest_runner = addresses

    children: dict[str, subprocess.Popen] = {}

    def start(name: str, command: list) -> None:
        with open(logs / f"{name}.log", "wb") as log:
            children[name] = subprocess.Popen(
                [str(part) for part in command], stdout=log, stderr=subprocess.STDOUT
            )

    def runner(role: str, bind: str, peer: str, rom: Path) -> None:
        start(role, [
            args.bin_dir / "fn64", "--rom", rom, "--no-audio",
            "--profile-dir", Path(scratch.name) / role,
            "--netplay-role", role, "--netplay-bind", bind, "--netplay-peer", peer,
            "--netplay-session", session, "--netplay-soak-fields", args.fields,
            "--netplay-handshake-timeout-ms", 60_000, *args.runner_args,
        ])

    began = time.monotonic()
    # 25 fields/s is under half speed; slower than that is a failure to report.
    deadline = began + 120 + args.fields / 25
    try:
        start("bridge", [
            args.bin_dir / "fn64-net-bridge", "--session", session,
            "--host-listen", host_listen, "--host-runner", host_runner,
            "--guest-listen", guest_listen, "--guest-runner", guest_runner,
        ])
        runner("host", host_runner, host_listen, args.rom)
        runner("guest", guest_runner, guest_listen, args.guest_rom or args.rom)
        while any(child.poll() is None for child in children.values()):
            if time.monotonic() > deadline:
                print("FAIL: timed out")
                break
            time.sleep(0.2)
    finally:
        for child in children.values():
            if child.poll() is None:
                child.kill()
                child.wait()

    text = {name: (logs / f"{name}.log").read_text(errors="replace") for name in children}
    for name, child in children.items():
        print(f"{name}: exit={child.returncode}")
        for line in text[name].splitlines():
            if line.startswith(("[fn64-net]", "[fn64-netplay]")) or "panicked" in line:
                print(f"  {line}")
    engine = {re.search(r"\] engine: (\w+)", text[role]) and
              re.search(r"\] engine: (\w+)", text[role])[1] for role in ("host", "guest")}
    print(f"engine={engine} wall_seconds={time.monotonic() - began:.1f}")

    committed = [re.search(r"committed=(\d+) matched=(\d+) last_digest=(\w+)", text[role])
                 for role in ("host", "guest")]
    fields = [re.search(r"fields=(\d+)", text[role]) for role in ("host", "guest")]
    bridge = re.search(r"digests_compared=(\d+) digest_mismatches=(\d+)", text["bridge"])
    passed = (
        all(child.returncode == 0 for child in children.values())
        and all(committed) and all(fields) and bridge is not None
        and committed[0].groups() == committed[1].groups()
        and committed[0][1] == committed[0][2] == bridge[1]
        and int(bridge[1]) > 0 and int(bridge[2]) == 0
        and all(int(field[1]) == args.fields for field in fields)
    )
    print("PASS" if passed else "FAIL")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())

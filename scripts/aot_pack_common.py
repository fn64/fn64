#!/usr/bin/env python3
"""Shared deterministic .tar.zst packaging, safety verification, and target metadata.

Used by scripts/package-aot-layer1.py and scripts/package-aot-layer2.py to produce
and verify deterministic, symlink-free, traversal-free Native AOT packs matching
crates/fn64-shell/src/aot_manager/{engine_manifest,setup_plan}.rs.
"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import tomllib
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parent.parent
REVISION_RE = re.compile(r"^[0-9a-f]{7,40}$")
EXACT_SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
DEFAULT_ZSTD_LEVEL = 3
DEFAULT_PACK_BASE_URL = "https://fn64.app/aot"
PACK_DOWNLOAD_ALLOWED_HOSTS = ("fn64.app",)
MAX_PACK_URL_LEN = 8192
PACK_URL_PATH_RE = re.compile(r"^[A-Za-z0-9._/-]+$")


@dataclass(frozen=True)
class PackTarget:
    pack_id: str
    abi_lane: str
    target_triple: str
    os_name: str
    arch: str
    exe_suffix: str
    bundles_linker: bool


PACK_TARGETS: dict[str, PackTarget] = {
    "windows-msvc": PackTarget(
        pack_id="windows-msvc",
        abi_lane="windows-msvc",
        target_triple="x86_64-pc-windows-msvc",
        os_name="windows",
        arch="x86_64",
        exe_suffix=".exe",
        bundles_linker=False,
    ),
    "windows-gnullvm": PackTarget(
        pack_id="windows-gnullvm",
        abi_lane="windows-gnullvm",
        target_triple="x86_64-pc-windows-gnullvm",
        os_name="windows",
        arch="x86_64",
        exe_suffix=".exe",
        bundles_linker=True,
    ),
    "macos-arm64": PackTarget(
        pack_id="macos-arm64",
        abi_lane="aarch64-apple-darwin",
        target_triple="aarch64-apple-darwin",
        os_name="macos",
        arch="aarch64",
        exe_suffix="",
        bundles_linker=False,
    ),
    "linux-x64": PackTarget(
        pack_id="linux-x64",
        abi_lane="x86_64-unknown-linux-gnu",
        target_triple="x86_64-unknown-linux-gnu",
        os_name="linux",
        arch="x86_64",
        exe_suffix="",
        bundles_linker=False,
    ),
}


@dataclass(frozen=True)
class VerifiedArchive:
    archive_path: Path
    sha256: str
    size_bytes: int
    uncompressed_bytes: int
    file_count: int
    rel_files: tuple[str, ...]
    rel_dirs: tuple[str, ...]
    captured: dict[str, bytes]


def load_sibling_script(name: str):
    path = Path(__file__).with_name(name + ".py")
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load sibling script {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def get_target(pack_id: str) -> PackTarget:
    target = PACK_TARGETS.get(pack_id)
    if target is None:
        valid = ", ".join(sorted(PACK_TARGETS))
        raise ValueError(f"unknown pack_id {pack_id!r} (expected one of: {valid})")
    return target


def read_pinned_rustc_version(repo_root: Path = ROOT) -> str:
    toolchain_toml = repo_root / "rust-toolchain.toml"
    doc = tomllib.loads(toolchain_toml.read_text(encoding="utf-8"))
    channel = doc.get("toolchain", {}).get("channel", "")
    if not isinstance(channel, str) or not EXACT_SEMVER_RE.fullmatch(channel):
        raise ValueError(
            f"rust-toolchain.toml channel {channel!r} is not an exact X.Y.Z release"
        )
    return channel


def validate_revision(revision: str) -> str:
    if not isinstance(revision, str) or not REVISION_RE.fullmatch(revision):
        raise ValueError(
            f"invalid revision {revision!r}: expected 7..40 lowercase hex characters"
        )
    return revision


def _validate_pack_https_url_parts(raw: str, *, field: str) -> tuple[str, str]:
    """Validate an HTTPS-only, port-443, pinned-host zero-redirect pack URL.

    Mirrors `crates/fn64-shell/src/aot_manager/installer.rs`'s
    `production_pack_download_policy()` (`fn64.app`, HTTPS port 443, no
    redirects, no query/fragment/userinfo/traversal).
    """
    if not isinstance(raw, str) or not raw:
        raise ValueError(f"{field} must be a non-empty HTTPS URL")
    if len(raw) > MAX_PACK_URL_LEN:
        raise ValueError(f"{field} exceeds {MAX_PACK_URL_LEN} bytes")
    if any(not (0x21 <= ord(ch) <= 0x7E) for ch in raw):
        raise ValueError(f"{field} contains whitespace or non-ASCII characters: {raw!r}")
    if "#" in raw or "\\" in raw or "?" in raw or "%" in raw:
        raise ValueError(
            f"{field} must not contain query, fragment, backslash, or percent-encoding: {raw!r}"
        )

    parsed = urlsplit(raw)
    if parsed.scheme != "https":
        raise ValueError(f"{field} must use https:// (got {raw!r})")
    if "@" in parsed.netloc or parsed.username is not None or parsed.password is not None:
        raise ValueError(f"{field} must not contain userinfo: {raw!r}")
    if parsed.query or parsed.fragment:
        raise ValueError(f"{field} must not contain query or fragment: {raw!r}")

    try:
        port = parsed.port
    except ValueError:
        raise ValueError(f"{field} has invalid port: {raw!r}") from None
    if port is not None and port != 443:
        raise ValueError(f"{field} requires standard HTTPS port 443 (got port {port}): {raw!r}")
    if parsed.netloc.endswith(":"):
        raise ValueError(f"{field} has empty port specifier: {raw!r}")

    host = (parsed.hostname or "").rstrip(".").lower()
    if host not in PACK_DOWNLOAD_ALLOWED_HOSTS:
        allowed = ", ".join(PACK_DOWNLOAD_ALLOWED_HOSTS)
        raise ValueError(
            f"{field} host {host!r} is disallowed (must be a direct zero-redirect host in [{allowed}]): {raw!r}"
        )

    path = parsed.path
    if not path.startswith("/"):
        raise ValueError(f"{field} must include an /aot path: {raw!r}")
    return host, path


def _validate_pack_path_segments(path: str, *, field: str, raw: str) -> list[str]:
    """Enforce strict `[A-Za-z0-9._/-]` path charset with zero percent-encoding, backslashes, or traversal."""
    if "%" in path or "\\" in path or not PACK_URL_PATH_RE.fullmatch(path):
        raise ValueError(
            f"{field} path {path!r} must use only [A-Za-z0-9._/-] with zero percent-encoding or backslashes: {raw!r}"
        )
    raw_segments = path.lstrip("/").split("/")
    for seg in raw_segments:
        if seg in ("", ".", ".."):
            raise ValueError(f"{field} path contains disallowed segment: {raw!r}")
    # Defense in depth: verify decoded path has no backslashes or traversal segments either.
    decoded = unquote(path)
    if "\\" in decoded:
        raise ValueError(f"{field} decoded path contains backslash: {raw!r}")
    for seg in decoded.lstrip("/").split("/"):
        if seg in ("", ".", ".."):
            raise ValueError(f"{field} decoded path contains disallowed segment: {raw!r}")
    return raw_segments


def validate_pack_base_url(base_url: str) -> str:
    """Validate and normalize `--base-url` to direct zero-redirect `https://fn64.app/aot[/...]`."""
    host, path = _validate_pack_https_url_parts(base_url, field="base_url")
    norm_path = path.rstrip("/")
    if norm_path != "/aot" and not norm_path.startswith("/aot/"):
        raise ValueError(
            f"base_url path {path!r} must be '/aot' or beneath '/aot/' "
            f"(expected {DEFAULT_PACK_BASE_URL!r}): {base_url!r}"
        )
    _validate_pack_path_segments(norm_path, field="base_url", raw=base_url)
    return f"https://{host}{norm_path}"


def validate_pack_download_url(url: str, *, expected_filename: str | None = None) -> str:
    """Validate an artifact `url` matches `#1415`'s pinned `https://fn64.app/aot/...` contract."""
    host, path = _validate_pack_https_url_parts(url, field="artifact url")
    if not path.startswith("/aot/") or path.endswith("/"):
        raise ValueError(
            f"artifact url path {path!r} must point to a file beneath '/aot/': {url!r}"
        )
    segments = _validate_pack_path_segments(path, field="artifact url", raw=url)
    if expected_filename is not None and segments[-1] != expected_filename:
        raise ValueError(
            f"artifact url filename {segments[-1]!r} does not match expected {expected_filename!r}: {url!r}"
        )
    return f"https://{host}{path}"


def validate_relative_path(raw: str, *, field: str) -> str:
    """Mirror engine_manifest.rs::resolve_engine_relative_path strict checks."""
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError(f"{field} must be a non-empty relative path")
    if "\0" in raw:
        raise ValueError(f"{field} contains NUL byte")
    if raw.startswith(("/", "\\")):
        raise ValueError(f"{field} must be relative (got absolute path {raw!r})")
    if len(raw) >= 2 and raw[0].isalpha() and raw[1] == ":":
        raise ValueError(f"{field} must not have a Windows drive prefix ({raw!r})")

    parts: list[str] = []
    for seg in re.split(r"[/\\]", raw):
        if seg == "..":
            raise ValueError(f"{field} rejects path traversal ('..'): {raw!r}")
        if ":" in seg:
            raise ValueError(f"{field} rejects colon/drive segment {seg!r}: {raw!r}")
        if seg in ("", "."):
            continue
        parts.append(seg)
    if not parts:
        raise ValueError(f"{field} must name a path beneath pack root: {raw!r}")
    return "/".join(parts)


def sha256_file(path: Path) -> str:
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def write_sha256_file(path: Path, entries: list[tuple[str, str]]) -> Path:
    """Write deterministic sha256sum-compatible file sorted by filename."""
    lines: list[str] = []
    for filename, digest in sorted(entries, key=lambda item: item[0]):
        if not SHA256_RE.fullmatch(digest):
            raise ValueError(f"invalid SHA-256 digest for {filename}: {digest!r}")
        if "/" in filename or "\\" in filename or "\n" in filename:
            raise ValueError(f"invalid filename in sha256 manifest: {filename!r}")
        lines.append(f"{digest}  {filename}\n")
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text("".join(lines), encoding="ascii", newline="\n")
    os.replace(tmp, path)
    return path


def parse_sha256_file(path: Path) -> dict[str, str]:
    digests: dict[str, str] = {}
    for lineno, line in enumerate(path.read_text(encoding="ascii").splitlines(), 1):
        if not line.strip():
            continue
        parts = line.split("  ", 1)
        if len(parts) != 2:
            raise ValueError(f"{path}:{lineno}: malformed sha256 line")
        digest, name = parts
        if not SHA256_RE.fullmatch(digest):
            raise ValueError(f"{path}:{lineno}: invalid SHA-256 digest {digest!r}")
        if not name or "/" in name or "\\" in name:
            raise ValueError(f"{path}:{lineno}: invalid filename {name!r}")
        if name in digests:
            raise ValueError(f"{path}:{lineno}: duplicate filename {name!r}")
        digests[name] = digest
    return digests


def _find_zstd_cli() -> str | None:
    return shutil.which("zstd")


def _try_import_stdlib_zstd():
    try:
        from compression import zstd as stdlib_zstd  # type: ignore[import-not-found]
        return stdlib_zstd
    except ImportError:
        return None


def _ancestor_prefixes(prefix: str) -> list[str]:
    norm = validate_relative_path(prefix, field="archive_prefix")
    parts = norm.split("/")
    return ["/".join(parts[: idx + 1]) for idx in range(len(parts))]


def _make_dir_tarinfo(name: str) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name=name)
    info.type = tarfile.DIRTYPE
    info.mode = 0o755
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mtime = 0
    info.pax_headers = {}
    return info


def _make_file_tarinfo(name: str, size: int, *, executable: bool) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name=name)
    info.type = tarfile.REGTYPE
    info.mode = 0o755 if executable else 0o644
    info.size = size
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.mtime = 0
    info.pax_headers = {}
    return info


def _is_file_executable(path: Path) -> bool:
    st = path.lstat()
    return bool(st.st_mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH))


def _write_deterministic_tar_stream(
    stage_dir: Path,
    archive_prefix: str,
    fileobj,
    *,
    executable_predicate: Callable[[str, Path], bool] | None = None,
) -> tuple[int, int]:
    root = stage_dir.resolve()
    if not root.is_dir():
        raise FileNotFoundError(f"staging directory does not exist: {stage_dir}")

    norm_prefix = validate_relative_path(archive_prefix, field="archive_prefix")
    entries: list[tuple[str, bool, Path | None]] = []

    for anc in _ancestor_prefixes(norm_prefix):
        entries.append((anc, True, None))

    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        for name in dirnames:
            child = current / name
            rel = child.relative_to(root).as_posix()
            if child.is_symlink():
                raise ValueError(f"symlinks are forbidden in AOT packs: {rel}")
            norm_rel = validate_relative_path(rel, field="pack_dir")
            entries.append((f"{norm_prefix}/{norm_rel}", True, child))
        for name in filenames:
            child = current / name
            rel = child.relative_to(root).as_posix()
            if child.is_symlink():
                raise ValueError(f"symlinks are forbidden in AOT packs: {rel}")
            st = child.lstat()
            if not stat.S_ISREG(st.st_mode):
                raise ValueError(f"only regular files are allowed in AOT packs: {rel}")
            norm_rel = validate_relative_path(rel, field="pack_file")
            entries.append((f"{norm_prefix}/{norm_rel}", False, child))

    entries.sort(key=lambda item: item[0])

    file_count = 0
    uncompressed_bytes = 0
    with tarfile.open(fileobj=fileobj, mode="w|", format=tarfile.PAX_FORMAT) as tar:
        for arcname, is_dir, src_path in entries:
            if is_dir:
                tar.addfile(_make_dir_tarinfo(arcname))
            else:
                assert src_path is not None
                rel_posix = arcname[len(norm_prefix) + 1 :]
                size = src_path.stat().st_size
                is_exec = (
                    executable_predicate(rel_posix, src_path)
                    if executable_predicate is not None
                    else _is_file_executable(src_path)
                )
                info = _make_file_tarinfo(arcname, size, executable=is_exec)
                with src_path.open("rb") as src_fh:
                    tar.addfile(info, src_fh)
                file_count += 1
                uncompressed_bytes += size
    return file_count, uncompressed_bytes


def write_deterministic_tar_zst(
    stage_dir: Path,
    archive_prefix: str,
    output_path: Path,
    *,
    zstd_level: int = DEFAULT_ZSTD_LEVEL,
    executable_predicate: Callable[[str, Path], bool] | None = None,
) -> tuple[str, int, int, int]:
    """Create a deterministic .tar.zst archive atomically.

    Returns (sha256, size_bytes, uncompressed_bytes, file_count).
    """
    output_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        dir=output_path.parent,
        prefix=output_path.name + ".",
        suffix=".tmp",
    )
    os.close(fd)
    tmp_path = Path(tmp_name)

    try:
        zstd_cli = _find_zstd_cli()
        if zstd_cli is not None:
            with subprocess.Popen(
                [
                    zstd_cli,
                    "-q",
                    "--no-progress",
                    "-T1",
                    f"-{zstd_level}",
                    "-f",
                    "-o",
                    str(tmp_path),
                ],
                stdin=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                assert proc.stdin is not None
                try:
                    file_count, uncompressed_bytes = _write_deterministic_tar_stream(
                        stage_dir,
                        archive_prefix,
                        proc.stdin,
                        executable_predicate=executable_predicate,
                    )
                finally:
                    proc.stdin.close()
                stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                rc = proc.wait()
                if rc != 0:
                    raise RuntimeError(f"zstd compression failed (exit {rc}): {stderr.strip()}")
        else:
            stdlib_zstd = _try_import_stdlib_zstd()
            if stdlib_zstd is None:
                raise RuntimeError(
                    "zstd CLI not found on PATH and Python stdlib compression.zstd is unavailable"
                )
            with stdlib_zstd.open(tmp_path, mode="wb", level=zstd_level) as zf:
                file_count, uncompressed_bytes = _write_deterministic_tar_stream(
                    stage_dir,
                    archive_prefix,
                    zf,
                    executable_predicate=executable_predicate,
                )

        os.replace(tmp_path, output_path)
        digest = sha256_file(output_path)
        size_bytes = output_path.stat().st_size
        return digest, size_bytes, uncompressed_bytes, file_count
    except BaseException:
        if tmp_path.exists():
            try:
                tmp_path.unlink()
            except OSError:
                pass
        raise


def _check_tar_member_name_strict(raw_name: str) -> str:
    if not raw_name:
        raise ValueError("archive contains empty member name")
    if "\0" in raw_name:
        raise ValueError("archive member name contains NUL byte")
    if "\\" in raw_name:
        raise ValueError(f"archive member name contains backslash: {raw_name!r}")
    if raw_name.startswith("/"):
        raise ValueError(f"archive member name must not be absolute: {raw_name!r}")
    if raw_name.endswith("/"):
        raise ValueError(f"archive member name must not end with '/': {raw_name!r}")
    if len(raw_name) >= 2 and raw_name[0].isalpha() and raw_name[1] == ":":
        raise ValueError(f"archive member name must not contain Windows drive prefix: {raw_name!r}")
    segments = raw_name.split("/")
    for seg in segments:
        if seg in ("", ".", ".."):
            raise ValueError(f"archive member name contains disallowed path segment: {raw_name!r}")
        if ":" in seg:
            raise ValueError(f"archive member name contains disallowed colon segment: {raw_name!r}")
    return raw_name


def _scan_tar_stream(
    stream,
    *,
    expected_prefix: str,
    capture_files: set[str],
    max_capture_bytes: int,
    require_deterministic_headers: bool,
) -> tuple[int, int, list[str], list[str], dict[str, bytes]]:
    norm_prefix = validate_relative_path(expected_prefix, field="expected_prefix")
    allowed_ancestors = set(_ancestor_prefixes(norm_prefix))
    prefix_slash = norm_prefix + "/"

    seen: set[str] = set()
    ordered_names: list[str] = []
    rel_files: list[str] = []
    rel_dirs: list[str] = []
    captured: dict[str, bytes] = {}
    file_count = 0
    uncompressed_bytes = 0

    try:
        with tarfile.open(fileobj=stream, mode="r|") as tar:
            for member in tar:
                if member.issym():
                    raise ValueError(f"archive contains forbidden symlink: {member.name!r}")
                if member.islnk():
                    raise ValueError(f"archive contains forbidden hardlink: {member.name!r}")
                if not (member.isfile() or member.isdir()):
                    raise ValueError(
                        f"archive contains forbidden non-regular/non-dir entry {member.name!r} "
                        f"(type={member.type!r})"
                    )

                name = _check_tar_member_name_strict(member.name)
                if name in seen:
                    raise ValueError(f"archive contains duplicate member: {name!r}")
                seen.add(name)
                ordered_names.append(name)

                if require_deterministic_headers:
                    if (
                        member.uid != 0
                        or member.gid != 0
                        or member.uname != ""
                        or member.gname != ""
                        or member.mtime != 0
                    ):
                        raise ValueError(
                            f"archive member {name!r} has non-deterministic metadata "
                            f"(uid={member.uid}, gid={member.gid}, uname={member.uname!r}, "
                            f"gname={member.gname!r}, mtime={member.mtime})"
                        )

                if name in allowed_ancestors:
                    if not member.isdir():
                        raise ValueError(f"expected directory at prefix ancestor {name!r}")
                    continue

                if not name.startswith(prefix_slash):
                    raise ValueError(
                        f"archive entry {name!r} escapes expected top-level layout {norm_prefix!r}"
                    )

                rel = name[len(prefix_slash) :]
                if member.isdir():
                    rel_dirs.append(rel)
                else:
                    file_count += 1
                    uncompressed_bytes += member.size
                    rel_files.append(rel)
                    if rel in capture_files:
                        if member.size > max_capture_bytes:
                            raise ValueError(
                                f"captured metadata file {rel!r} exceeds {max_capture_bytes} bytes "
                                f"({member.size} bytes)"
                            )
                        extracted = tar.extractfile(member)
                        if extracted is None:
                            raise ValueError(f"could not read archive member {name!r}")
                        captured[rel] = extracted.read()
    except tarfile.TarError as err:
        raise ValueError(f"invalid or corrupt tar stream: {err}") from None

    if not ordered_names:
        raise ValueError("archive is empty")
    if norm_prefix not in seen:
        raise ValueError(f"archive missing expected root directory {norm_prefix!r}")
    if require_deterministic_headers and ordered_names != sorted(ordered_names):
        raise ValueError("archive entries are not strictly sorted deterministically")

    return file_count, uncompressed_bytes, rel_files, rel_dirs, captured


def inspect_and_verify_tar_zst(
    archive_path: Path,
    *,
    expected_prefix: str,
    expected_sha256: str | None = None,
    capture_files: tuple[str, ...] = (),
    max_capture_bytes: int = 2_000_000,
    require_deterministic_headers: bool = True,
) -> VerifiedArchive:
    """Verify SHA-256, zstd stream integrity, tar safety, and layout without unpacking."""
    if not archive_path.is_file():
        raise FileNotFoundError(f"archive not found: {archive_path}")
    size_bytes = archive_path.stat().st_size
    if size_bytes == 0:
        raise ValueError(f"archive is empty: {archive_path}")

    actual_sha256 = sha256_file(archive_path)
    if expected_sha256 is not None:
        if not SHA256_RE.fullmatch(expected_sha256):
            raise ValueError(f"invalid expected SHA-256: {expected_sha256!r}")
        if actual_sha256 != expected_sha256:
            raise ValueError(
                f"SHA-256 mismatch for {archive_path.name}: "
                f"expected {expected_sha256}, got {actual_sha256}"
            )

    capture_set = set(capture_files)
    zstd_cli = _find_zstd_cli()
    if zstd_cli is not None:
        with subprocess.Popen(
            [zstd_cli, "-q", "-d", "-c", str(archive_path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as proc:
            assert proc.stdout is not None
            scan_error: BaseException | None = None
            result_tuple = None
            try:
                result_tuple = _scan_tar_stream(
                    proc.stdout,
                    expected_prefix=expected_prefix,
                    capture_files=capture_set,
                    max_capture_bytes=max_capture_bytes,
                    require_deterministic_headers=require_deterministic_headers,
                )
                # Drain any trailing tar zero-blocks so zstd does not see EPIPE.
                while proc.stdout.read(65536):
                    pass
            except BaseException as err:
                scan_error = err
            finally:
                proc.stdout.close()
            stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            rc = proc.wait()
            if scan_error is not None:
                if rc != 0 and isinstance(scan_error, ValueError) and "corrupt tar stream" in str(scan_error):
                    raise ValueError(
                        f"zstd decompression failed for {archive_path.name} (exit {rc}): {stderr.strip()}"
                    ) from None
                raise scan_error
            if rc != 0:
                raise ValueError(
                    f"zstd decompression failed for {archive_path.name} (exit {rc}): {stderr.strip()}"
                )
            assert result_tuple is not None
            file_count, uncompressed_bytes, rel_files, rel_dirs, captured = result_tuple
    else:
        stdlib_zstd = _try_import_stdlib_zstd()
        if stdlib_zstd is None:
            raise RuntimeError(
                "zstd CLI not found on PATH and Python stdlib compression.zstd is unavailable"
            )
        with stdlib_zstd.open(archive_path, mode="rb") as zf:
            file_count, uncompressed_bytes, rel_files, rel_dirs, captured = _scan_tar_stream(
                zf,
                expected_prefix=expected_prefix,
                capture_files=capture_set,
                max_capture_bytes=max_capture_bytes,
                require_deterministic_headers=require_deterministic_headers,
            )

    return VerifiedArchive(
        archive_path=archive_path,
        sha256=actual_sha256,
        size_bytes=size_bytes,
        uncompressed_bytes=uncompressed_bytes,
        file_count=file_count,
        rel_files=tuple(rel_files),
        rel_dirs=tuple(rel_dirs),
        captured=captured,
    )


def extract_verified_tar_zst(
    archive_path: Path,
    dest_dir: Path,
    *,
    expected_prefix: str,
    expected_sha256: str | None = None,
) -> Path:
    """Verify an archive strictly, then extract safely under dest_dir."""
    inspect_and_verify_tar_zst(
        archive_path,
        expected_prefix=expected_prefix,
        expected_sha256=expected_sha256,
    )
    dest_root = dest_dir.resolve()
    dest_root.mkdir(parents=True, exist_ok=True)
    norm_prefix = validate_relative_path(expected_prefix, field="expected_prefix")

    def _extract_stream(stream) -> None:
        with tarfile.open(fileobj=stream, mode="r|") as tar:
            for member in tar:
                name = _check_tar_member_name_strict(member.name)
                target = (dest_root / name).resolve()
                if target != dest_root and dest_root not in target.parents:
                    raise ValueError(f"extraction target escapes destination: {name!r}")
                if member.isdir():
                    target.mkdir(parents=True, exist_ok=True)
                elif member.isfile():
                    target.parent.mkdir(parents=True, exist_ok=True)
                    src = tar.extractfile(member)
                    if src is None:
                        raise ValueError(f"could not extract {name!r}")
                    with target.open("wb") as out_fh:
                        shutil.copyfileobj(src, out_fh)
                    if os.name != "nt":
                        target.chmod(0o755 if (member.mode & 0o111) else 0o644)

    zstd_cli = _find_zstd_cli()
    if zstd_cli is not None:
        with subprocess.Popen(
            [zstd_cli, "-q", "-d", "-c", str(archive_path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as proc:
            assert proc.stdout is not None
            try:
                _extract_stream(proc.stdout)
                while proc.stdout.read(65536):
                    pass
            finally:
                proc.stdout.close()
            stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            rc = proc.wait()
            if rc != 0:
                raise ValueError(f"zstd extraction failed (exit {rc}): {stderr.strip()}")
    else:
        stdlib_zstd = _try_import_stdlib_zstd()
        if stdlib_zstd is None:
            raise RuntimeError("zstd unavailable for extraction")
        with stdlib_zstd.open(archive_path, mode="rb") as zf:
            _extract_stream(zf)

    return dest_root / norm_prefix


def write_raw_tar_zst_for_test(
    members: list[tuple[tarfile.TarInfo, bytes | None]],
    output_path: Path,
) -> Path:
    """Test helper: build an arbitrary .tar.zst (including malicious/non-deterministic cases)."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for info, payload in members:
            if payload is not None:
                info.size = len(payload)
                tar.addfile(info, io.BytesIO(payload))
            else:
                tar.addfile(info)
    zstd_cli = _find_zstd_cli()
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if zstd_cli is not None:
        proc = subprocess.run(
            [zstd_cli, "-q", "--no-progress", "-T1", "-3", "-f", "-o", str(output_path)],
            input=buf.getvalue(),
            capture_output=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr.decode("utf-8", errors="replace"))
    else:
        stdlib_zstd = _try_import_stdlib_zstd()
        if stdlib_zstd is None:
            raise RuntimeError("zstd unavailable")
        output_path.write_bytes(stdlib_zstd.compress(buf.getvalue()))
    return output_path

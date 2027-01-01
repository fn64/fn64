#!/usr/bin/env python3
"""Synthetic Linux x64 package and negative controls. No Linux loader required."""

from __future__ import annotations

import hashlib
import importlib.util
import json
from pathlib import Path
import re
import struct
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "package_linux",
    Path(__file__).with_name("package-linux.py"),
)
assert SPEC is not None and SPEC.loader is not None
pack = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(pack)


def synthetic_elf(
    extra: bytes = b"",
    *,
    ei_class: int = 2,
    ei_data: int = 1,
    e_type: int = 3,
    e_machine: int = 62,
    rodata: bytes | None = None,
) -> bytes:
    """Build a minimal ELF64 little-endian x86_64 image for unit testing."""
    if rodata is None:
        header = bytearray(64)
        header[:4] = b"\x7fELF"
        header[4] = ei_class
        header[5] = ei_data
        header[6] = 1
        struct.pack_into("<HHI", header, 16, e_type, e_machine, 1)
        struct.pack_into("<H", header, 52, 64)
        return bytes(header) + extra

    # Build a 3-section ELF64 image: null, .rodata, .shstrtab.
    shstrtab = b"\x00.rodata\x00.shstrtab\x00"
    rodata_off = 64
    shstr_off = rodata_off + len(rodata)
    shoff = shstr_off + len(shstrtab)
    header = bytearray(64)
    header[:4] = b"\x7fELF"
    header[4] = ei_class
    header[5] = ei_data
    header[6] = 1
    struct.pack_into("<HHI", header, 16, e_type, e_machine, 1)
    struct.pack_into("<Q", header, 40, shoff)
    struct.pack_into("<HHHH", header, 52, 64, 0, 0, 64)
    struct.pack_into("<HH", header, 60, 3, 2)

    null_sh = bytes(64)
    rodata_sh = struct.pack(
        "<IIQQQQIIQQ",
        1,  # sh_name: ".rodata"
        1,  # SHT_PROGBITS
        2,  # SHF_ALLOC
        0,
        rodata_off,
        len(rodata),
        0,
        0,
        1,
        0,
    )
    shstr_sh = struct.pack(
        "<IIQQQQIIQQ",
        9,  # sh_name: ".shstrtab"
        3,  # SHT_STRTAB
        0,
        0,
        shstr_off,
        len(shstrtab),
        0,
        0,
        1,
        0,
    )
    return bytes(header) + rodata + shstrtab + null_sh + rodata_sh + shstr_sh + extra


def synthetic_elf_with_glibc(*glibc_versions: str) -> bytes:
    """Build a minimal ELF64 x86_64 image with a .gnu.version_r section."""
    dynstr = bytearray(b"\x00libc.so.6\x00")
    libc_name_off = 1
    ver_name_offs: list[int] = []
    for ver in glibc_versions:
        ver_name_offs.append(len(dynstr))
        dynstr.extend(ver.encode("ascii") + b"\x00")

    verneed = bytearray()
    # One Elf64_Verneed header (16 bytes) followed by N Elf64_Vernaux entries (16 bytes each).
    verneed.extend(struct.pack("<HHIII", 1, len(ver_name_offs), libc_name_off, 16, 0))
    for idx, name_off in enumerate(ver_name_offs):
        vna_next = 16 if idx + 1 < len(ver_name_offs) else 0
        verneed.extend(struct.pack("<IHHII", 0, 0, idx + 2, name_off, vna_next))

    shstrtab = b"\x00.dynstr\x00.gnu.version_r\x00.shstrtab\x00"
    dynstr_off = 64
    verneed_off = dynstr_off + len(dynstr)
    shstr_off = verneed_off + len(verneed)
    shoff = shstr_off + len(shstrtab)

    header = bytearray(64)
    header[:4] = b"\x7fELF"
    header[4] = 2
    header[5] = 1
    header[6] = 1
    struct.pack_into("<HHI", header, 16, 3, 62, 1)
    struct.pack_into("<Q", header, 40, shoff)
    struct.pack_into("<HHHH", header, 52, 64, 0, 0, 64)
    struct.pack_into("<HH", header, 60, 4, 3)

    null_sh = bytes(64)
    dynstr_sh = struct.pack("<IIQQQQIIQQ", 1, 3, 2, 0, dynstr_off, len(dynstr), 0, 0, 1, 0)
    verneed_sh = struct.pack(
        "<IIQQQQIIQQ",
        9,
        pack.SHT_GNU_VERNEED,
        2,
        0,
        verneed_off,
        len(verneed),
        1,  # sh_link -> .dynstr (section 1)
        1,  # sh_info -> 1 Verneed entry
        4,
        0,
    )
    shstr_sh = struct.pack("<IIQQQQIIQQ", 24, 3, 0, 0, shstr_off, len(shstrtab), 0, 0, 1, 0)
    return bytes(header) + bytes(dynstr) + bytes(verneed) + shstrtab + null_sh + dynstr_sh + verneed_sh + shstr_sh


class LinuxPackageTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.binary = self.root / "fn64"
        self.binary.write_bytes(synthetic_elf())
        self.output = self.root / "fn64-linux-x64.tar.gz"
        self.expected_revision = pack.desktop.read_git_head_revision(pack.ROOT)
        self.info = dict(
            linked_title=None,
            engine_revision=self.expected_revision,
            features=["runtime-rom"],
        )
        self.run = self.enterContext(patch.object(subprocess, "run"))
        self.enterContext(
            patch.object(
                pack.desktop,
                "read_git_head_revision",
                return_value=self.expected_revision,
            )
        )
        self.real_denylist_scan = pack.desktop.scan_bundle_for_title_denylist
        self.denylist = self.enterContext(patch.object(pack.desktop, "scan_bundle_for_title_denylist"))
        self.denylist.return_value = (True, 0)

    def package(self, **kwargs) -> None:
        self.run.return_value.stdout = json.dumps(self.info).encode()
        pack.package(self.binary, self.output, **kwargs)

    def test_clean_packaging_tar_layout_permissions_and_determinism(self) -> None:
        status_file = self.root / "denylist-status.txt"
        self.package(denylist_status_out=status_file)
        self.assertEqual(status_file.read_text(encoding="ascii").strip(), "denylist_audited=true")
        self.assertTrue(self.output.is_file())
        raw_archive = self.output.read_bytes()
        # Gzip header: magic 1f 8b, deflate 08, flags byte has FNAME (0x08) clear, mtime == 0.
        self.assertEqual(raw_archive[:3], b"\x1f\x8b\x08")
        self.assertEqual(raw_archive[3] & 0x08, 0, "gzip header must not embed a filename")
        self.assertEqual(struct.unpack_from("<I", raw_archive, 4)[0], 0, "gzip mtime must be 0")

        expected_members = [
            "fn64-linux-x64",
            "fn64-linux-x64/LICENSE-APACHE",
            "fn64-linux-x64/LICENSE-MIT",
            "fn64-linux-x64/LICENSE-ares",
            "fn64-linux-x64/OFL-InstrumentSans.txt",
            "fn64-linux-x64/OFL-Inter.txt",
            "fn64-linux-x64/OFL-JetBrainsMono.txt",
            "fn64-linux-x64/README.txt",
            "fn64-linux-x64/THIRD-PARTY-NOTICES.txt",
            "fn64-linux-x64/fn64",
        ]
        with tarfile.open(self.output, "r:gz") as tar:
            members = tar.getmembers()
            self.assertEqual([m.name for m in members], expected_members)
            self.assertEqual([m.name for m in members], sorted(m.name for m in members))
            self.assertTrue(members[0].isdir())
            self.assertEqual(members[0].mode, 0o755)
            for member in members:
                self.assertEqual((member.uid, member.gid, member.uname, member.gname, member.mtime), (0, 0, "", "", 0))
            modes = {m.name: m.mode for m in members[1:]}
            self.assertEqual(modes["fn64-linux-x64/fn64"], 0o755)
            for name, mode in modes.items():
                if name != "fn64-linux-x64/fn64":
                    self.assertEqual(mode, 0o644, f"expected 0644 for {name}")
            readme = tar.extractfile("fn64-linux-x64/README.txt").read().decode("ascii")
            self.assertIn("glibc >= 2.35", readme)
            self.assertIn("Vulkan", readme)
            self.assertIn("Wayland", readme)
            self.assertIn("X11", readme)
            self.assertIn("unsigned", readme.lower())
            self.assertIn("Save states", readme)
            self.assertIn("THIRD-PARTY-NOTICES.txt", readme)
            self.assertIn(b"Copyright (c) 2004-2025 ares team", tar.extractfile("fn64-linux-x64/LICENSE-ares").read())
            third_party_bytes = tar.extractfile("fn64-linux-x64/THIRD-PARTY-NOTICES.txt").read()
            self.assertIn(b"Hack-Regular.ttf", third_party_bytes)
            self.assertIn(b"UBUNTU FONT LICENCE Version 1.0", third_party_bytes)
            third_party_copy = self.root / "THIRD-PARTY-NOTICES.txt"
            third_party_copy.write_bytes(third_party_bytes)
            notices_mod = pack.load_script("generate-third-party-notices")
            self.assertEqual(notices_mod.check_against_lock(third_party_copy), [])
            for ofl_name in ("OFL-InstrumentSans.txt", "OFL-Inter.txt", "OFL-JetBrainsMono.txt"):
                self.assertIn(
                    b"SIL OPEN FONT LICENSE Version 1.1",
                    tar.extractfile(f"fn64-linux-x64/{ofl_name}").read(),
                )
            self.assertEqual(tar.extractfile("fn64-linux-x64/fn64").read(), synthetic_elf())

        self.run.assert_called_once()
        self.assertEqual(self.run.call_args.args[0][1], "--print-build-info")

        # Deterministic output: repacking into another directory produces identical bytes.
        second_output = self.root / "second/fn64-linux-x64.tar.gz"
        pack.package(self.binary, second_output)
        self.assertEqual(
            hashlib.sha256(self.output.read_bytes()).hexdigest(),
            hashlib.sha256(second_output.read_bytes()).hexdigest(),
        )

    def test_glibc_version_floor_allows_2_35_and_rejects_newer(self) -> None:
        self.binary.write_bytes(synthetic_elf_with_glibc("GLIBC_2.17", "GLIBC_2.35"))
        self.package()
        self.assertTrue(self.output.is_file())
        self.output.unlink()

        self.binary.write_bytes(synthetic_elf_with_glibc("GLIBC_2.34", "GLIBC_2.38"))
        with self.assertRaisesRegex(ValueError, "GLIBC_2\\.38.*GLIBC_2\\.35"):
            self.package()
        self.assertFalse(self.output.exists())

    def test_missing_binary_raises_file_not_found(self) -> None:
        missing = self.root / "does-not-exist"
        with self.assertRaises(FileNotFoundError):
            pack.package(missing, self.output)
        self.run.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_non_x86_64_elf_rejected_before_execution(self) -> None:
        bad_images = [
            b"MZ" + bytes(64),
            b"\xcf\xfa\xed\xfe" + bytes(64),
            b"\x7fELF" + bytes(12),
            synthetic_elf(ei_class=1),
            synthetic_elf(ei_data=2),
            synthetic_elf(e_type=1),
            synthetic_elf(e_machine=183),
        ]
        for idx, image in enumerate(bad_images):
            with self.subTest(case=idx):
                self.binary.write_bytes(image)
                with self.assertRaises(ValueError):
                    self.package()
        self.run.assert_not_called()
        self.assertFalse(self.output.exists())

    def test_build_info_must_report_unlinked_and_matching_engine_revision(self) -> None:
        for field, value in [
            ("linked_title", "synthetic"),
            ("engine_revision", None),
            ("engine_revision", "test"),
            ("engine_revision", "0" * 40),
            ("features", []),
        ]:
            with patch.dict(self.info, {field: value}), self.assertRaises(ValueError):
                self.package()
        del self.info["linked_title"]
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())

    def test_host_path_leaks_rejected_without_echoing_path(self) -> None:
        for text, category in [
            ("/home/privatebuilder/src/main.rs", "user profile"),
            ("/Users/privatebuilder/fn64", "user profile"),
            (str(pack.ROOT), "repo"),
            (str(Path.home()), "home"),
        ]:
            with self.subTest(category=category):
                self.binary.write_bytes(synthetic_elf(rodata=b"\x00" + text.encode("utf-8") + b"\x00"))
                with self.assertRaises(ValueError) as error:
                    self.package()
                report = str(error.exception)
                self.assertNotIn(text, report, "audit echoed the leaked path")
                self.assertNotIn("privatebuilder", report, "audit echoed username")
                self.assertIn("fn64", report)
                self.assertIn(".rodata", report)
                self.assertIn(category, report)
        self.assertFalse(self.output.exists())

    def test_staged_stray_file_is_rejected(self) -> None:
        def inject_stray(argv, **kwargs):
            Path(argv[0]).with_name("capture.png").write_bytes(b"synthetic")
            return subprocess.CompletedProcess(argv, 0, stdout=json.dumps(self.info).encode())

        self.run.side_effect = inject_stray
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())

    @patch.dict("os.environ", {"GITHUB_ACTIONS": "true"})
    def test_only_ci_preview_can_lack_denylist_and_hits_always_fail(self) -> None:
        self.denylist.return_value = (True, 1)
        with self.assertRaises(ValueError):
            self.package(ci_preview=True)
        self.denylist.return_value = (False, 0)
        with self.assertRaises(ValueError):
            self.package()
        self.assertFalse(self.output.exists())
        status_file = self.root / "preview-status.txt"
        with patch("builtins.print") as warning:
            self.package(ci_preview=True, denylist_status_out=status_file)
            self.assertIn("::warning::", warning.call_args.args[0])
        self.assertEqual(status_file.read_text(encoding="ascii").strip(), "denylist_audited=false")

    def test_forbidden_string_denylist_end_to_end(self) -> None:
        denylist_file = self.root / "denylist.json"
        denylist_file.write_text(
            json.dumps({
                "schema": "fn64.title-denylist.v1",
                "names": ["examplecanarytitle"],
                "cart_ids": ["ZXQY"],
            }),
            encoding="utf-8",
        )
        self.binary.write_bytes(synthetic_elf(extra=b"\x00Example Canary Title\x00"))
        self.denylist.side_effect = lambda stage: self.real_denylist_scan(
            stage, denylist_path=denylist_file
        )
        with self.assertRaises(ValueError) as error:
            self.package(ci_preview=True)
        self.assertNotIn("Example Canary Title", str(error.exception))
        self.assertFalse(self.output.exists())


class PreviewWorkflowContractTests(unittest.TestCase):
    def test_release_preview_workflow_defaults_and_safety(self) -> None:
        workflow_path = pack.ROOT / ".github/workflows/release-preview.yml"
        workflow = workflow_path.read_text(encoding="ascii")
        self.assertIn("permissions:\n  contents: read\n", workflow)
        self.assertIn("  workflow_dispatch:\n    inputs:\n", workflow)
        self.assertRegex(workflow, r"(?m)^      tag:\n(?:        .*\n)*?        default: preview$")
        self.assertRegex(workflow, r"(?m)^      draft:\n(?:        .*\n)*?        default: true$")
        self.assertRegex(workflow, r"(?m)^      prerelease:\n(?:        .*\n)*?        default: true$")
        for job_name in (
            "macos-arm64:",
            "windows-x64:",
            "windows-gnullvm-layer1:",
            "linux-x64:",
            "publish:",
        ):
            self.assertIn(f"  {job_name}\n", workflow)
        self.assertEqual(workflow.count("uses: Swatinem/rust-cache@v2"), 4)
        self.assertEqual(workflow.count("cache-on-failure: true"), 4)
        self.assertEqual(workflow.count("prefix-key: v1-release-preview"), 4)
        for key in ("macos-arm64", "windows-x64", "windows-gnullvm-layer1", "linux-x64"):
            self.assertIn(f"shared-key: {key}\n", workflow)
        self.assertEqual(workflow.count("uses: rui314/setup-mold@v1"), 1)
        pwsh_blocks = re.findall(
            r"(?m)^([ ]*)shell:\s*pwsh\n(?:(?:\1[ ]+.*|\1env:.*)\n)*?\1run:\s*\|\n((?:\1[ ]+.*\n|\n)+)",
            workflow,
        )
        self.assertEqual(len(pwsh_blocks), 2)
        for _indent, body in pwsh_blocks:
            self.assertIn('$ErrorActionPreference = "Stop"', body)
            self.assertIn("$PSNativeCommandUseErrorActionPreference = $true", body)
        self.assertIn("id: msys2", workflow)
        self.assertIn("MSYS2_ROOT: ${{ steps.msys2.outputs.msys2-location }}", workflow)
        self.assertNotIn(r"C:\msys64", workflow)
        self.assertIn('--base-url "https://fn64.app/aot"', workflow)
        self.assertNotIn(
            "releases/download",
            workflow,
            "release-preview.yml must emit direct zero-redirect https://fn64.app/aot URLs",
        )
        # Ensure inputs are only referenced in env:/with:/if: fields, never interpolated inside run: blocks.
        in_run_block = False
        run_indent = 0
        for line in workflow.splitlines():
            stripped = line.lstrip(" ")
            indent = len(line) - len(stripped)
            if in_run_block:
                if stripped and indent <= run_indent:
                    in_run_block = False
                else:
                    self.assertNotIn("${{ inputs.", line, "shell injection via inputs in run block")
                    continue
            if re.match(r"^(?:-\s+)?run:\s*[|>]", stripped):
                in_run_block = True
                run_indent = indent
            elif re.match(r"^(?:-\s+)?run:\s+", stripped):
                self.assertNotIn("${{ inputs.", line, "shell injection via inputs in inline run")

    def test_release_preview_artifact_handoff_and_publish_update_order(self) -> None:
        workflow_path = pack.ROOT / ".github/workflows/release-preview.yml"
        workflow = workflow_path.read_text(encoding="ascii")

        self.assertIn(
            "concurrency:\n"
            "  group: release-preview-${{ inputs.tag || 'preview' }}\n"
            "  cancel-in-progress: false\n",
            workflow,
        )
        self.assertIn(
            'export FN64_AOT_CACHE_REVISION="$release_revision"',
            workflow,
        )
        self.assertIn(
            "expected_engine_revision=expected_revision,",
            workflow,
        )

        # B1: build-job handoff uploads must keep default zip wrapping so name: is honored
        # and download-artifact@v7 unpacks each platform archive cleanly.
        self.assertNotIn("archive: false", workflow)
        uploaded = re.findall(
            r"uses: actions/upload-artifact@\S+\n\s+with:\n\s+name:\s*(\S+)",
            workflow,
        )
        downloaded = re.findall(
            r"uses: actions/download-artifact@\S+\n\s+with:\n\s+name:\s*(\S+)",
            workflow,
        )
        expected_artifacts = [
            "fn64-macos-arm64",
            "aot-engine-macos-arm64",
            "fn64-windows-x64",
            "aot-engine-windows-msvc",
            "aot-engine-windows-gnullvm",
            "fn64-linux-x64",
            "aot-engine-linux-x64",
        ]
        self.assertEqual(uploaded, expected_artifacts)
        self.assertEqual(sorted(uploaded), sorted(downloaded))

        # B2: when updating an existing release, switch to draft before clobbering assets
        # and force-update any existing tag ref to RELEASE_COMMIT before the final edit.
        update_match = re.search(
            r'if gh release view "\$RELEASE_TAG" >/dev/null 2>&1; then\n(.*?)\n\s+else\n',
            workflow,
            re.DOTALL,
        )
        self.assertIsNotNone(update_match, "missing existing-release update branch")
        update_branch = update_match.group(1)
        draft_idx = update_branch.find('gh release edit "$RELEASE_TAG" --draft=true')
        upload_idx = update_branch.find('gh release upload "$RELEASE_TAG" "${assets[@]}" --clobber')
        probe_idx = update_branch.find('gh api "repos/${GH_REPO}/git/ref/tags/${RELEASE_TAG}"')
        patch_idx = update_branch.find(
            'gh api --method PATCH "repos/${GH_REPO}/git/refs/tags/${RELEASE_TAG}"'
        )
        final_edit_idx = update_branch.rfind('gh release edit "$RELEASE_TAG" \\')
        self.assertIn('if [[ "$RELEASE_DRAFT" == "true" ]]; then', update_branch)
        self.assertIn("-F force=true", update_branch)
        self.assertGreaterEqual(draft_idx, 0, "missing pre-upload --draft=true step")
        self.assertGreater(upload_idx, draft_idx, "--draft=true must precede gh release upload")
        self.assertGreater(probe_idx, upload_idx, "missing singular git/ref/tags/ exact-match probe")
        self.assertGreater(patch_idx, probe_idx, "missing tag-ref PATCH after singular probe")
        self.assertGreater(final_edit_idx, patch_idx, "tag-ref PATCH must precede final gh release edit")

    def test_release_preview_hard_fails_nondraft_without_denylist_attests_and_pins_linux(self) -> None:
        workflow_path = pack.ROOT / ".github/workflows/release-preview.yml"
        workflow = workflow_path.read_text(encoding="ascii")

        # P1-1: Linux preview runner pinned to Ubuntu 22.04 (glibc 2.35 floor).
        linux_block = re.search(r"(?ms)^  linux-x64:\n(.*?)\n  publish:\n", workflow)
        self.assertIsNotNone(linux_block)
        self.assertIn("runs-on: ubuntu-22.04", linux_block.group(1))
        self.assertNotIn("runs-on: ubuntu-latest", linux_block.group(1))

        # P0-3: Non-draft releases require verified private title denylist on every platform.
        self.assertEqual(workflow.count("Refuse non-draft release without private title denylist"), 4)
        self.assertEqual(workflow.count("Refusing draft=false release: private title denylist is unavailable on this runner."), 4)
        self.assertEqual(workflow.count("denylist_audited: ${{ steps.audit.outputs.denylist_audited }}"), 4)
        self.assertIn("MACOS_DENYLIST_AUDITED: ${{ needs.macos-arm64.outputs.denylist_audited }}", workflow)
        self.assertIn("WINDOWS_DENYLIST_AUDITED: ${{ needs.windows-x64.outputs.denylist_audited }}", workflow)
        self.assertIn(
            "WINDOWS_GNULLVM_DENYLIST_AUDITED: ${{ needs.windows-gnullvm-layer1.outputs.denylist_audited }}",
            workflow,
        )
        self.assertIn("LINUX_DENYLIST_AUDITED: ${{ needs.linux-x64.outputs.denylist_audited }}", workflow)
        self.assertIn('if [[ "$RELEASE_DRAFT" == "false" ]]; then', workflow)
        self.assertIn(
            'if [[ "$MACOS_DENYLIST_AUDITED" != "true" || "$WINDOWS_DENYLIST_AUDITED" != "true" || "$WINDOWS_GNULLVM_DENYLIST_AUDITED" != "true" || "$LINUX_DENYLIST_AUDITED" != "true" ]]; then',
            workflow,
        )

        # P1-2: SLSA build provenance attestation and required permissions on publish job.
        publish_block = workflow.split("\n  publish:\n", 1)[1]
        self.assertIn("contents: write", publish_block)
        self.assertIn("id-token: write", publish_block)
        self.assertIn("attestations: write", publish_block)
        self.assertIn("uses: actions/attest-build-provenance@v2", publish_block)
        for subject in (
            "dist/fn64-linux-x64.tar.gz",
            "dist/fn64-macos-arm64.dmg",
            "dist/fn64-windows-x64.zip",
            "dist/SHA256SUMS.txt",
        ):
            self.assertIn(subject, publish_block)

        # P0-2 / P1-1 / P1-3 / P1-4: Honest generated release notes.
        for phrase in (
            "Instant Play",
            "Native AOT",
            "Gatekeeper",
            "Privacy & Security -> Open Anyway",
            "SmartScreen",
            "More info -> Run anyway",
            "glibc >= 2.35",
            "Save states do not carry across different fn64 versions",
            "THIRD-PARTY-NOTICES.txt",
            "gh attestation verify",
            "Get-FileHash",
            "shasum -a 256",
            "sha256sum -c SHA256SUMS.txt",
        ):
            self.assertIn(phrase, publish_block)


if __name__ == "__main__":
    unittest.main()

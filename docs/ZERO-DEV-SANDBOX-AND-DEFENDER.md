# Zero-Dev-Tool Sandbox & Windows Defender / SmartScreen Pre-Flight Guide

This guide defines the repeatable clean-machine verification gates for the
detect-first 3-layer Native AOT architecture and the Windows Defender /
SmartScreen pre-flight checks required before promoting desktop or Native AOT
packs.

## 1. Clean-Machine "Zero Dev Tools" Sandbox Verification

Clean-machine validation is split into two tiers: an automated stripped-PATH
gate that runs on every developer workstation, and a virgin VM checklist that
exercises a host with zero installed compilers, linkers, or SDKs.

### Tier 1 — Automated Stripped-PATH Sandbox Gate

[`scripts/test-zero-dev-sandbox.py`](../scripts/test-zero-dev-sandbox.py) runs
the built `fn64` binary inside an isolated temporary `--profile-dir` and
`FN64_DATA_DIR` with `HOME` / `USERPROFILE` isolated, `PATH` stripped strictly
to bare OS directories (`/usr/bin:/bin:/usr/sbin:/sbin` on macOS/Linux;
`C:\Windows\System32;C:\Windows` on Windows), developer environment variables
scrubbed (`RUSTUP_HOME`, `CARGO_HOME`, `RUSTC`, `CC`, `CXX`, `VCINSTALLDIR`,
`VSINSTALLDIR`, `VCToolsInstallDir`, `WindowsSdkDir`, `WindowsSDKVersion`,
`DEVELOPER_DIR`, `INCLUDE`, `LIB`, `CL`, `_CL_`, `CCC_OVERRIDE_OPTIONS`,
`FN64_AOT_ALLOW_NETWORK`, `FN64_OFFLINE`), and `HTTP_PROXY` / `HTTPS_PROXY` /
`ALL_PROXY` routed to a local loopback TCP trap server.

Run the fast offline unit tests (no binary or network required):

```bash
python3 scripts/test-zero-dev-sandbox.py --self-test
```

Run the live verification against a built `fn64` executable:

```bash
# macOS / Linux
python3 scripts/test-zero-dev-sandbox.py --fn64 target/debug/fn64

# Windows (PowerShell)
python scripts/test-zero-dev-sandbox.py --fn64 target\release\fn64.exe
```

What Tier 1 verifies empirically:

1. `fn64 --version` exits 0 with a valid `fn64 <semver>` string and zero panic markers.
2. `fn64 --profile-dir <tmp> doctor --json` exits 0 with `relay: "skipped"`,
   `rustc: null`, `native_setup_plan.detected_tools.{rustc,rustup,layer1_engine}: null`,
   `native_setup_plan.status: "needs_setup"`, and actionable remediation steps.
3. On macOS, an additional probe sets `DEVELOPER_DIR` to a nonexistent sandbox
   path to prove `doctor --json` reports `detected_tools.linker: null`,
   `missing_layers` containing `macos_apple_clt`, and `xcode-select --install`
   remediation without panicking.
4. Zero startup or probe network calls are attempted:
   - On macOS, every child invocation runs inside `/usr/bin/sandbox-exec` with
     Seatbelt policy `(version 1)(allow default)(deny network-outbound (remote ip))`
     so even direct TCP sockets bypassing `HTTP_PROXY` (such as `fn64-net`) are
     blocked at the kernel, and a direct-TCP negative control proves a raw
     socket to a separate loopback listener is rejected with `0` hits.
   - On Linux, `unshare -rn` is used when unprivileged network namespaces are
     available; otherwise (and on Windows) the script reports
     `network_isolation="proxy_trap_and_dns_scrub_plus_offline_env"` honestly
     alongside `NO_PROXY`/`no_proxy` scrubbing and the local proxy trap (`0`
     inbound connections).
5. A 16 KiB clean-room synthetic ELF-boot `.z64` fixture (zero private ROMs)
   passes `inspect --json` (`boot_ready: true`, `engine_available: false`) and
   completes 600 fields of headless Instant Play (`--no-native --trial-start`)
   on the dynamic engine (`compiled: 0`, `flat: false`).

**Tier 1 boundary:** Stripping `PATH` and isolating `HOME`/`USERPROFILE` hides
`rustup`, `cargo`, `rustc`, and cached Layer 1/Layer 2 packs, but does not hide
system-wide OS installations checked by fixed path (such as Visual Studio's
`vswhere.exe` under `C:\Program Files (x86)` on a developer Windows host, or
`/Library/Developer/CommandLineTools` on macOS when `DEVELOPER_DIR` is unset).
Use Tier 2 to verify truly virgin hosts.

### Tier 2 — Virgin VM Checklist (macOS `tart` & Windows 11)

Run Tier 2 before cutting any public desktop release or Native AOT pack bump.

#### macOS Apple silicon (`tart` virgin macOS VM — no Xcode, no CLT, no Rust)

> **Note on `/usr/bin/python3`:** On virgin macOS without Apple CLT,
> `/usr/bin/python3` is only an Apple shim that triggers the Command Line Tools
> install dialog. Do not invoke `/usr/bin/python3` before checking the pre-CLT
> state.

1. Boot a fresh macOS VM snapshot (`tart`) with no Xcode, no `/Library/Developer/CommandLineTools`, and no `~/.cargo` or `~/.rustup`.
2. Copy the audited `fn64.app` (or `fn64` binary) into the VM and verify the
   pre-CLT state using either:
   - **Zero-Python shell check (recommended on virgin macOS):**
     ```zsh
     SANDBOX=$(mktemp -d)
     /usr/bin/sandbox-exec -p '(version 1)(allow default)(deny network-outbound (remote ip))' \
       env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$SANDBOX/home" \
       /Applications/fn64.app/Contents/MacOS/fn64 --version
     /usr/bin/sandbox-exec -p '(version 1)(allow default)(deny network-outbound (remote ip))' \
       env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$SANDBOX/home" \
       /Applications/fn64.app/Contents/MacOS/fn64 --profile-dir "$SANDBOX/profile" doctor --json
     ```
   - **Scripted check (if a standalone Python.org / relocatable Python binary is provisioned):**
     copy `scripts/test-zero-dev-sandbox.py` into the VM and invoke it with the
     standalone interpreter (never `/usr/bin/python3`):
     ```zsh
     /path/to/standalone/python3 scripts/test-zero-dev-sandbox.py \
       --fn64 /Applications/fn64.app/Contents/MacOS/fn64 --virgin-vm
     ```
3. Confirm `doctor --json` reports `status: "needs_setup"`, `linker: null`, and
   `missing_layers` containing `macos_apple_clt`, `layer2_toolchain`, and
   `layer1_engine` with zero network attempts.
4. Launch `fn64.app` interactively with network disconnected; confirm Instant
   Play boots a clean test ROM cleanly with no compiler prompts or error dialogs.
5. Reconnect network and open the Native Build Center:
   - Confirm the primary action button reads **`Install Command Line Tools`**
     alongside **`Re-check`** (matches `NativeSetupState::NeedsAppleClt`).
   - Click **`Install Command Line Tools`**, complete Apple's `xcode-select --install`
     prompt, then click **`Re-check`**.
   - Once Apple CLT is detected, confirm the primary action changes to
     **`Enable Native Speed`**, click it, and verify Layer 2 + Layer 1 install
     and activate without restarting the app.

#### Windows 11 (virgin Windows 11 x64 VM — no Visual Studio, no MSVC, no Rust, no MSYS2)

1. Boot a fresh Windows 11 x64 VM with Windows Defender real-time protection
   **enabled** and zero developer tools installed.
2. Extract `fn64-windows-x64.zip` and verify `fn64.exe` launches cleanly with
   zero `VCRUNTIME140.dll` / `MSVCP140.dll` missing-DLL dialogs (static CRT).
3. Run the Tier 1 script with `--virgin-vm`:
   ```powershell
   python scripts/test-zero-dev-sandbox.py --fn64 .\fn64.exe --virgin-vm
   ```
   Confirm `abi_lane: "windows-gnullvm"`, `linker: null`, and `missing_layers`
   containing `windows_gnullvm_stubs`, `layer2_toolchain`, and `layer1_engine`.
4. Confirm Instant Play runs with zero startup network calls.
5. Verify Layer 1 + Layer 2 `windows-gnullvm` installation and native `.exe`
   compilation succeed while Windows Defender real-time scanning is active (no
   transient `ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED` publish failures).

---

## 2. Windows Defender & SmartScreen Pre-Flight Validation

### Real-Time Scanner Rename-Lock Hardening

On Windows, Defender (`MsMpEng.exe`) scans freshly written `.exe` binaries and
extracted toolchain trees immediately on file close, which can briefly reject
atomic renames with `ERROR_ACCESS_DENIED` (OS error 5) or
`ERROR_SHARING_VIOLATION` (OS error 32).

Both publication paths retry transient Windows rename locks with bounded
exponential backoff (`25ms, 50ms, 100ms, 200ms, 400ms, 500ms, 500ms`; max 8
attempts, ~1.775 s ceiling) while failing immediately on non-transient I/O
errors:

- Native game executable & receipt publication: `replace_file` in
  [`crates/fn64-shell/src/aot_manager.rs`](../crates/fn64-shell/src/aot_manager.rs)
  (covers first-time publish, running-`.exe` move-aside to `.old.<pid>`, and
  rollback on failure; if both commit and rollback fail after retries, keeps
  `.old.<pid>` intact on disk and surfaces both errors plus the preserved
  backup path).
- Layer 1 engine & Layer 2 toolchain atomic directory swaps: `atomic_replace_dir`
  in [`crates/fn64-shell/src/aot_manager/installer.rs`](../crates/fn64-shell/src/aot_manager/installer.rs)
  (swaps any existing destination to a sibling backup directory outside
  `.staging/`, commits the staged tree, and rolls back on failure; if both
  commit and rollback fail after retries, leaves the sibling backup intact on
  disk across staging cleanup and surfaces both errors plus the backup path).

### Live Windows Defender Scan Commands (MSI / Windows 11 Host)

Run these commands in PowerShell on a Windows 11 host with Defender real-time
protection active and current definitions before shipping any Windows build or
Layer 1 / Layer 2 pack:

```powershell
$ErrorActionPreference = "Stop"

# 1. Confirm Defender service and real-time protection are active and signatures are current.
Get-MpComputerStatus | Select-Object AMServiceEnabled, AntivirusEnabled, RealTimeProtectionEnabled, AntivirusSignatureVersion, AntivirusSignatureLastUpdated

# 2. Scan the desktop binary, Layer 1 builder, Layer 2 toolchain, and a freshly compiled native .exe.
$mp = Join-Path $env:ProgramFiles "Windows Defender\MpCmdRun.exe"
& $mp -Scan -ScanType 3 -File (Resolve-Path ".\target\release\fn64.exe").Path
# Optional when Layer 1 / Layer 2 / native AOT cache artifacts are staged:
# & $mp -Scan -ScanType 3 -File "<data-dir>\aot-engine\<rev>\fn64-discover.exe"
# & $mp -Scan -ScanType 3 -File "<data-dir>\toolchains\rustc-1.100.0-x86_64-pc-windows-gnullvm\bin\rustc.exe"
# & $mp -Scan -ScanType 3 -File "<data-dir>\aot-cache\<sha>\fn64-<sha>.exe"

# 3. Verify zero threat detections or quarantined items were recorded during scan and sandbox soak.
Get-MpThreatDetection | Select-Object -First 10 InitialDetectionTime, ThreatID, ActionSuccess, Resources
```

Expected results:

- `MpCmdRun.exe -Scan -ScanType 3 -File <path>` exits `0` ("found no threats").
- `Get-MpThreatDetection` shows zero detections touching `fn64.exe`,
  `fn64-discover.exe`, `rustc.exe`, `rust-lld.exe`, or compiled `fn64-<sha>.exe`
  files.
- If a heuristic false positive occurs on an unsigned binary, record the exact
  `ThreatID` and `AntivirusSignatureVersion`, halt promotion, and submit the
  signed candidate to Microsoft Security Intelligence (owner-only).

### Authenticode Signing & SmartScreen Reputation Checklist (Owner-Only)

> **Owner-only release gates:** Code signing, flipping GitHub Releases from
> `draft: true` / `prerelease: true`, and publishing downloadable packs to
> `https://fn64.app` are strictly owner-only actions. Automated agent lanes
> never sign binaries or publish public releases.

- **Unsigned preview builds (`draft: true`, `prerelease: true`):**
  - Windows SmartScreen is expected to prompt **"Windows protected your PC"**
    on first run of an unsigned `fn64.exe`; testers verify `SHA256SUMS.txt`
    and choose **More info -> Run anyway** (see
    [Windows x64 preview](RELEASE-DESKTOP.md#windows-x64-preview)).
- **Public release pre-flight (owner-only once Authenticode cert / Azure Trusted Signing is active):**
  1. Sign `fn64.exe` and `fn64-discover.exe` with SHA-256 Authenticode and an
     RFC 3161 timestamp server.
  2. Verify every signed binary on Windows with
     `Get-AuthenticodeSignature <path> | Format-List Status, SignerCertificate, TimeStamperCertificate`
     (`Status: Valid`).
  3. Re-run `MpCmdRun.exe -Scan -ScanType 3` and the Tier 2 virgin Windows 11 VM
     check against the signed archive downloaded over HTTPS (Mark-of-the-Web
     present) to confirm SmartScreen reputation and zero Defender false
     positives.
  4. Promote the GitHub Release and publish Layer 1 / Layer 2 manifests to
     `fn64.app` only after all Tier 1, Tier 2, clean-IP, and Defender checks
     pass.

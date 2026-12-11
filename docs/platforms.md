# Native platform support / 平台兼容性

Evolith uses one Runtime, Genome interpreter, optimizer and model store on all
platforms. The CI matrix builds on six native runners; no WSL, Docker, MSYS2 or
user-managed VM is required to start the application.

## Platform matrix

| Platform | Architecture | Sandbox backend | Current validation status |
|---|---|---|---|
| Linux | x86_64, AArch64 | Bubblewrap + seccomp + namespaces | Existing backend; native CI required |
| Windows | x64, ARM64 | Less Privileged AppContainer + Job Object + NTFS ACL | New backend, pending native CI security/functional validation |
| macOS | Intel, Apple Silicon | Seatbelt (`sandbox-exec`) compatibility backend | New backend, pending native CI security/functional validation |

A successful build or downloadable CI artifact is **not** release approval. All
six native execution suites and the source-free smoke jobs must pass before CI
may generate a draft pre-release. No security test is skipped on non-Linux.

## Installation

Download the archive for your OS and architecture and its `.sha256` from the
[Actions artifacts](https://github.com/100pangci/Evolith/actions) or an approved
[Release](https://github.com/100pangci/Evolith/releases). Keep its directory intact.

| Target | Archive |
|---|---|
| Linux x86_64 | `evolith-{version}-linux-x86_64.tar.gz` |
| Linux AArch64 | `evolith-{version}-linux-aarch64.tar.gz` |
| Windows x64 | `evolith-{version}-windows-x64.zip` |
| Windows ARM64 | `evolith-{version}-windows-arm64.zip` |
| macOS Intel | `evolith-{version}-macos-x86_64.tar.gz` |
| macOS Apple Silicon | `evolith-{version}-macos-aarch64.tar.gz` |

Windows (PowerShell or Windows Terminal):

```powershell
Get-FileHash .\evolith-0.1.0-windows-x64.zip -Algorithm SHA256
Expand-Archive .\evolith-0.1.0-windows-x64.zip
cd .\evolith-0.1.0-windows-x64\evolith-0.1.0-windows-x64
.\evolith.exe --version
.\evolith.exe platform
.\evolith.exe tui
```

Compare the hash against the `.sha256` file. The Windows ZIP includes the native
Python.org embeddable distribution, with a pinned SHA-256 per architecture. No
separate Python, pip, compiler or source checkout is required. The OS must support
AppContainer/LPAC and Job Objects, and workspaces must be on a filesystem that
supports Windows security descriptors. A native Git installation is required for
Git integration. Windows approval and destructive confirmation use Ctrl+Y (and
Ctrl+S for a scoped session grant) so pasted plain text cannot authorize a tool.
For source development, set `EVOLITH_SANDBOX_PYTHON` to an
absolute path to an embeddable `python.exe` of the same architecture.

macOS:

```sh
shasum -a 256 -c evolith-0.1.0-macos-aarch64.tar.gz.sha256
tar -xzf evolith-0.1.0-macos-aarch64.tar.gz
cd evolith-0.1.0-macos-aarch64
./evolith --version
./evolith platform
./evolith tui
```

macOS currently requires native Python 3.10+ and the system Seatbelt compatibility
launcher. These builds are not notarized. The current backend disallows process
creation inside the sandbox to ensure a command cannot leave descendants; shell
pipelines and compiler chains that require subprocesses are not supported by this
backend yet. `sandbox-exec` is deprecated and availability must be checked on each
new macOS version. This is not a claim that App Sandbox is a drop-in command-line
sandbox or that all macOS releases are supported.

Linux uses the existing package requirements (Python 3.10+, Bubblewrap, util-linux
and user namespaces). The Linux backend is preserved without switching to a
weaker portable implementation.

## Security and capabilities

- Linux retains the existing syscall filters, mount isolation and resource limits.
- Windows creates a per-command LPAC profile with **zero capabilities**, uses an
  explicit inherited pipe-handle list, launches the program suspended, and assigns
  it to a Job before resuming execution. The Job restricts memory, CPU time and
  process count, and terminates descendants on completion, timeout or cancellation.
  The user's live project ACL is never granted to the container. Instead the
  runtime copies a bounded regular-file workspace to an ephemeral ACL-scoped
  directory, gives the LPAC read-only or modify access, and copies authorized
  changes back only if the host snapshot is unchanged. Junctions, symlinks,
  hardlinks, file type changes and oversized snapshots are rejected. Only native
  Python, workspace executables, and explicitly named System32 executables are
  currently resolved by the sandbox. This does not yet provide a hard filesystem
  quota: post-run snapshot limits are not a disk-exhaustion defense.
- macOS uses a default-deny sandbox profile with explicitly scoped workspace,
  scratch, system libraries and Python files. No network or process fork is
  granted. The launcher applies CPU, additional virtual address-space, file size,
  descriptor and core-dump limits, and terminates the child if sampled resident
  memory exceeds 512 MiB. Darwin reserves a large virtual address range at startup,
  so this is not a hard physical-memory quota; experiments requiring such a quota
  must use a backend with that capability. No host fallback exists if the profile,
  address-space limit or memory monitoring cannot be applied.
- Both new backends run a trusted probe before executing any untrusted command:
  the probe checks permitted workspace reads, denied host reads, denied writes in
  a read-only workspace, and denied loopback network access. The macOS probe also
  checks denied fork. The optimizer independently checks the isolation boundary
  before admitting a benchmark run. Probe failures are hard errors, not scores.
- As with the original Linux backend, never put credentials or trusted configuration
  in the explicitly authorized workspace. Workspace operations assume exclusive
  access; concurrent host modification is not a security boundary.

`evolith platform` identifies the compiled backend; it does not certify the OS
can enforce it. The preflight and native security suite are the evidence. The
new backends must not be represented as fully validated before those suites pass.

## Checkpoints and experiment portability

Genome and Profile schema and model checkpoint hashes remain platform-neutral.
Old model-store data is still readable. Set `EVOLITH_STATE_DIR` to use an existing
trusted state directory. Default Windows state lives under `%LOCALAPPDATA%/evolith`;
Linux and macOS retain `$XDG_STATE_HOME/evolith` or `~/.local/state/evolith`.
Project checkpoints are bound to their actual workspace and are not portable file
permissions snapshots. Windows represents native read-only permissions rather than
POSIX executable bits. Import the model Profile on the new OS and run a fresh
Benchmark/Probe; do not combine timing, behavior fingerprints or promotion evidence
from distinct execution environments. The existing ledger identity checks still
prevent resuming incompatible Runtime binaries as if they were identical.

Experiment reports include OS, architecture, Runtime, Python and sandbox backend.
Native CI exercises the same optimizer using a deterministic local SSE fixture;
this validates the infrastructure without asserting model quality.

# Native validation and model onboarding (experimental)

This increment adds a native Rust validation path alongside the established Python
research commands. It does not reinterpret old Profiles, experiment ledgers or
checkpoints. Old experiment commands, including LLM-guided strategy candidates,
still use the original optimizer; the standalone strategy compiler, Profile
management and experiment export now run natively. Removing the remaining dependency requires compatible
migration and differential testing.

## Install and add a model

Extract a native GitHub Actions archive for your platform and verify its SHA-256
checksum. The new npm distribution job prepares seven tarballs (one launcher and
six platform-specific packages). Nothing publishes them to npm automatically.
The launcher only selects and starts the platform binary. State remains in the
OS-specific Evolith state directory or EVOLITH_STATE_DIR.

Run `evolith setup`. Choose the provider, enter the API key without terminal echo,
choose an advertised model (or manually enter its ID), and confirm context limit
and prices. The setup command makes a small streaming request only after you
confirm; this request may be billed. System credential storage is Windows Credential
Manager, macOS Keychain, and Linux Secret Service. For headless deployments use
`evolith setup --key-env DEEPSEEK_API_KEY`, or the existing model-store JSON CLI.
No credential values are stored in model configuration. Pricing and context limits
are provider-specific and must be confirmed; automatic protocol capability
discovery remains limited to model listing and streaming connection verification.

## Train and validate

```sh
evolith validate-benefit --model my-model --budget-usd 5 --mode quick
evolith validate-benefit --model my-model --budget-usd 5 --mode standard --repeats 3
evolith prepare-benchmark ./pilot
evolith validate-benefit --model my-model --budget-usd 5 --suite ./pilot/research-pilot.json
```

The default live run fetches the bundled, pinned real-repository pilot on first use.
Git and Python are project/evaluator toolchain dependencies for this pilot;
the new orchestration and statistics themselves do not invoke Python or a second
Evolith process. The current Windows and macOS command sandboxes still require
a compatible Python runtime. No sandbox is bypassed to make a benchmark run.

In the TUI, select a model and enter `/validate-benefit 5 quick`; an optional
manifest path is accepted after the mode. The operation runs in a background
process and returns the JSON report. `/benefit-results` retrieves the latest
report. Existing training dashboard and rollback operations remain available.

### Method

- Pin model configuration, checkpoint, suite content hash, thresholds, budget,
  mode and repeat count. Use disjoint project labels across train, validation,
  promotion and final holdout.
- Probe, compare the default Genome against a prompt-only change and native
  candidate mutations, stop after stagnation, and check the selected candidate on
  validation tasks. Freeze it before promotion and holdout. No model is required
  to adopt a new Genome.
- Use a fresh workspace per trial; trusted acceptance scripts and expected
  outputs stay outside the model workspace. Read-only, native sandbox execution
  and a host-side output comparison determine acceptance. Architecture checks
  reject unauthorized changes. The pilot consists of five new feature tasks in
  four genuine repositories; it is not a broad historical-bug benchmark.
- Alternate arm order by task/repeat to reduce order effects; compare paired
  project averages using bounded Hoeffding intervals (joint success/cost
  error control). Repeats of the same project do not constitute independent
  samples. The pilot is intentionally too small for a strong conclusion.
- The default minimum success improvement is 5 percentage points, minimum
  estimated cost savings is 15%, and noninferiority margin is 2 points. Reports
  separate significant improvement, efficiency improvement, regression,
  absence of meaningful benefit, and insufficient/incompatible evidence.
  This is a conservative interval, not a claim that the pilot represents all
  real-world programming tasks.
- Only provider-reported input/output/cache metrics count as measured.
  Unreported usage is conservatively reserved and blocks statistical claims.
  Cache hit rate is null when a provider does not disclose cache counts.
  Time-to-first-content includes network time; omitted-context-message count is
  a diagnostic, not a token-level rebuild cost estimate.
- Reserve the maximum modeled per-trial token cost in SQLite before sending
  requests. Half the budget is reserved for promotion/holdout; never reuse
  reservations after a crash without known results. A provider over-reporting
  its declared context/output bounds stops the experiment. Prices are estimates,
  not a guarantee against provider billing errors.
- Resume with `--resume RUN_ID` and the original model and USD budget. The
  frozen plan and suite are reused. Completed trials are reused from SQLite.
  Interrupted in-flight records remain charged and can cause an inconclusive
  result rather than spending the same money twice.
- Candidate saving is manual activation only, after real-source promotion and
  final evidence both meet thresholds. Deterministic test service results and
  inline fixture suites are explicitly development-only. OpenCode and DSH
  have no validated common-protocol adapter yet; no ranking is fabricated.

## Remaining work and platform status

CI run [48854960962](https://github.com/100pangci/Evolith/actions/runs/48854960962)
passed Linux x86_64 and AArch64. Windows LPAC preflight still fails on x64 and
ARM64 (x64 reported access denied 0xc0000022); macOS ARM failed with SIGABRT.
The earlier macOS Intel run also failed its preflight. The current sandbox
continues to fail closed: no fallback to unsandboxed execution or skipped tests.
Non-Linux release readiness remains blocked by native security validation.

The native path is not yet a full replacement for the Python optimizer: legacy frontier and advanced optimizer orchestration, including its internal
LLM-guided strategy candidate path, are unchanged. Standalone strategy, Profile
management, and archive export are native. The pilot lacks long-running tasks, build-system and
large-repository coverage, and external harness comparisons. Do not interpret
a pilot report as a decision to abandon the project.

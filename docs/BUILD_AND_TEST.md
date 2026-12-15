# Build and test execution

Status date: **2026-09-14**. Supports SHIP_PLAN G1 native behavior and G3
protected-update qualification; this policy does not close either gate.

## Owner decision and current facts

| Item | Evidence / decision |
|---|---|
| Repository | `raydocs/tono` is **public** again by explicit owner decision; API and anonymous browser access verified on 2026-09-14. |
| Routine CI | GitHub-hosted `macos-26`, `windows-2025`, and `ubuntu-24.04` for portable/web jobs. Existing workflows retain these labels. |
| MacBook | Editing, review, fixtures, focused frontend/Worker checks and downloaded candidates; no default native compilation. |
| Mac Studio / Windows machine | Native acceptance devices, not required CI workers. Mac Studio's residential-exit role is retired. |
| Self-hosted runners | Not required or registered by this change. No home-machine dispatcher or connectivity workflow is introduced. |
| Retired controller | `raydocs/tono-build` remains private, archived, and Actions-disabled; do not register or dispatch there. |
| Publication safeguards | The earlier 2026-09-14 API readback showed main unprotected and no required-reviewer rules in release environments. This does not establish current enforcement or prove visibility caused it. Customer publication follows the conditions in [AGENTS.md](../AGENTS.md). |

This decision supersedes the earlier same-day proposal to register both home
machines directly to private Tono. Do not follow that obsolete onboarding
proposal or machine addresses in an [archived handoff](archive/README.md).

## Generic Android verification

`apps/android` is an internal test client (minSdk 29, targetSdk 36), not a signed customer release.
Its separate [`android-ci`](../.github/workflows/android-ci.yml) runs routing/mobile JVM tests, lint,
debug APK builds and API 34 device shards. It is not called by `ci-gate`; a green `ci-gate` alone
does **not** verify Android. The iOS and Android routing-generator `--check` commands do run in `ci-gate`'s changes job, so a desktop-only edit cannot drift those copies. That check is not the Android emulator job. This documents the existing gate, not a change to release policy.

For platform-permission and lifecycle changes, push an exact SHA on a `wip/` ref and use the
`devin-cloud` workflow on Linux KVM. Do not install an Android SDK/emulator on the editing Mac.
Run the affected instrumentation method on API 29 and 30 (the legacy `requestNetwork` path)
and API 34 (the modern callback control), keeping the APK hashes, merged manifest, device API,
test count and raw result. `NetworkMonitorDeviceTest#registersAndObservesThePhysicalUplink`
must report one executed test; an `adb` exit code of zero alone is not a pass.
These targeted cloud checks do not expand the permanent API 34 CI matrix or qualify API 31–33/35–36.
Real phone handoffs, always-on/lockdown, background restrictions and signed updates need their own
evidence; see [Android's verification limits](../apps/android/README.md).

## Execution lanes

| Lane | Host | Boundary |
|---|---|---|
| Edit / review | MacBook | Git, docs, fixtures, focused frontend/Worker checks, browser review, remote logs and downloaded candidates. |
| Routine build / automated checks | GitHub-hosted runner | Source/toolchain pins and exact-SHA evidence; no implicit installer execution or customer publication. |
| Native acceptance | Recoverable Mac/Windows device | GUI, PF/WFP, DNS, crashes, install/upgrade/uninstall, adapters and sleep; separately authorized scenarios. |
| Signing / publication | Release workflows | Signed candidates (draft or prerelease, on no feed) may be built for G3 evidence. Customer publication waits for owner-recorded SHIP_PLAN G1–G3 evidence and follows [AGENTS.md](../AGENTS.md) and [RELEASE_LINES](RELEASE_LINES.md#customer-publish-g4). |

A hosted job can run native tests but does not replace installed-device
acceptance. `windows-2025` is Windows Server, not Windows 11; hosted Windows
runs with UAC disabled. Mac Studio does not prove laptop Wi-Fi/hinge/sleep
behavior. Record tested OS, architecture and scenario rather than claiming
all Mac/Windows devices are qualified.

**No silent local fallback:** `cargo check`/Clippy compile too. Tauri native
dev/build, Core builds, Swift builds and `xcodebuild` are not lightweight
checks. Do not run them on the maintainer's MacBook without a bounded
owner-approved exception. Missing remote evidence stays not run.

Windows frontend-only work can use `pnpm web:dev`; ops uses
`npm run dev:fixtures`. Install only relevant workspace dependencies.
Browser preview does not prove IPC, Service behavior or protection.
Docs-only edits require no product test suite or compiler.

**Orb dependency preparation.** `.agents/setup` installs the portable/web
prerequisites; `.agents/resume` does not install dependencies. Explicit tasks use
`.agents/setup-task kode-bridge` for the vendored IPC crate,
`.agents/setup-task windows-rust` for the four Windows Rust workspaces, or
`.agents/setup-task icon-design` for the pinned Pillow environment. Rust tasks
install the app's pinned toolchain only if missing and run `cargo fetch --locked`;
they never build or run tests, change the default toolchain, or relax lockfile
verification. Native builds still use the execution lanes above. Existing caches
are retained. Run task preparation from the repository root in a login shell.

## Rust package development

On a prepared build host, use Python 3.11+ and rustup with the toolchain in
`apps/windows/app/rust-toolchain.toml`. From the repository root:

```sh
python tooling/scripts/rust-dev.py build tono-core
python tooling/scripts/rust-dev.py test tono-core
python tooling/scripts/rust-dev.py test tono-core --cargo
```

From `apps/windows/app`, `pnpm dev:rust test tono-core` runs the same entry.
Only native Linux x86_64 glibc `tono-core` on Rust 1.99.0 defaults to Subrosa.
`tono-limiter`, `kode-bridge`, Windows, other hosts, toolchain changes and
`CARGO_BUILD_TARGET` use Cargo. `--cargo` bypasses Subrosa entirely. `--sr`
is an explicit comparison on x64 Linux glibc or Windows MSVC. A failed install,
build or test stops the command. No automatic retry hides a failure.

Both tools use the owning `Cargo.toml` and `Cargo.lock` with `--locked`.
Keep the Cargo files authoritative. Do not run `sr import`. Trial mode reports
unsupported settings; the comparison covers only default-feature dev builds
and package tests. `sr test --verify-reuse --no-capture` reruns cached passes.
Keep Tauri and service development, other packages, explicit targets, cross
builds, release packaging, full suites and required CI on their existing
Cargo/nextest paths.

First use downloads [sr 0.2.0](https://github.com/rebasedinc/subrosa/releases/tag/subrosa-v0.2.0)
with curl. OpenSSH `ssh-keygen -Y verify` checks the official Ed25519 signature
over the computed archive checksum before extraction. The entry pins the
executable digest and release revision, rechecking the digest under
`~/.cache/tono` on reuse. It never runs a global `sr` or modifies PATH.
The Windows archive signature is not Authenticode.

### Why only one package switched

[First run](https://github.com/raydocs/tono/actions/runs/49451956193) and
[two Linux repeats](https://github.com/raydocs/tono/actions/runs/49452377522):
seconds, Cargo / sr, x64 GitHub runners, Rust 1.99.0 after `cargo fetch --locked`.
Linux core and bridge show per-tool medians of three fresh jobs (sr first in
round two); other rows are single screening runs. A slower phase blocks the
default. Times exclude CLI installation. The edit added a function and a test
in the disposable checkout. A second detached worktree built unchanged HEAD.

| Host / package | Cold | Warm | Edit | Second tree | Test | Retest | Matching passes incl. probe |
|---|---:|---:|---:|---:|---:|---:|---:|
| Ubuntu 24.04 core | 11.966 / 11.814 | .045 / .022 | 2.986 / 2.951 | 12.071 / .091 | 12.371 / 9.290 | 3.584 / 2.814 | 407 |
| Ubuntu 24.04 bridge | 14.715 / 15.185 | .090 / .109 | 1.176 / 1.065 | 14.541 / .176 | 19.714 / 21.638 | 1.297 / 1.149 | 26 |
| Ubuntu 24.04 limiter | .164 / 9.584 | .124 / .058 | .146 / .048 | .157 / .738 | .686 / .352 | .145 / .066 | 8 |
| Windows 2025 core | 21.812 / 43.844 | .110 / .062 | 4.781 / 4.828 | 20.985 / .250 | 15.359 / 16.016 | 4.656 / 4.672 | 380 |
| Windows 2025 bridge | 25.547 / 50.063 | .156 / .062 | 1.672 / 1.656 | 25.094 / .328 | 32.719 / 48.469 | 1.500 / 1.250 | 30 |
| Windows 2025 limiter | .328 / 10.391 | .219 / .140 | .297 / .172 | .328 / 1.328 | 2.969 / 2.219 | .265 / .188 | 8 |

Both Linux repeats restored the original source and matched all 406 core and
25 bridge passing test names. Individual runs vary: the first Linux core warm
build took .072 / .142 seconds. The median does not guarantee every run wins.

## Reproducible hosted CI, not floating OS upgrades

`macos-latest` and `windows-latest` migrate to newer GitHub images over time.
Use the current fixed OS labels and review major-version upgrades separately.
Fixed OS labels still receive software updates: retain checked-in Rust/Go/Node
pins and inspect/select the Xcode/SDK version required by the workflow. The
macOS app currently needs the macOS 26 SDK.

1. Record the exact source SHA; remote main cannot verify uncommitted edits.
2. Push intended changes on a review branch only when authorized; do not add
   another agent's dirty files or broaden artifact scope.
3. The required status check is `ci-gate`. It runs on every pull request and
   on `merge_group`, and calls the path-filtered workflows. Dispatch `ci-gate`
   when that check is missing. macOS and Windows CI still support manual
   dispatch on an authorized remote ref; dispatching them on a pull request as
   well as `ci-gate` runs the heavy jobs twice.
4. Verify each run's head SHA, event, workflow and jobs. A branch can advance
   while queued; distinguish a PR merge SHA from its source head.
5. Download only needed artifacts/logs. Ordinary CI does not necessarily
   produce an installable app; candidate/release workflows are separate.

```sh
git status --short
git rev-parse HEAD
gh run list --repo raydocs/tono --commit <tested-sha> --limit 20
gh run view <run-id> --repo raydocs/tono \
  --json headSha,event,workflowName,status,conclusion,jobs
gh run view <run-id> --repo raydocs/tono --log-failed
```

Skipped jobs, compiled-out tests and zero-test runs are not qualification.
GitHub standard hosted runner usage is free for public repositories; larger
runners are paid. Manage artifact/cache retention and do not infer that every
GitHub-hosted resource is free.

### Which workflow must be green for a PR

The required status check is `ci-gate` (`.github/workflows/ci-gate.yml`), green on the exact head SHA
(`gh pr view N --json headRefOid,statusCheckRollup`). It is the only required check. `ci-gate` calls a
workflow below when a touched path matches that workflow's list, and passes when each such job succeeded
or was skipped because its paths were not touched. A missing `ci-gate` run is not green. The lists are
the workflows' `push` path filters (connect-bench keeps its list in `tooling/scripts/ci-gate-changes.mjs`).
Those `push` triggers, except `ios-ci.yml`, run on `main`, `release/macos`, and `release/windows`
only, so a pull-request branch does not start the same jobs a second time. In short:

| Touched paths | Called workflow |
|---|---|
| `apps/macos/**`, `tooling/scripts/**` | `macos-ci.yml` |
| `apps/windows/**` (and the update-contract fixtures it lists) | `windows-ci.yml` |
| `services/**`, `ops-panel/**` (and the tooling scripts and `screenshots-nightly.yml` it lists) | `services-ci.yml` |
| `tooling/scripts/sing-box/**`, `tooling/scripts/build-sing-box.sh` | `sing-box-alpha9-check.yml` |
| `tooling/perf/connect-bench/**` (and the dial files it lists) | `connect-bench.yml` |
| `apps/ios/**` | `ios-ci.yml` Linux routing job only (`apple: false`). The macos-26 job stays on push to `main` and `feat/ios-**`, and on `workflow_dispatch`. |

`ios-ci.yml` also pushes on `feat/ios-**`, so a pull request from that branch runs the Linux job twice (the push, and ci-gate). The macos-26 job does not run from ci-gate. The other push triggers above stay on `main`, `release/macos`, and `release/windows` only.

Docs-only means every touched path is `*.md` or under `docs/`, none is under `.agents/` or `.claude/`,
and no filter above matches it. `ci-gate` still runs and passes with those jobs skipped; that skip is
not qualification of a tree the PR did not touch. A `*.md` that a filter matches (for example under
`apps/` or `services/`) needs that workflow. Non-docs paths no filter covers (for example
`.agents/`, `.claude/`, release or promote workflows) need no called workflow; apply
the risk-based review rules in [AGENTS.md](../AGENTS.md#finish-the-work-owner-decisions),
not an automatic dual-vendor review for every uncovered path. Changes to routing/review policy,
credentials/permissions or release trust still require independent review before merge/deploy.
Dispatching a promote workflow to "get a check"
publishes; never do it for that.

**Screenshot tests are not in the PR gate** (owner decision D9-A, 2026-10-10).
`screenshots-nightly.yml` runs them on `main` every night (and by
`workflow_dispatch`): the four whole-window `MacSeaPolishRenderTests` captures
plus their Chinese pass, which `macos-ci.yml` skips, and the ops-console
Playwright pixel comparisons, which `services-ci.yml` ignores
(`--ignore-snapshots`), against the macOS baselines on `macos-26`. Windows CI has
no screenshot test. A failed nightly is red and opens or comments on the issue
"Screenshots nightly is failing". `MacUsabilityRenderTests` stay in the PR gate
(they assert labels, identifiers and opacity), and `macos-release.yml` still runs
the whole XCTest target. `tooling/scripts/tests/screenshot-nightly-split.test.mjs`
keeps the skip and nightly lists equal.

**Re-recording ops-console baselines.** Record them on the nightly's own `macos-26`
image, not on a laptop: `gh workflow run screenshots-nightly.yml --ref <branch> -f update_baselines=true`.
Only the ops-console job runs. It re-records the baselines that differ, adds missing ones and
uploads `e2e/__screenshots__` as `ops-console-baselines-<sha>`; check the images and commit them
on that branch. A PR that touches `services/ops-console/src/**` without touching the baselines
gets a warning from `ops-console-baseline-reminder.yml`. That workflow is not part of `ci-gate`
and never fails.

**Build caches.** The three Cargo jobs in `windows-ci.yml` restore a cache keyed
on the runner's `rustc -vV`, the lockfiles and the pinned toolchain file, and
write `Cargo cache (<job>): hit|miss` to the job summary and as a notice. Only
a push to `main` saves an entry, so pull requests and the merge queue read
main's cache and never write one; the first PR after a lockfile or runner Rust
change compiles cold. macOS CI has no Swift build cache and its summary says
so: the Xcode project has no SwiftPM dependencies, Xcode's incremental build
compares timestamps that a fresh checkout resets, the build job's Release
product can feed the paired unsigned candidate, and the privileged helper is
always compiled from source.

## Public repository and privileged boundaries

- No persistent home runner registration is part of this plan. A future
  exception needs an explicit owner decision and a separate trust review.
- Public PR code must not acquire signing credentials or a persistent machine's
  local/network privileges. Do not execute PR source in a privileged
  `pull_request_target` workflow.
- Keep workflow token permissions minimal. Check release environment admission,
  reviewers and branch restrictions before signing or promotion; visibility
  alone is not a security boundary.
- The Windows candidate-install smoke intentionally rejects persistent/local
  workers. Preserve that disposable-host guard; use the separately reviewed
  [Windows acceptance path](WINDOWS_0_0_72_DEVICE_ACCEPTANCE.md) for real devices.
- System tests need out-of-band recovery and pre/post-state evidence. Restore
  PF/WFP, DNS, proxies, services and adapters; do not treat cleanup as release
  acceptance or run disruptive checks on an active customer connection.
- #171 endpoint fault injection and #26 installed-update replay stay open until
  their actual evidence is accepted under [SHIP_PLAN](SHIP_PLAN.md).

## Disk and evidence lifecycle

- Prefer hosted builds to new `/tmp/tono-*` native build trees on MacBook.
  Only download the candidate/logs needed for the current review.
- Cache keys include OS, architecture, toolchain, workspace and relevant
  lockfiles/configuration. Separate trusted/untrusted producers and
  signed/unsigned artifacts.
- Evict only inactive caches with a measured whitelist. Preserve dirty
  worktrees, unpushed commits, local configuration and unresolved evidence.
  Never blanket-clean `/tmp/tono*` or a running job's target.
- Keep candidate manifests and ship-gate evidence outside disposable caches;
  redact logs before attaching them to this public repository.
- Toolchain/Xcode removal is a separate owner decision, not cache cleanup.

## Official references

- [Runner images and latest migration](https://github.com/actions/runner-images)
- [Hosted runner environments and privileges](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)
- [Actions billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions)
- [Self-hosted runner security](https://docs.github.com/en/actions/reference/security/secure-use#hardening-for-self-hosted-runners)

README is the entry point; this guide owns execution policy. Archived reports
retain historical evidence with superseding notices. Production deployment and
customer update-channel promotion follow the conditions in [AGENTS.md](../AGENTS.md).

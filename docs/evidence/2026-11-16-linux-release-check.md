# Linux build and target loader evidence

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。二进制与装载器身份，供复核部署和回滚环境。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

Source: `0e17025f6c067d1fceb894925a70e5422197e45e` (independent `git clone --no-hardlinks`, detached, clean before/after build). This is State21 / Release8 source, not subsequent working-tree changes.

Built at: `2026-11-17T01:38:27Z`. Actual total wall time: 444.78 seconds; main binary 3m24s, offline binary 3m56s. Build succeeded; main emitted four existing dead-code warnings.

Release identity: `b7150a836375c306a48a7c40e447ed6e837e4f03a5493d2abc8ff796f756a65f`.
Local release directory: `/private/tmp/mm-linux-releases/b7150a836375c306a48a7c40e447ed6e837e4f03a5493d2abc8ff796f756a65f`.
Remote isolated directory: `/tmp/mm-release-check-b7150a83-dq7xaSVr/b7150a836375c306a48a7c40e447ed6e837e4f03a5493d2abc8ff796f756a65f`.
No install, current switch, service restart or account/trading execution performed.

## Build

Pinned Rust 1.99.1 (58cf8f9c3 2026-10-13), isolated target standard library, cargo-zigbuild 0.24.1, Zig 0.16.0, target `x86_64-unknown-linux-gnu.2.39`.
Manifest target remains standard `x86_64-unknown-linux-gnu`.
Cargo `--locked --offline --release` for both binaries; second uses `--no-default-features --features offline-tools`.
Temporary tool/cache roots under `/private/tmp/mm-linux-build-tools`; global defaults unchanged.

Cargo.lock SHA256: `0c3a11cf9d3a19576fee3b392e33ae873d6ab1bcf6faf7d29e04ee4cc5939d47`.

| Binary | SHA256 | bytes |
| --- | --- | ---: |
| exchange-connectors | `c87ef8057d6e0d7cc9d745d181d074c16a89e9ac773761d647e463be458c81de` | 78671560 |
| exchange-offline | `b97f8805780f495ce446d0ddf307e47fc645148bed2d35fdb916a1cd03d4ca86` | 96191696 |

## Checks actually performed

- Real ELF inspection using pinned llvm-readobj: x86_64, loader `/lib64/ld-linux-x86-64.so.2`, shared dependencies `libc.so.6`, `libm.so.6`, maximum required GLIBC_2.39 for both binaries. Complete requirements in immutable `abi.json`.
- Production manifest verified locally after packaging and on target Linux, including complete inventory, hashes, source identity and ELF machine.
- Target `getconf GNU_LIBC_VERSION` returns glibc 2.39; loader plus both required libraries exist and are in ldconfig inventory.
- At 2026-11-17 01:42:15 UTC, both staged binaries ran `--help` under `env -i PATH=/usr/bin:/bin LANG=C timeout 15` and exited 0. Source audit confirms parse/help exits before network, config, credential or service operations.
- Both `--version` commands returned exit 2 (`unexpected argument`); this source does not implement version flag. That result is not runtime failure.
- Target current remains old release `348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba`; old Shadow active/running, restart counter 8.
- Name-only stable snapshot discovery under `/tmp`, `/var/tmp`, `/var/lib/mm` maxdepth3 found no matching snapshot/audit/verify directory. No live WAL verification or snapshot copy was attempted.

## Evidence files

- `/private/tmp/mm-linux-build-0e17025f6c06.log`
- `/private/tmp/mm-linux-target-libraries-0e17025f6c06.log`
- `/private/tmp/mm-linux-target-execution-0e17025f6c06.log`
- `/private/tmp/mm-linux-target-snapshot-inventory-0e17025f6c06.log`
- `/private/tmp/mm-linux-release-b7150a83.tar.gz`

## Limits and next work

The immutable package records `model_release_sha256=null` and build-time `target_execution_verified=false`; the subsequent target CLI-load evidence is kept separately, never mutating the release identity. It proves loading and argument parsing only, not full Shadow, model qualification, causal-state migration, real protection, venue trading or economic performance.

`Engine::verify_offline` uses read-only readers and skips rather than writes torn tails, but may replay every checkpoint to the chain head. Use a stable bounded snapshot for future verification. The active rotating WAL is unsuitable for a consistent multi-pass audit and can create unnecessary host load. Version mismatch must remain an explicit refusal; do not rewrite old checkpoints to appear accepted.

Source inspection discovered run_offline allowlist omitted ExportActionEvidence and LearningReport while exposing both in command definitions; root notified to repair in subsequent source commit. This package is not claimed to contain that pending fix.


## Updated source 84dcc9b: State22 / Release9 / Joint3

The independent clone was fetched and detached at clean commit `84dcc9b0813eb115edcdcf2b2089af2876a822bb`. Its directory name still contains the earlier commit prefix, but the build manifest and before/after clean-tree checks bind this new commit. This source includes State22, Release9, Joint3, builder-v7, terminal REST reconciliation, actual-attempt timing, and the shared offline-command classifier fixing the omissions identified above.

- Built at `2026-11-17T01:52:22Z` with the same pinned isolated Rust/Zig toolchain and unchanged Cargo.lock identity.
- Actual wall time: **439.04 seconds** (main 3m02s; offline 4m13s). Four existing main-build dead-code warnings; no build errors.
- Release SHA: `8ccc6ad99365b3e5921d28de9b4634cc0eb3d3b4e0b023574e2e7aee1eafe677`.
- Local directory: `/private/tmp/mm-linux-releases/8ccc6ad99365b3e5921d28de9b4634cc0eb3d3b4e0b023574e2e7aee1eafe677`.
- Remote isolated directory: `/tmp/mm-release-check-b7150a83-dq7xaSVr/8ccc6ad99365b3e5921d28de9b4634cc0eb3d3b4e0b023574e2e7aee1eafe677`.

| Binary | SHA-256 | bytes |
| --- | --- | ---: |
| exchange-connectors | `5c9c772c6ddec5e675ca27c2fc8541a716bcf314029d18769f8a652eb09eae14` | 78784760 |
| exchange-offline | `16828b55e75633192c1df927130cb1072fe87a3bb5c25fad8c933d283a94895d` | 96351000 |

Both actual ELF files passed the pinned llvm-readobj ABI checks: x86_64, `/lib64/ld-linux-x86-64.so.2`, `libc.so.6` and `libm.so.6`, maximum required GLIBC_2.39. Local packaging and target Linux production-manifest checks passed. On target at **2026-11-17 01:54:14 UTC**, both binaries executed `--help` under `env -i PATH=/usr/bin:/bin LANG=C timeout 15` and exited 0. The source was audited again: help parsing precedes runtime/config/network operations.

Target `current` remained `348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba`; Shadow remained active/running, NRestarts=8. No package installation, service switch/restart, model activation, account access or orders occurred. The new immutable package still records `model_release_sha256=null` and build-time `target_execution_verified=false`; this later CLI-loading evidence is separate and does not claim full Shadow or real protection acceptance.

Evidence:

- `/private/tmp/mm-linux-build-84dcc9b0813e.log`
- `/private/tmp/mm-linux-target-execution-84dcc9b0813e.log`
- `/private/tmp/mm-linux-release-8ccc6ad9.tar.gz`
- New release `manifest.json`, `abi.json`, `build-provenance.json`.

## Read-only bounded WAL snapshot assessment

A later owner-authorized metadata audit used noninteractive sudo because the service state directory denies ordinary ubuntu reads. The earlier unprivileged name-only search is therefore not proof that no snapshot exists anywhere. No credential files or checkpoint state bodies were read. Only names/sizes/inodes and bounded checkpoint/segment headers were inspected.

Observed Core files at the metadata sample: base `core.wal`, two checkpoint files, retained segments 273–275; 218,921,214 bytes total. Archive contained 272 segments, totaling 18,253,396,741 bytes. These sizes are observations of a moving directory, not a consistent snapshot.

| Checkpoint sequence | Header state_version | State bytes |
| ---: | ---: | ---: |
| 16818770 | 15 | 170969 |
| 16880100 | 15 | 181002 |

Retained segment first sequences were 16775116 (273), 16836424 (274), 16897846 (275). Thus the latest observed checkpoint lies inside segment 274, before the active segment 275. New State22 cannot directly load these State15 checkpoints. This is an explicit schema incompatibility, not verified corruption and not a successful migration.

A possible bounded audit cut is base + an immutable checkpoint + a contiguous set of sealed segments through a successor-anchored boundary, excluding the active segment. For the observed layout, checkpoint 16880100 with base and sealed 273–274 would be about 201 MB. Obtaining this safely requires opening and retaining source descriptors before retention/archival moves, recording inode/size/hash identities, confirming successor header anchors the sealed end, and validating the copied bytes/hash chain before claiming a snapshot. The source `Journal::rotate` commits the previous segment before durably publishing its successor; checkpoints use durable temporary-write/rename. No snapshot operation was performed in this audit, and no filesystem/control snapshot API was found in the inspected current control interface.

Even a valid bounded old-state snapshot cannot prove new-version resumability: State15 is rejected by State22 and archived history is missing from that bounded cut. A full-history rebuild would involve at least the observed 18.3 GB archive plus retained data and requires a separately bounded resource plan and exact event-schema compatibility review. Do not rewrite old checkpoint headers or discard actual state to manufacture acceptance. Preserve the old release and evidence while migration remains unverified.


## Updated source a5b1686: State23 / Release10 / reusable belief policy family

A clean independent checkout was detached at `a5b16861386cf20fb267ef496309a934820e0322` and built with the same isolated Rust 1.99.1 / cargo-zigbuild 0.24.1 / Zig 0.16.0 setup. Both Cargo commands retained `--locked --offline --release`; the offline binary additionally used `--no-default-features --features offline-tools`. Cargo.lock SHA remains `0c3a11cf9d3a19576fee3b392e33ae873d6ab1bcf6faf7d29e04ee4cc5939d47`. The source tree remained clean after packaging.

- Built at `2026-11-17T02:26:13Z`.
- Total actual wall time **434.07 seconds**: main 3m13s, offline 3m57s.
- Release SHA: `6f1d704fae2cc2a1f1a33bcebab7abc8e8548b2d8d4a4c7d24d334aa84e1cdd7`.
- Local directory: `/private/tmp/mm-linux-releases/6f1d704fae2cc2a1f1a33bcebab7abc8e8548b2d8d4a4c7d24d334aa84e1cdd7`.
- Remote isolated directory: `/tmp/mm-release-check-b7150a83-dq7xaSVr/6f1d704fae2cc2a1f1a33bcebab7abc8e8548b2d8d4a4c7d24d334aa84e1cdd7`.

| Binary | SHA-256 | bytes |
| --- | --- | ---: |
| exchange-connectors | `5d3b9e15bb7e870756fffd7abdaefa7cc98f2c333cdf20f41137237902078e9e` | 80119136 |
| exchange-offline | `fc35a57e4cdec94d3244d94b90de761e141781bf1a308903ebc3391cf03dd7a2` | 97781192 |

The main build's mm-core dependency, compiled without its default offline-model-tools feature, emitted exactly three dead-code warnings: `PreparedOutcome` (`joint/qvi.rs:2616`), `PreparedIntervention` (`joint/qvi.rs:2626`), and `JointTailValues::Build` (`joint/qvi_runtime.rs:1064`). The offline binary build emitted no warnings. These are the actual build results, not a warning-free claim.

Both binary ELF/ABI inspections passed: x86_64, loader `/lib64/ld-linux-x86-64.so.2`, shared libraries `libc.so.6` and `libm.so.6`, maximum required GLIBC_2.39. The packaged source identity and complete inventory passed local production-manifest verification and the same verification on target.

At **2026-11-17 02:28:33 UTC**, both target binaries executed `--help` using `env -i PATH=/usr/bin:/bin LANG=C timeout 15` and exited 0. The new source was audited before execution: argument parsing/help exits before runtime, file/config or network operations. Target `current` still named old release `348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba`; Shadow remained active/running with NRestarts=8. No install, current switch, service restart, account access or order execution occurred.

The package has `model_release_sha256=null`. Its build-time `target_execution_verified=false` remains unchanged inside the immutable package; this later help-only loading evidence does not establish complete Shadow, model qualification, state migration, protection or economic acceptance. The earlier observed target State15 checkpoints are also incompatible with State23; no checkpoint rewrite or migration is implied by this build.

Evidence files:

- `/private/tmp/mm-linux-build-a5b16861386c.log`
- `/private/tmp/mm-linux-target-execution-a5b16861386c.log`
- `/private/tmp/mm-linux-release-6f1d704f.tar.gz`
- Release directory `manifest.json`, `abi.json`, `build-provenance.json`.

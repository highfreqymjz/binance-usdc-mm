# Linux build and target loader evidence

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

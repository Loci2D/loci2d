# Static Replay Fixtures (`tests/fixtures/`)

These binary `.loci` samples are immutable regression references used by `tests/replay_schema_and_record_test.rs` and `tests/replay_v2_reader_test.rs` (ADR-0024).

`synthetic_v1_control.loci` is frozen as the exact output of the historical v1 `ReplayRecorder` at commit `b89909b628399118b9938a96e907c48e0c1a1496` (before the default writer switched to v2 in `6f2b07a`). Do not simulate v1 by mutating the version field of a v2 recording.

## Reference Checksums

| File | Format Version | Verified Checkpoints | Origin | SHA-256 |
|---|---|---|---|---|
| `synthetic_v1_control.loci` | 1 | 2 | Historical v1 `ReplayRecorder` (`b89909b628399118b9938a96e907c48e0c1a1496`) | `4bcc17a049cbafffade7388bb9ceace66a38f4b57c4040e7d5b8ab8d7b451899` |
| `synthetic_v2_no_events.loci` | 2 | 2 | Independent `ReplayFile`/Prost encoding (seed 42, timestamp 0) | `54961c8c3828af3c6b2a738895c735f31d550c0173705e880dc550a2d3f94ca7` |
| `synthetic_v2_stop_movement.loci` | 2 | 3 | Independent `ReplayFile`/Prost encoding with manual `StopMovement` at tick 1 | `12c0e92f1d4ca08d6d10a6abfd59657bd3bc5e3648e57bb32cf7815a870e1c9c` |

> **Note:** If PR #81 is integrated by squash merge, verify that commit `b89909b628399118b9938a96e907c48e0c1a1496` remains reachable (e.g., via tag or preserved branch) before deleting the source branch.

## Reproducing and Comparing the v2 Fixtures (Current Branch)

The default test suite runs `reproduce_and_compare_v2_static_fixtures`, which builds both v2 samples in memory directly with `ReplayFile` and Prost (without depending on `ReplayRecorder::new`) and compares them byte-for-byte against the committed files without overwriting them:

```sh
cargo test --locked --test replay_schema_and_record_test -- --exact reproduce_and_compare_v2_static_fixtures
```

To export copies of the generated v2 samples for manual inspection, pass an explicit directory **outside** `tests/fixtures/`:

```sh
LOCI_EXPORT_V2_FIXTURES_DIR=/tmp/v2_fixtures_out \
  cargo test --locked --test replay_schema_and_record_test -- --exact reproduce_and_compare_v2_static_fixtures
```

## Reproducing the Historical v1 Control (Manual Provenance Check)

From the repository root, extract `b89909b628399118b9938a96e907c48e0c1a1496` into a disposable temporary directory, move `tests/fixtures` aside so the old generator must recreate every file from scratch, and compare byte-for-byte:

```sh
(
  set -eu
  origem=b89909b628399118b9938a96e907c48e0c1a1496
  pasta=$(mktemp -d)
  git archive -o "$pasta/origem.tar" "$origem"
  tar -xf "$pasta/origem.tar" -C "$pasta"
  mv "$pasta/tests/fixtures" "$pasta/referencias"
  (cd "$pasta" && cargo test --locked --test replay_schema_and_record_test -- --ignored --exact generate_static_fixtures)
  for nome in synthetic_v1_control synthetic_v2_no_events synthetic_v2_stop_movement
  do
    cmp "$pasta/tests/fixtures/$nome.loci" "tests/fixtures/$nome.loci"
  done
  rm -rf "$pasta"
)
```

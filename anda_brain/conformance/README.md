# KIP Conformance Adapter

`adapter.mjs` is an **engine** adapter for the KIP 2.0 conformance runner
(`conformance/run.mjs` / `conformance/runner.mjs`: `describe / seed / harness / inspect`).
It launches a real `anda_brain` process over loopback HTTP with
`ANDA_BRAIN_CONFORMANCE_HARNESS=true` (refused on non-loopback addresses) and
records raw HTTP / KIP responses as execution evidence. No reference model from
`KIP/conformance/reference/` is imported or called.

Each fixture gets a fresh process and database so scenarios can restart the host,
verify durable postconditions, and test fault injection without touching a live
model provider or incurring external billing.

## Coverage

`describe()` queries `GET /info` and `DESCRIBE CAPABILITIES` from the running
`anda_brain` process. Default Spaces stay on minimal `memory_basic`; when a Space
enables the optional runtime capabilities (`memory_experience`, `memory_learning`,
`durable_brain_runtime`, `receiver_fencing`), `describe()` verifies and advertises
them alongside `recording_repair`, `dependency_validity`, `list_dependents`,
`capsule_export`, `capsule_import`, and `prospective_trials`.

| Suite | Scenarios | Status | Notes |
| --- | --- | --- | --- |
| `interface` | 22 (`KIP2-MIF-001` .. `KIP2-MIF-022`) | 22/22 PASS | Full Memory Interface `memory_basic` + `recording_repair` + deterministic entity & resume briefings |
| `reliability` | 17 (`KIP2-REL-001` .. `KIP2-REL-017`) | 17/17 PASS | Zero skips, including `REL-006` (`prospective_trials`), `REL-007` (`receiver_fencing`), `REL-012` (`memory_experience`), and `REL-017` (`memory_learning`) |

## Running

Build the release binary with `mcp,wiki,autonomous` so every vector finishes well
inside the KIP runner's per-step timeout:

```sh
cargo build -p anda_brain --release --features mcp,wiki,autonomous

ANDA_BRAIN_BIN="$PWD/target/release/anda_brain" \
  node ../KIP/conformance/run.mjs --suite interface --adapter "$PWD/anda_brain/conformance/adapter.mjs"

ANDA_BRAIN_BIN="$PWD/target/release/anda_brain" \
  node ../KIP/conformance/run.mjs --suite reliability --adapter "$PWD/anda_brain/conformance/adapter.mjs"
```

Or run both suites together:

```sh
KIP_ROOT="$PWD/../KIP" ANDA_BRAIN_BIN="$PWD/target/release/anda_brain" \
  node anda_brain/conformance/run-deterministic.mjs
```

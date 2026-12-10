# zkv regtest end-to-end harness

A standalone crate that runs the real `zkv` CLI binary against a **real**
Zcash backend, `zebra` in **Regtest** mode behind `lightwalletd`, and drives
it through the full database lifecycle. It is the "live" integration tier;
the offline tier lives in `cargo test --workspace` at the repo root (the
protocol/replay/snapshot/shallow unit tests).

The stack and the process-orchestration code follow zecd's regtest harness
(the Zcash-Foundation-standard approach): there is **no
`zingo-infra`/`zcash_local_net` dependency** and **no compile-time zebra
dependency**. Blocks are mined with zebrad's own **Regtest-only `generate`
RPC** (shipped since zebra 2.0.0), which runs the `getblocktemplate` ->
assemble -> `submitblock` flow *server-side* against the node's own network
parameters (PoW is disabled on Regtest, so there is no solving step). The
harness is a pure black-box driver: it works unmodified against any zebrad
release and drives `zkv` strictly as subprocesses of the built binary, so the
real sync/sign/broadcast pipeline is exercised, not library shortcuts.

## Rust version

This crate needs **Rust 1.89** or newer (std file locks, used by the datadir
lock probe). That is above the workspace's 1.88 MSRV, which is fine because
the root workspace excludes this crate: `cargo check --workspace` and the
`msrv (1.88)` CI job never build it.

## Why a separate crate

The harness lives in its **own workspace** (note the empty `[workspace]` in
`Cargo.toml`), so its e2e-only dependency tree (reqwest etc.) never touches
zkv's hard-pinned librustzcash lockfile: `cargo build` at the repo root never
sees it. It commits its **own `Cargo.lock`**; build with `--locked`.

## What runs

- `tests/regtest_unfunded.rs`: the unfunded surface. Create a regtest
  database against a live chain (`zkv init --network regtest
  --non-interactive`), the self-describing `zkvregtest1...` address (offline
  `inspect` recovers network/pool/birthday/keys), the not-initialized read
  refusal, `list`, and the non-interactive resume path. Needs only
  zebrad + lightwalletd.
- `tests/regtest_kv.rs`: the funded lifecycle, the load-bearing protocol e2e:
  1. Fund the funder (a released `zecd`) by mining its transparent coinbase,
     mature it (100 blocks), shield it with `z_shieldcoinbase`.
  2. `zkv init` (create), fund the wallet's UA from the funder, then
     the `zkv init` resume path broadcasts INIT and waits for confirmation
     while the harness mines.
  3. Data ops on chain: SET (create), SET (overwrite; the second write must
     carry a nonzero replay-protection `[seq]` on the wire), a second key,
     DEL (tombstone), `keys` globbing.
  4. `history`: the genesis INIT entry, both greeting writes, the DEL, every
     entry signature-verified, creator attribution.
  5. Roles: WRITERADD/WRITERDEL management memos targeting a second
     database's `zkvid1...` key; the registry and the revocation tombstone.
  6. A watch-only replica imported from nothing but the `zkvregtest1...`
     address converges on the same state; a duplicate import is refused.
  7. A shallow (db-less) `zkv shallow get` against the bare address agrees
     with the full replay.
  8. A batch write through the `batch_write` example: several ops in ONE
     transaction (one txid, one fee), with two writes to the same key taking
     consecutive replay versions. `write_many` has no CLI surface, and this
     harness has no `zkv` dependency, so a compiled example is how it is
     reached. Needs `$ZKV_BATCH_BIN`; skipped without it.
  9. `sync --rebuild`, admin and watch-only. A canary planted in the block
     cache proves the wipe happened (afterwards a rebuilt `data.sqlite` is
     indistinguishable from an untouched one), the root → `zec/lrz/`
     relocation is asserted on disk, and every read is compared through a
     projection that leaves out tip-relative confirmation counts.
- `tests/regtest_lock.rs`: two zkv processes on one database. zkv holds no
  lock of its own any more, so this is the node's datadir lock doing the
  serializing, and a node start *retries* for 60s rather than blocking
  forever. One process waits its turn and succeeds; one whose turn never
  comes gives up inside a two-sided time bound saying the database is in
  use; the database survives a SIGKILLed holder. Unfunded (the lock holder
  is `zkv init` on an unfunded database, whose poll loop holds one engine
  for its whole timeout), so it needs no `$ZKV_FUNDER_BIN`.
- `tests/regtest_gui.rs`: the GUI browser transport against a live chain.
  Spawns the real `zkv gui-browser`, scrapes its session token out of
  `index.html` exactly as the frontend does, and drives `/api/*`. Covers the
  token and `Host` guards, that the demo database is not auto-provisioned
  (which would mean CI dialed a public server), the auto-sync loop advancing
  with no CLI involvement, a write through the GUI read back via the CLI,
  the `ZkvError`→HTTP contract, and a GUI sync waiting out a CLI that holds
  the lock. Needs a `zkv` built with `--features gui`; skips otherwise.
- `tests/regtest_migration.rs`: a database laid down by a pre-engine binary
  (`$ZKV_OLD_BIN`), adopted in place, with every read asserted identical.

`src/lib.rs` also carries the harness's own unit tests, which need no chain
and run under `--lib`: the datadir-lock probe against a real `flock`, and
the token scrape including its refusal of an unsubstituted placeholder.

Together these cover the paths with no offline tests at all (the command
modules) plus the on-chain halves of the protocol invariants the unit tests
can only simulate.

**Adding a test:** prefer a new phase on `regtest_kv.rs` when the work needs
a funded, INITed database - that stack is already up, so the marginal cost
is the mining your writes need rather than another funding bring-up. `FundedStack::up` is there for when a genuinely separate binary is
warranted. Either way, a new binary **must** be added to the `tests` list in
`.github/workflows/regtest.yml`: it enumerates `--test` targets explicitly,
so one that is not listed silently never runs.

## Funding on regtest

Regtest can't mine a coinbase straight into a shielded note that a wallet
would scan, so the funded tests fund zkv the way the protocol allows, with a
**released `zecd` daemon** as the funding wallet (`$ZKV_FUNDER_BIN`). This is
the funder model zecd's own regtest tier uses: the daemon talks straight to
zebrad's JSON-RPC (no lightwalletd) and the harness drives it over its
Bitcoin-Core-style JSON-RPC (`Funder` in `src/lib.rs`).

1. Derive the funder's transparent address offline (`zecd derive-address`)
   and start zebra mining to it, so the funder owns every coinbase from
   genesis. No miner-swap restart.
2. Mine past **coinbase maturity** (100 blocks), then `zecd init --restore`
   (birthday 2) and start the daemon. The harness checks the daemon's first
   issued address against the offline derivation.
3. `z_shieldcoinbase`: sweep the matured coinbase into one shielded note,
   mined block by block until it confirms.
4. `z_sendmany`: pay the zkv wallet's `uregtest1...` funding UA, mine it block
   by block until it confirms, then to spendability (external receives confirm
   at the untrusted ZIP-315 depth, 10 blocks).

The funder is a *release*, pinned by digest in `regtest.yml`, so a regression
in the wallet engine zkv embeds cannot mask itself by being on both sides of a
funded test. It gets the chain's NU6.3 height as `ZECD_REGTEST_NU63_HEIGHT`
and never an NU7 height (`funder_command`); `zecd config check` vets the
`zecd.toml` the harness writes before the daemon starts.

## Running

Provide the node binaries via `$ZEBRAD_BIN` / `$LIGHTWALLETD_BIN` (in CI
they're extracted from the `zfnd/zebra` and pinned lightwalletd images) and the
funder via `$ZKV_FUNDER_BIN` (a `zecd` binary; CI extracts it from the pinned
`ghcr.io/zecrocks/zecd` image, and `cargo install zecd --version =0.9.0-rc2
--locked` builds the same release locally).
Without them the tests **skip**, so they still validate that the harness
compiles and links.

```sh
# From the repo root: the harness drives the release binary (debug Orchard
# proving is >20s per write).
# `gui` is needed by regtest_gui.rs (it drives `zkv gui-browser`); drop it and
# that one test skips itself.
cargo build --release -p zcash_zkv --bin zkv --no-default-features --features cli,gui,transparent-inputs
# The batch-write phase runs this example as a subprocess.
cargo build --release -p zcash_zkv --example batch_write --no-default-features --features cli,gui,transparent-inputs

# Compile + link; skips the live run unless the binaries are provided:
cargo test --locked --manifest-path regtest-harness/Cargo.toml -- --nocapture --test-threads=1

# Full live run:
ZKV_BIN=$PWD/target/release/zkv \
ZKV_BATCH_BIN=$PWD/target/release/examples/batch_write \
ZEBRAD_BIN=/path/to/zebrad LIGHTWALLETD_BIN=/path/to/lightwalletd \
ZKV_FUNDER_BIN=/path/to/zecd \
  cargo test --locked --manifest-path regtest-harness/Cargo.toml -- --nocapture --test-threads=1
```

Debug hooks: `ZEBRAD_STDERR=<file>` captures zebrad's logs,
`FUNDER_STDERR=<file>` the funder daemon's; the `zkv init`
poll loop's status lines stream to the test output (use `--nocapture`).

The regtest chain's activation heights (NU5/NU6 at height 1, NU6.1/NU6.2 at
height 4) are written into `zebrad.toml` by the harness and **must match**
`zkv`'s fixed regtest parameters in `crates/zkv/src/network.rs`; change them
together or signatures/branch ids diverge.

Bumping zebra: change the `zfnd/zebra` image tag in
`.github/workflows/regtest.yml`; that's it. The weekly CI cron tests both the
pinned image and `zfnd/zebra:latest` (the upstream canary).

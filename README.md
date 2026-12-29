# z:kv - A key-value database on Zcash.

Store data in signed Zcash memos. Anyone with the `zkv1…` address can read,
only authorized signers can write. Great for feature flags, price oracles, and
other small public data. It's decentralized storage on proven infrastructure.
Stop using HTTP requests for simple storage, leaking IP addresses; just use Zcash.

A database is a Unified Full Viewing Key with an embedded birthday, in one
shielded pool. Reads scan the chain with the UFVK; writes carry recoverable
secp256k1 signatures. The chain is the source of truth; everything on disk
is a rebuildable cache.

More information: <https://zec.rocks/zkv>

Alpha. For testing, not production.

CLI and GUI Builds: [Linux](https://github.com/zecrocks/zkv/releases), [macOS](https://github.com/zecrocks/zkv/releases), [Windows](https://github.com/zecrocks/zkv/releases)

**Important alpha note:** signing keys are not yet password-protected; seeds are
not meaningfully-encrypted at rest. Password-protected signing will be in an
upcoming release. Do not use the zkv alpha for anything important.

<img width="1330" alt="z:kv Browser" src="website/assets/screenshots/screenshot-1.png" />

## Run

```
# CLI only (default features)
cargo install zcash_zkv

# CLI + native desktop GUI (the `zkv gui` subcommand and `zkv-browser` binary)
cargo install zcash_zkv --features desktop

# GUI
zkv gui                  # native desktop window (needs --features desktop)
zkv gui-browser          # web UI on http://127.0.0.1:8088 (default features)

# CLI
zkv init
zkv set zec_usd 1008.33
zkv get zec_usd
```

`init` generates a seed, prints a 24-word phrase, and waits for you to fund the
printed UA before broadcasting INIT. `--non-interactive` skips the ceremony and
the funding poll. `--offline` skips sync for most commands.

New databases use the Ironwood pool. New Sapling databases are refused on
mainnet and testnet, because since NU8 no new funds can enter that pool and the
database could never pay for a write. Existing Sapling databases still open,
restore and write with the Sapling funds they hold.

Upgrading from v0.1.0: the older wallet cache does not open in this version;
nothing is lost, it is rebuilt from the chain. In the desktop app, open each
database and press "Rebuild local cache". On the command line, run
`zkv sync --rebuild --db <name>` once per database.

The crate is published as `zcash_zkv` (the bare `zkv` name on crates.io belongs
to an unrelated project); the library target and the CLI binary are both `zkv`.
To depend on the database without the CLI and web UI:

```toml
[dependencies]
zcash_zkv = { version = "0.2", default-features = false, features = ["transparent-inputs"] }
```

```rust
use zkv::db::Database;
```

State lives in `~/.zkv` on Linux (`~/Library/Application Support/zkv` on macOS,
`%APPDATA%\zkv` on Windows); override with `--data-dir` or `$ZKV_DATA`.

## CLI

```
# databases
init [name]              generate seed, create db
restore [name]           restore admin db from phrase
watch <zkv-addr> [name]  add view-only db (--standalone: keep its own scan)
list | use <name> | remove <name>

# inspect
show                     addr, funding UA, balance
address [--view-key]     zkv1… (or uview1…)
inspect <zkv-addr>       decode an address offline
balance
sync [--rebuild]         catch up; --rebuild starts the local cache over
migrate [--status]       adopt an older db into the wallet engine
fleet status | join | leave | rebuild    manage the scan watch-only dbs share

# read (auto-sync; --offline to skip)
get [key]                --output json adds who last wrote it
keys [glob]              * wildcard
history [key] [--op ...] [--order asc|desc] [--limit N | --all]

# shallow read (recent block window only; no full sync, no wallet)
shallow scan [--depth N] [--address zkv1…]
shallow get <key|glob>... [--max-depth N] [--address zkv1…]
shallow follow <key|glob>... [--depth N] [--interval S] [--address zkv1…]

# write (auto-sync; --no-sync to skip)
set <key> <value>        SET/SETL
del <key>
                         --comment <text>  sign a one-line note into the memo
                         --as <signer-db>  sign and pay as a delegated key
send <addr> <amount>     plain ZEC transfer

# roles (owner-only registry)
roles
roles owner  add|remove <pubkey>
roles writer add <pubkey> <scope> [--prefix <p>] | remove <pubkey>

# admin (owner-only)
admin config [<setting> [<value>]]  show or change the db's settings
admin batch build <writes.jsonl> --out <file> | check <file> | anchor <file> <arweave-id> | void <txid> <n>
                          many writes for one memo, in a file on Arweave
admin finalize            permanently seal the db
admin sign   <op> ...     sign a memo, print, don't broadcast
admin verify <memo>       verify signature/authorization

# gui (features: gui / desktop)
gui-browser              web UI on localhost:8088
gui                      native desktop window (--features desktop)
```

## Identifiers

Self-describing, checksummed Bech32m tokens; a mistyped character fails
validation rather than denoting something else.

- `zkv1…` — the database address: the UFVK (transparent + one shielded pool)
  plus a private-use *zkv-meta* item holding the 4-byte birthday, under a `zkv`
  HRP (`zkvtest1…`/`zkvregtest1…` off mainnet).
- `uview…` — the same viewing key under its standard HRP, so `zkv1…` relabels
  to a `uview…` that pastes into any wallet.
- `zkvid1…` — a secp256k1 public key. What the owner/writer registry keys on,
  what management memos carry, and what signatures commit to.

## Wire protocol

A **zkv address** is the UFVK under a `zkv` HRP (`zkv1…`, `zkvtest1…`,
`zkvregtest1…`): one bech32m token carrying the transparent + shielded FVK plus
the birthday as a private-use meta item. `address --view-key` relabels it to a
standard `uview1…`. The **root** signing key is derived from the UFVK's
transparent component at `m/44'/<coin>'/<account>'/0/0`; it broadcasts INIT and
becomes owner #1.

A write is a shielded output to the address-derived UA carrying a `Memo::Text`,
zero-value unless the database charges for open writes (below). Wire magic is `ZKV0`.

```
ZKV0 INIT      <zkv_addr>            root key only; first valid wins
ZKV0 SET       <key> <value>         compact form (non-empty, newline-free)
ZKV0 SETL      <key> <byte_len>      length-framed form (empty / multiline)
ZKV0 DEL       <key>
ZKV0 OWNERADD  <pubkey>              owner only; grant owner
ZKV0 OWNERDEL  <pubkey>              owner only; revoke owner (last owner kept)
ZKV0 WRITERADD <pubkey> <scope> [<prefix>]  owner only; grant/overwrite scoped writer
ZKV0 WRITERDEL <pubkey>              owner only; revoke writer
ZKV0 CONFIG    <setting> <value>     owner only; change a database setting
ZKV0 BATCH     <sha256> <len> <count> <ar://id> ...  owner only; replay a file of signed writes
ZKV0 VOID      <txid> <output_index> owner only; cancel a BATCH
ZKV0 FINALIZE                        owner only; seal db; all later writes drop
ZKV0 VERSION   <n> <flags>           owner only; gate client epoch (honor-only)
```

Each is followed by a signature line `[seq]<sig>`: the per-entity sequence as a
big-endian prefix in front of a 130-char hex (65-byte recoverable ECDSA)
signature. The signature covers
`sha256(b"ZKV0\x00<domain>\x00<op>\x00<key>\x00<value>")`.

- **Domain** binds the database's **receiver** (raw bytes of its pool's default
  shielded address, with a `main`/`test`/`regtest` tag), not the address
  string. So a corrected birthday or re-encoded UFVK keeps history valid; a
  rotated UFVK is a different, empty database. Cross-database and cross-network
  replay are impossible by construction.
- **Replay protection** folds a per-key (data ops), per-target (management
  ops), per-setting (`CONFIG`) or per-file (`BATCH`) compare-and-swap sequence into the domain. Honored within a
  bounded-forward window `current ..= current+256`: a verbatim re-broadcast
  (below the window) drops as `StaleVersion`; the forward slack keeps an
  in-flight write from stranding later ones; the bound blocks freeze-by-jump.
  Counters are tombstone-surviving, so a deleted key can't be recreated.
- **Recoverable** signatures mean the memo carries no pubkey: the reader
  recovers the signer and checks it against the on-chain registry. This is what
  lets a database have multiple writers without a pubkey field.

`SET`/`SETL` are semantically identical; the signature commits to the opcode
string, so signatures aren't interchangeable. An optional signed first-line
`#comment` may precede the header (bound via SHA-256 into the domain). Write
one with `--comment` on `set`, `del` and `sign` (`WriteOp::with_comment` in the
library); it shows in `zkv history` and in `get --output json`'s `last_write`.

**Roles.** Owners write any key and manage the registry (the last owner can't be
removed). Writers write only within their scope: `CREATE` (new key), `UPDATE`
(existing key), `DESTROY` (delete). Reads are public to any UFVK holder, so
there is no read capability. Authorization is enforced independently by every
reader via replay (no central server); the write path also pre-checks it.

**Writing as a delegated key.** A writer or second owner is another local admin
database: its root key (`zkvid1…`, from `zkv inspect`) is what an owner grants,
and `--as <that-db>` makes it sign and pay for a write to this one:

```
zkv --db registry roles writer add zkvid1… CREATE,UPDATE   # on the owner's machine
zkv --db registry set item/42 '{"v":1}' --as publisher      # on the writer's machine
```

The target can be watch-only, so the hot machine holds only a small funding
wallet's seed; losing it costs one `roles writer remove`. `--as` works on `set`,
`del`, `sign`, `roles owner|writer` and `admin finalize`; in the library it is
`Database::signing_as`.

A grant can be confined to a key prefix: `roles writer add zkvid1… CREATE,UPDATE
--prefix names/bob` lets that key write `names/bob` and anything under
`names/bob/`, but not `names/bobby` or any other key (prefixes match whole `/`
segments). Owners are never confined.

**Open writes.** An owner can let anyone write, each key only under its own
section of the database:

```
zkv admin config open_namespaces on    # anyone may write under ~<their zkvid>/
zkv admin config min_write_zat 10000   # and each such write must pay 0.0001 ZEC
zkv admin config                       # show the settings
zkv --db board set '~zkvid1…/bio' hi --as me   # a member of the public, writing
```

Readers recover the signer from the signature, so a write under `~<zkvid>/`
counts only if that key signed it. Who broadcast it does not matter. Both
settings are `off` by default, and setting either back to `off` stops it from
that point on without touching what was already written.

- **Owners keep full control**: they can write or delete any key, in anyone's
  section. Granted writers keep their grants. Neither pays the minimum for what
  their role covers.
- **The minimum payment goes to the database's own address**, i.e. to whoever
  holds its spending key, as the value of the output that carries the memo.
  `zkv set` pays it for you; `zkv admin sign` tells you how much to send. A write that
  pays less is ignored, and can be sent again with the right amount.
- A write is judged by the settings confirmed when it lands. Raising the price
  can strand a write that was already on its way at the old one.
- **Unknown settings stop everything.** A setting can change which writes count,
  so a client that meets one it does not know refuses to read or write rather
  than show state others would disagree with. `zkv admin config` still works
  there, and `off` clears any setting.

**Off-chain batches.** One memo can stand for thousands of writes. The writes are
signed one by one as usual, put in a file, and the file goes on
[Arweave](https://arweave.org); the chain carries its hash:

```
zkv admin config offchain on                          # off by default
zkv admin batch build writes.jsonl --out batch.zkv    # sign; see --help for the format
#   upload batch.zkv to Arweave as it is
zkv admin batch anchor batch.zkv <arweave-id>         # one transaction
```

Once `offchain` is on, every reader has to download each batch and replay it at
the point where its `BATCH` memo landed. Files are fetched from public Arweave
gateways during a sync (through `--connection socks5://` if you use it) and
checked against the hash, so a gateway can withhold a file but not alter one.
`ZKV_ARWEAVE_GATEWAYS` replaces the built-in list with your own, comma-separated.

What every reader enforces, so what you can count on in any database:

- **Off by default.** A `BATCH` counts only if `offchain` is on where it lands.
  Turning it `off` again stops later batches; the ones already posted stay part of
  the database, so readers still need their files, and `VOID` still works on them.
- **Only `SET`, `SETL` and `DEL` go in a file**, up to 1 MiB of them. `INIT`, roles,
  `CONFIG`, `BATCH`, `VOID`, `VERSION` and `FINALIZE` have to be memos of their own;
  a file holding one is invalid, and none of it counts. Who owns the database, and
  its settings, are therefore always readable from the chain alone.
- **Each write in a file is judged on its own**, by its own signature and sequence.
  A file may include writes other people signed; those need a grant or open writes
  as usual, but owe no minimum payment, because an owner chose to include them.
- **Files live on Arweave.** A `BATCH` without an `ar://` address is ignored. It may
  list other places too, but zkv reads only from Arweave. What identifies a file is
  its hash: one that matches is the right file wherever it came from.
- **A missing file stops the reader.** It does not guess or skip: it shows the
  database as it was just before that batch, with a warning, and refuses to write
  until it gets the file or an owner cancels the batch. A file that is there but
  does not match what its `BATCH` memo says is different: the batch counts as empty.
- **Any current owner can cancel a batch, at any time.** `zkv admin batch void
  <txid> <output_index>` makes every reader treat the batch as if it had been empty,
  for good. "Current" means an owner where the `VOID` lands: one added after the
  batch can, one who was removed cannot, not even for batches they posted. There is
  no deadline, and it works after `FINALIZE`. So a batch is as permanent as the
  owners want it to be, as any other key is; to pin a value beyond that, write it
  in a memo of its own and finalize the database.

What only the zkv client does, before it posts a batch. Other software may not, so
these are not promises about batches you read:

- `batch anchor` refuses until a gateway serves the file back, the file matches its
  hash, and Arweave has confirmed it (10 blocks, about 20 minutes). A gateway shows
  an upload well before that, and an upload can still fail. This is what makes a
  missing file unlikely in the first place; `VOID` is for when it happens anyway.
- It also signs with a current owner's key, or refuses, instead of paying for a memo
  readers would ignore.

- Shallow reads do not download batches; they warn when they pass one.

**Read.** Filter memos to the UFVK and the database's pool, drop bad signatures,
sort by `(mined_height, txid, output_index)`, replay SET/DEL into a map, but
only after the first valid INIT at the caller's confirmation depth. No INIT →
"not initialized".

## Security notes

- The seed is not yet meaningfully encrypted at rest. It is stored under the
  database directory and protected only by filesystem permissions (the files
  are created `0600` and the directory `0700` on Unix; on Windows it relies on
  the per-user `%APPDATA%` ACL). Anyone who can read the directory can recover
  the seed, so keep your data dir private and don't put it on a shared path.
  Passphrase-protected signing is planned for a future release.
- **All zkv data is visible to any UFVK holder.** No forward secrecy; sharing
  the address exposes all values and write timing, past and future. Don't store
  secrets.
- The blockchain always allows writes, zkv verifies sequence, signature,
  and the signer's authorization.

## Shallow sync (oracle reads)

A full read scans the chain from the database birthday through the wallet
stack; minutes of work when all you want is the latest `prices/zec_usd`.
`zkv shallow` reads only a recent block window instead: it streams compact
blocks straight from lightwalletd, trial-decrypts them with the address's
viewing key, fetches the few matching transactions, and verifies each memo's
signature statelessly. No wallet database, no local state mutated, and it can
run while a full sync holds the database lock.

```
# every validated update in the last ~hour (144 blocks), straight from an address
zkv shallow scan --address zkv1… --depth 144

# walk back from the tip until the key is found (a single key prints the bare value)
zkv shallow get prices/zec_usd

# print current values, then watch the tip for new ones; globs work, so this
# follows every key under prices/ as `key = value` lines
zkv shallow follow 'prices/*'
```

Key arguments to `get`/`follow` may be Redis `KEYS`-style globs (the `*`
wildcard; quote them so your shell doesn't expand them). A single exact key to
`get` prints just the value (like `zkv get`); multiple keys, a glob, or any
`follow` output is labeled `key = value`.

Shallow stays shallow: `get` searches at most `--max-depth` blocks back
(default 144 ≈ 1 hour), walking newest-first and stopping as soon as every
requested key or pattern resolves, so a recently-updated oracle key costs a
handful of transaction fetches. Raise `--max-depth` explicitly for keys
updated less often.

Works against the current database (read-only) or, with `--address`, with no
local database at all. By default it first verifies the database's **INIT
anchor** (a root-signed INIT memo near the birthday) so a never-initialized or
wrong address can't masquerade as a real database; the result is cached in the
database directory (`shallow_init.toml`, safe to delete) and `--no-verify-init`
skips it. Library consumers use `zkv::shallow::ShallowClient`
(`from_address` / `from_db`, then `scan` / `find` / `poll`).

**Shallow trust model.** Weaker than a full sync in specific, surfaced ways:

- **Values can't be forged.** Every memo's recoverable signature is verified
  against the address-derived root key; entries are marked `verified` only
  when the signer checks out.
- **No replay high-water.** A verified *old* memo re-broadcast inside the
  window can masquerade as fresh. Mitigations: chain-order last-write-wins,
  every result carries `seq` and `signer` (enforce monotonic sequence yourself
  if you need strictness), and a `SeqOrderMismatch` warning flags the
  rebroadcast tell.
- **Delegated writers show `verified: false`** (the owner/writer registry
  needs a full replay), and so do open writes; their writes never win a key.
- **Role/lifecycle changes are not applied.** OWNER*/WRITER*/CONFIG/BATCH/VOID/FINALIZE/VERSION
  memos in the window surface as warnings only.
- **lightwalletd is trusted for completeness**: it can't forge values, but it
  can omit blocks or transactions.
- Only keys updated inside the window are visible; shallow shows "the latest
  update in the window", not authoritative state.

## Library

```toml
[dependencies]
zcash_zkv = { version = "0.2", default-features = false, features = ["transparent-inputs", "default-subscriber"] }
```

```rust
use zkv::{
    db::{install_default_subscriber, Confirmations, Database, ZkvError},
    data::Network,
    remote::ConnectionArgs,
};

#[tokio::main]
async fn main() -> Result<(), ZkvError> {
    install_default_subscriber();

    // Create a new admin database (one-time; back up the phrase!).
    let (db, phrase) = Database::init_admin(
        "zec-usd-oracle",
        Network::Test,
        ConnectionArgs::default(),
    ).await?;
    eprintln!("RECOVERY PHRASE: {phrase}");
    eprintln!("Fund this address: {}", db.zkv_address()?);
    db.init().await?;  // broadcast INIT once funded

    // ...or open an existing one.
    let db = Database::open("zec-usd-oracle", ConnectionArgs::default())?;
    db.sync().await?;

    if let Some(price) = db.get("zec_usd", Confirmations::Default)? {
        println!("ZEC/USD = {price}");
    }
    let txid = db.set("zec_usd", "553.88").await?;
    eprintln!("broadcast {txid}");
    Ok(())
}
```

`Database` is sync-once: only `sync`, the tip probes, and online writes touch
the network; reads are pure-local. Errors are structured (`InsufficientFunds`,
`WatchOnly`, `NotInitialized`, `Initializing`, `Unauthorized`, …). The
`protocol` module exposes the pure primitives (address parse, sign/verify, memo
encode, `replay_with_seed`). Worked examples in `crates/zkv/examples/`:
`quickstart`, `verify_signature`, `read_value`, `set_value`, `oracle`,
`shallow_read` (db-less oracle reads via `zkv::shallow`). Run with
`cargo run -p zcash_zkv --example <name>`. Browse the full API docs locally with
`cargo doc -p zcash_zkv --no-deps --open`.

## Test

```
cargo test
```

## License

MIT OR Apache-2.0. Inherits from zcash-devtool, uses librustzcash.
Thank you to the upstream authors. zkv is written with the assistance of AI
tooling, always architected and reviewed by humans with domain expertise.

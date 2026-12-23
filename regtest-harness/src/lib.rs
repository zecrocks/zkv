//! End-to-end regtest harness for `zkv`.
//!
//! Orchestrates a `zebrad` (Regtest, PoW disabled) node with a `lightwalletd`
//! in front of it, and drives the real `zkv` CLI binary as a subprocess
//! against that stack, so the whole pipeline (lightwalletd gRPC sync, memo
//! build/sign, ZIP-317 spend, broadcast, snapshot + tail replay) is exercised
//! exactly as a user runs it. Blocks are mined with zebrad's own Regtest-only
//! `generate` RPC (zebra >= 2.0.0), which runs the template -> assemble ->
//! submit flow server-side against the node's own network parameters; the
//! harness has no zebra crate dependency and works against any zebrad release.
//!
//! Funding: regtest can't mine a coinbase straight into a shielded note, so
//! the funded tests run a second wallet as the [funder](Funder): a *released*
//! `zecd` daemon, driven over its JSON-RPC. zebra mines a transparent coinbase
//! to it, the funder shields the matured coinbase with `z_shieldcoinbase` and
//! pays the zkv wallet's funding address with `z_sendmany`. It talks straight to
//! zebrad, so funding does not go through lightwalletd.
//!
//! Binaries are supplied by the caller via `$ZEBRAD_BIN` / `$LIGHTWALLETD_BIN`
//! / `$ZKV_FUNDER_BIN` (see [`resolve_bin`]); in CI they are extracted from the
//! `zfnd/zebra` image, a pinned lightwalletd image and a digest-pinned
//! `ghcr.io/zecrocks/zecd` release image. `zkv` itself is the built release
//! binary (`$ZKV_BIN`, defaulting to the parent workspace's
//! `target/release/zkv`).
//!
//! The process-orchestration layer (zebrad/lightwalletd/funder drivers) is
//! adapted from zecd's regtest harness, which pioneered this
//! Zcash-Foundation-standard stack (zebra `generate` RPC, no zingo-infra).

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

/// Pick an unused loopback TCP port (bind `:0`, read the port, release it).
/// Racy by nature, but fine for a single-threaded test run.
pub fn pick_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

/// Resolve a required external binary from `$<env_var>`, returning `None` if
/// unset or missing so callers can skip the live test cleanly.
pub fn resolve_bin(env_var: &str) -> Option<PathBuf> {
    std::env::var(env_var)
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

// =============================== zebrad (Regtest validator) ===============================

/// Height at which NU6.1 and NU6.2 activate on our regtest chain. NU5/NU6 are
/// active from height 1; NU6.1's activation block requires ZIP-271 lockbox
/// disbursements out of the deferred pool, which only accrues once NU6 is
/// live, so NU6.1/NU6.2 activate a few blocks in, after a pool exists.
/// Must match `zkv`'s `network::Network::Regtest` activation heights
/// (`crates/zkv/src/network.rs`).
const NU6_2_ACTIVATION_HEIGHT: u32 = 4;
/// Height at which NU6.3 (Ironwood) activates on our regtest chain, emitted into
/// zebrad's config only for the Ironwood tier (see [`nu6_3_height`]). **Must**
/// match `zkv`'s `network::REGTEST_NU6_3_HEIGHT` and the funder's
/// `ZECD_REGTEST_NU63_HEIGHT` (see [`funder_command`]), or NU6.3 consensus
/// diverges. A few blocks after NU6.2, mirroring how NU6.2 trails NU6.
const NU6_3_ACTIVATION_HEIGHT: u32 = 8;

/// The NU6.3 (Ironwood) regtest activation height, or `None` for a pre-Ironwood
/// (stock zebra) run. Enabled by setting `ZKV_REGTEST_NU6_3=1` (the CI Ironwood
/// tier does this). Opt-in because stock zebra rejects the unknown `"NU6.3"`
/// activation-height key at startup, so it can only be emitted against an
/// Ironwood-capable zebra (e.g. `zfnd/zebra:6.0.0-rc.0`). An Ironwood zkv build
/// always activates NU6.3 at this height on regtest, so it agrees with the chain
/// only when this is enabled.
fn nu6_3_height() -> Option<u32> {
    match std::env::var("ZKV_REGTEST_NU6_3") {
        Ok(v) if !v.is_empty() && v != "0" => Some(NU6_3_ACTIVATION_HEIGHT),
        _ => None,
    }
}
/// ZIP-271 one-time lockbox disbursement paid in the NU6.1 activation block's
/// coinbase. A P2SH regtest address and a token amount (<= the pool accrued by
/// [`NU6_2_ACTIVATION_HEIGHT`]).
const LOCKBOX_DISBURSEMENT_ADDR: &str = "t27eWDgjFYJGVXmzrXeVjnb5J3uXDM9xH9v";
const LOCKBOX_DISBURSEMENT_ZATS: u64 = 1;

/// A throwaway transparent address used as zebra's coinbase recipient when the
/// caller doesn't need to control the coinbase (the unfunded e2e). Funded
/// flows pass the funding wallet's own address.
const DEFAULT_MINER_ADDRESS: &str = "t27eWDgjFYJGVXmzrXeVjnb5J3uXDM9xH9v";

/// A running `zebrad` Regtest node.
pub struct Zebrad {
    child: Child,
    /// JSON-RPC port (cookie auth disabled so lightwalletd can connect).
    pub rpc_port: u16,
    _dir: tempfile::TempDir,
}

/// Spawn `zebrad --config <config_path> start`. Set ZEBRAD_STDERR to a file
/// path to capture its logs (zebra logs to stdout, so route both there);
/// otherwise discard them to keep test output clean.
fn spawn_zebrad(bin: &Path, config_path: &Path) -> Result<Child> {
    let (out, err) = match std::env::var_os("ZEBRAD_STDERR") {
        Some(p) => {
            let f = std::fs::File::create(&p).context("create ZEBRAD_STDERR file")?;
            let f2 = f.try_clone().context("clone ZEBRAD_STDERR file")?;
            (Stdio::from(f), Stdio::from(f2))
        }
        None => (Stdio::null(), Stdio::null()),
    };
    let mut cmd = Command::new(bin);
    // zebrad reads `ZEBRA_*` environment variables as config overrides
    // (config-rs), and an unrelated variable like `ZEBRA_TAG` in a CI job
    // makes it exit at startup with "Configuration error: unknown field".
    // Scrub the prefix so the harness only ever configures zebrad through the
    // config file it writes.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZEBRA_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(["--config", config_path.to_str().unwrap(), "start"])
        .stdout(out)
        .stderr(err)
        .spawn()
        .with_context(|| format!("spawn zebrad ({})", bin.display()))
}

impl Zebrad {
    /// Launch `zebrad` in Regtest mode (mining to a throwaway address) and
    /// wait until its JSON-RPC answers.
    pub async fn start(bin: &Path) -> Result<Zebrad> {
        Self::start_with_miner(bin, DEFAULT_MINER_ADDRESS).await
    }

    /// Launch `zebrad` mining its coinbase to `miner_address`, so a wallet
    /// that controls that address can spend the matured coinbase (used to
    /// fund the wallet under test).
    pub async fn start_with_miner(bin: &Path, miner_address: &str) -> Result<Zebrad> {
        let dir = tempfile::tempdir().context("create zebrad dir")?;
        let rpc_port = pick_port()?;
        let net_port = pick_port()?;
        let config_path = dir.path().join("zebrad.toml");
        let cache_dir = dir.path().join("state");
        std::fs::write(
            &config_path,
            zebrad_toml(
                net_port,
                rpc_port,
                miner_address,
                &cache_dir.to_string_lossy(),
            ),
        )
        .context("write zebrad.toml")?;
        let child = spawn_zebrad(bin, &config_path)?;
        let mut zebrad = Zebrad {
            child,
            rpc_port,
            _dir: dir,
        };
        zebrad.wait_until_rpc_up().await?;
        Ok(zebrad)
    }

    fn rpc_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.rpc_port)
    }

    async fn wait_until_rpc_up(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut last_err = anyhow!("no getblocktemplate attempt completed");
        loop {
            // A dead zebrad can never become mineable; fail immediately with
            // the exit status instead of burning the whole timeout on
            // connection-refused.
            if let Ok(Some(status)) = self.child.try_wait() {
                bail!(
                    "zebrad exited during startup ({status}); \
                     set ZEBRAD_STDERR=<file> to capture its logs"
                );
            }
            // `getblocktemplate` succeeds only once zebra's RPC is up *and* it
            // considers itself synced to the chain tip (mempool active), which
            // is exactly the precondition for `generate_blocks`. On a fresh
            // node this readiness lags RPC availability by a moment, so poll
            // the template endpoint itself rather than `getblockchaininfo`.
            match zebra_rpc_call(&self.rpc_url(), "getblocktemplate", json!([])).await {
                Ok(_) => return Ok(()),
                Err(e) => last_err = e,
            }
            if Instant::now() >= deadline {
                bail!("zebrad did not become mineable within 120s; last error: {last_err:#}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Issue a raw JSON-RPC call to this zebrad (test/diagnostic helper).
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        zebra_rpc_call(&self.rpc_url(), method, params).await
    }

    /// Mine `n` blocks via zebrad's Regtest-only `generate` RPC (zebra >=
    /// 2.0.0). Server-side it runs the same `getblocktemplate` -> assemble ->
    /// `submitblock` flow zebra's own regtest tests use, against the node's
    /// own network parameters, so the harness needs no zebra crates and can't
    /// drift from the running node's consensus rules. Regtest disables PoW, so
    /// there is no solving step.
    pub async fn generate_blocks(&self, n: u32) -> Result<()> {
        let hashes = zebra_rpc_call(&self.rpc_url(), "generate", json!([n]))
            .await
            .context("generate")?;
        // `generate` returns the array of mined block hashes; a short array
        // means some block was rejected. Fail loudly so the chain can't
        // silently stop advancing.
        let mined = hashes.as_array().map(|a| a.len()).unwrap_or(0);
        if mined != n as usize {
            bail!("generate mined {mined} of {n} requested blocks: {hashes}");
        }
        Ok(())
    }

    /// The current best-chain tip height as zebra reports it.
    pub async fn tip_height(&self) -> Result<u64> {
        let info = self.rpc("getblockchaininfo", json!([])).await?;
        info.get("blocks")
            .and_then(|b| b.as_u64())
            .ok_or_else(|| anyhow!("getblockchaininfo.blocks missing: {info}"))
    }
}

impl Drop for Zebrad {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// zebrad Regtest config. `disable_pow = true` so submitted blocks need no
/// PoW, and `enable_cookie_auth = false` so lightwalletd can use the
/// rpcuser/rpcpassword from its `zcash.conf`. The activation heights must
/// match zkv's `network::Network::Regtest`.
fn zebrad_toml(net_port: u16, rpc_port: u16, miner_address: &str, cache_dir: &str) -> String {
    let nu6_2 = NU6_2_ACTIVATION_HEIGHT;
    let lockbox_addr = LOCKBOX_DISBURSEMENT_ADDR;
    let lockbox_amount = LOCKBOX_DISBURSEMENT_ZATS;
    // Ironwood tier only: stock zebra rejects the unknown "NU6.3" key at startup,
    // so emit it solely when running against an Ironwood-capable zebra.
    let nu6_3_line = match nu6_3_height() {
        Some(h) => format!("\n\"NU6.3\" = {h}"),
        None => String::new(),
    };
    format!(
        r#"[network]
network = "Regtest"
listen_addr = "127.0.0.1:{net_port}"

[network.testnet_parameters]
disable_pow = true

# NU5/NU6 from genesis, then NU6.1+NU6.2 at NU6_2_ACTIVATION_HEIGHT. NU6.1
# can't activate at height 1: its activation block must carry ZIP-271 one-time
# lockbox disbursements, and the deferred (lockbox) pool only accrues once NU6
# is active, so we let NU6 run for a few blocks to build a pool, then disburse
# a token amount at the NU6.1/NU6.2 activation block. zebra's getblocktemplate
# emits the disbursement output automatically from the config below.
# zkv's regtest network (crates/zkv/src/network.rs) must match these heights.
[network.testnet_parameters.activation_heights]
NU5 = 1
NU6 = 1
"NU6.1" = {nu6_2}
"NU6.2" = {nu6_2}{nu6_3_line}

# A deferred (lockbox) funding stream so the pool has something to disburse at NU6.1.
[[network.testnet_parameters.funding_streams]]
[network.testnet_parameters.funding_streams.height_range]
start = 1
end = 1_000_000
[[network.testnet_parameters.funding_streams.recipients]]
receiver = "Deferred"
numerator = 12
addresses = []

# The ZIP-271 one-time disbursement paid at the NU6.1 activation block. The
# amount need only be <= the pool accrued by then; the residual stays in the
# lockbox.
[[network.testnet_parameters.lockbox_disbursements]]
address = "{lockbox_addr}"
amount = {lockbox_amount}

[mining]
miner_address = "{miner_address}"

[state]
# On disk rather than ephemeral, in the stack's own temp directory.
ephemeral = false
cache_dir = "{cache_dir}"

[rpc]
listen_addr = "127.0.0.1:{rpc_port}"
enable_cookie_auth = false
"#
    )
}

// =============================== lightwalletd (indexer) ===============================

/// A running `lightwalletd` pointed at a regtest zebrad. zkv speaks
/// lightwalletd's gRPC (`CompactTxStreamer`), so every zkv command in the
/// harness goes through this.
pub struct Lightwalletd {
    child: Child,
    /// gRPC port serving the lightwalletd `CompactTxStreamer` protocol.
    pub grpc_port: u16,
    _dir: tempfile::TempDir,
}

impl Lightwalletd {
    /// Launch `lightwalletd` against the given zebrad RPC port and wait until
    /// its gRPC server is up.
    pub async fn start(bin: &Path, zebrad_rpc_port: u16) -> Result<Lightwalletd> {
        let grpc_port = pick_port()?;
        let dir = tempfile::tempdir().context("create lightwalletd dir")?;
        let http_port = pick_port()?;
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir)?;

        // lightwalletd reads the node's RPC connection details from a
        // zcash.conf-style file.
        let zcash_conf = dir.path().join("zcash.conf");
        std::fs::write(
            &zcash_conf,
            format!(
                "rpcuser=zkvtest\nrpcpassword=zkvtest\nrpcbind=127.0.0.1\nrpcport={zebrad_rpc_port}\n"
            ),
        )
        .context("write zcash.conf")?;

        let log_file = dir.path().join("lightwalletd.log");
        let child = Command::new(bin)
            .args([
                "--no-tls-very-insecure",
                "--grpc-bind-addr",
                &format!("127.0.0.1:{grpc_port}"),
                "--http-bind-addr",
                &format!("127.0.0.1:{http_port}"),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--log-file",
                log_file.to_str().unwrap(),
                "--zcash-conf-path",
                zcash_conf.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn lightwalletd ({})", bin.display()))?;

        let lwd = Lightwalletd {
            child,
            grpc_port,
            _dir: dir,
        };
        lwd.wait_until_ready(&log_file).await?;
        Ok(lwd)
    }

    async fn wait_until_ready(&self, log_file: &Path) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Ok(log) = std::fs::read_to_string(log_file) {
                if log.contains("Starting insecure no-TLS (plaintext) server") {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                let log = std::fs::read_to_string(log_file).unwrap_or_default();
                bail!(
                    "lightwalletd did not become ready within 90s; log tail:\n{}",
                    tail(&log, 20)
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

impl Drop for Lightwalletd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// =============================== funder (a released zecd) ===============================

/// A valid 24-word BIP-39 test mnemonic (the canonical all-zero-entropy
/// vector). Regtest only: it controls throwaway coinbase funds, never
/// anything of value.
const FUNDER_MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
abandon abandon abandon art";

/// The funder wallet's birthday. Height 2 is the lowest usable value: `zecd
/// init --restore` anchors the wallet on the tree state at `birthday - 1`, and
/// genesis has none.
const FUNDER_BIRTHDAY: u32 = 2;

/// The funder's environment variable for the regtest NU6.3 activation height.
/// zkv's own wallet engine reads the same name, and `zkv` sets it itself, so
/// the harness only ever puts it on the funder's command line (see
/// [`funder_command`]).
const FUNDER_NU63_HEIGHT_ENV: &str = "ZECD_REGTEST_NU63_HEIGHT";
/// The funder's environment variable for the regtest NU7 activation height.
/// zkv's regtest chain schedules no NU7, so this is always removed from the
/// funder's environment.
const FUNDER_NU7_HEIGHT_ENV: &str = "ZECD_REGTEST_NU7_HEIGHT";

/// Coinbase blocks the funder gets to actually spend. zebra mines to the
/// funder from the first block on, so what matters is how many are *mature*
/// when it shields: `FUNDER_COINBASES + MATURITY_TAIL - COINBASE_MATURITY`
/// (30). A regtest coinbase is worth several TAZ, far more than the tier
/// spends.
const FUNDER_COINBASES: u32 = 20;
/// Zcash's transparent-coinbase maturity: a coinbase output is unspendable
/// until this many blocks deep. `z_shieldcoinbase` skips immature UTXOs
/// itself, so the funder may hold them.
const COINBASE_MATURITY: u32 = 100;
/// Blocks mined after the funder's coinbases so they clear
/// [`COINBASE_MATURITY`], with slack.
const MATURITY_TAIL: u32 = COINBASE_MATURITY + 10;
/// Blocks mined after the shielding transaction confirms. The funder runs at a
/// confirmation depth of 1 (see [`write_funder_toml`]), so this is generous.
const SHIELD_CONFIRMATIONS: u32 = 6;
/// How many coinbase UTXOs one `z_shieldcoinbase` sweeps. Ten coinbases are far
/// more than the tier spends, and a small input count keeps the shielding
/// transaction ordinary.
const SHIELD_UTXO_LIMIT: u32 = 10;
/// Upper bound on the blocks [`Funder::wait_until_mined`] mines waiting for a
/// transaction.
const MINE_UNTIL_CONFIRMED_BLOCKS: u32 = 20;

/// Derive the funder's transparent address at external `index` **offline**
/// (`zecd derive-address`): no chain, no wallet database, no daemon. That is
/// what lets zebra mine to the funder from its first block, with no seed
/// blocks and no miner-swap restart.
///
/// Two indices matter. **Index 0** is the miner address: account creation
/// exposes it, so the funder's wallet credits coinbase mined there from the
/// moment it exists. **Index 1** is what the fresh wallet's first
/// `getnewaddress "" "transparent"` issues, which is what makes the
/// daemon-vs-offline cross-check in [`FundedStack::up`] possible.
pub fn derive_funder_transparent_address(bin: &Path, index: u32) -> Result<String> {
    let out = Command::new(bin)
        // `--conf /dev/null`: this derivation has no deployment context, so
        // nothing but the network flag may influence it.
        .args([
            "--conf",
            "/dev/null",
            "--regtest",
            "derive-address",
            "--mnemonic",
            "--address-type",
            "transparent",
            "--index",
            &index.to_string(),
        ])
        .env("ZECD_MNEMONIC", FUNDER_MNEMONIC)
        .stdin(Stdio::null())
        .output()
        .context("spawn funder derive-address")?;
    if !out.status.success() {
        bail!(
            "funder derive-address failed ({}):\n{}",
            out.status,
            tail(&String::from_utf8_lossy(&out.stderr), 30)
        );
    }
    let addr = String::from_utf8_lossy(&out.stdout).trim().to_string();
    anyhow::ensure!(
        addr.starts_with("tm"),
        "funder derive-address printed {addr:?}, not a regtest t-address"
    );
    Ok(addr)
}

/// A funding wallet: a released `zecd` daemon that owns the regtest chain's
/// coinbase, driven over its Bitcoin-Core-style JSON-RPC.
///
/// Regtest can't mine a coinbase straight into a shielded note, so this is how
/// funds reach zkv: zebra mines transparent coinbase to the funder's t-address,
/// it matures (100 blocks), the funder sweeps it into a shielded note with
/// `z_shieldcoinbase`, and then pays zkv's funding address with `z_sendmany`.
/// The funder talks straight to zebrad's JSON-RPC, so funding needs no
/// lightwalletd; the stack keeps one only because zkv itself reads through it.
///
/// The binary is `$ZKV_FUNDER_BIN`, a released `zecd`; CI extracts it from a
/// digest-pinned `ghcr.io/zecrocks/zecd` image (see
/// `.github/workflows/regtest.yml`). A *released* daemon, rather than the
/// wallet engine zkv embeds, keeps the two sides of every funded test
/// independent: a regression in the engine zkv builds on cannot mask itself by
/// being present in both the wallet under test and the wallet paying it.
///
/// This is the funder model zecd's own regtest tier uses (`Funder` in its
/// harness), ported. [`FundedStack::up`] runs the whole bring-up.
pub struct Funder {
    child: Child,
    base_url: String,
    user: String,
    password: String,
    http: reqwest::Client,
    /// The wallet's own Orchard-only unified address: the `z_sendmany` source
    /// and the `z_shieldcoinbase` destination, so its funds stay in one pool.
    source_ua: String,
    /// The wallet's first **issued** external transparent address (index 1).
    taddr: String,
    _dir: tempfile::TempDir,
}

/// The funder daemon's own endpoints and credentials.
struct FunderConfig {
    zebra_rpc_port: u16,
    rpc_port: u16,
    user: &'static str,
    password: &'static str,
}

impl Funder {
    /// Initialise the funding wallet from [`FUNDER_MNEMONIC`] against a live
    /// regtest chain and bring its daemon up. The chain must already hold a
    /// block at `FUNDER_BIRTHDAY - 1` (init anchors the account on that tree
    /// state).
    pub async fn init(bin: &Path, zebra_rpc_port: u16) -> Result<Funder> {
        let dir = tempfile::tempdir().context("create funder dir")?;
        let cfg = FunderConfig {
            zebra_rpc_port,
            rpc_port: pick_port()?,
            user: "funder",
            password: "funder",
        };
        write_funder_toml(dir.path(), &cfg)?;
        // The funder is a pinned release, so a key the harness writes that the
        // release does not know would stop its daemon at startup, which every
        // funded test would report as an opaque RPC timeout. Ask the release
        // itself first, so the failure names the key.
        assert_funder_config_check_passes(bin, dir.path())?;
        funder_init_with_retry(bin, dir.path(), &cfg).await?;

        let child = funder_command(bin)
            .args(["--datadir", dir.path().to_str().unwrap(), "--regtest"])
            .stdout(Stdio::null())
            .stderr(funder_stderr()?)
            .spawn()
            .context("spawn funder zecd daemon")?;
        // Owned by the `Funder` from here, whose Drop kills it, so a failed
        // startup below cannot leave a daemon behind.
        let mut funder = Funder {
            child,
            base_url: format!("http://127.0.0.1:{}/", cfg.rpc_port),
            user: cfg.user.to_string(),
            password: cfg.password.to_string(),
            http: reqwest::Client::new(),
            source_ua: String::new(),
            taddr: String::new(),
            _dir: dir,
        };
        funder.wait_until_rpc_up().await?;

        funder.taddr = funder
            .call_str("getnewaddress", json!(["", "transparent"]))
            .await?;
        funder.source_ua = funder.call_str("getnewaddress", json!([])).await?;
        Ok(funder)
    }

    /// The funder's first issued transparent address (index 1; index 0 is the
    /// miner address).
    pub fn transparent_address(&self) -> &str {
        &self.taddr
    }

    /// Wait until the funder has scanned up to `zebrad`'s current tip, so a
    /// balance or a send reflects everything mined so far. The daemon syncs
    /// continuously on its own; there is nothing to drive, only to wait for.
    ///
    /// Polls `getblockchaininfo` rather than a wait RPC, so any release the pin
    /// moves to can serve it.
    pub async fn sync(&self, zebrad: &Zebrad) -> Result<()> {
        let target = zebrad
            .tip_height()
            .await
            .context("funder sync: read zebra tip")?;
        let timeout = Duration::from_secs(300);
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(info) = self.call("getblockchaininfo", json!([])).await {
                if info.get("blocks").and_then(|b| b.as_u64()).unwrap_or(0) >= target {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                bail!("funder did not sync to height {target} within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Sweep [`SHIELD_UTXO_LIMIT`] of the funder's mature transparent coinbase
    /// into one shielded note, returning the transaction id. The note has no
    /// change, so it must confirm before the funder can spend it.
    pub async fn shield(&self) -> Result<String> {
        let res = self
            .call(
                "z_shieldcoinbase",
                json!(["*", self.source_ua, null, SHIELD_UTXO_LIMIT]),
            )
            .await?;
        let shielded = res
            .get("shieldingUTXOs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if shielded == 0 {
            bail!(
                "funder z_shieldcoinbase selected no coinbase UTXOs: the chain has not matured \
                 100 blocks past the funder's coinbases, or the funder has not scanned them: {res}"
            );
        }
        let opid = res
            .get("opid")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("z_shieldcoinbase returned no opid: {res}"))?
            .to_string();
        let result = self.await_opid(&opid, Duration::from_secs(600)).await?;
        result["txid"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("z_shieldcoinbase operation carried no txid: {result}"))
    }

    /// Mine until `txid` has at least one confirmation, one block at a time.
    ///
    /// A multi-block `generate` makes zebra's mempool see the tip jump by more
    /// than one block, which resets it and can drop a transaction accepted
    /// moments earlier. Confirming block by block avoids that, and turns "the
    /// funds never arrived" into an error naming the transaction.
    pub async fn wait_until_mined(&self, zebrad: &Zebrad, txid: &str) -> Result<()> {
        for _ in 0..MINE_UNTIL_CONFIRMED_BLOCKS {
            zebrad.generate_blocks(1).await.context("mine one block")?;
            self.sync(zebrad).await?;
            if let Ok(tx) = self.call("gettransaction", json!([txid])).await {
                if tx
                    .get("confirmations")
                    .and_then(|c| c.as_i64())
                    .unwrap_or(0)
                    >= 1
                {
                    return Ok(());
                }
            }
        }
        let mempool = zebrad
            .rpc("getrawmempool", json!([]))
            .await
            .unwrap_or(Value::Null);
        bail!(
            "funder transaction {txid} did not mine within \
             {MINE_UNTIL_CONFIRMED_BLOCKS} blocks (node mempool: {mempool})"
        )
    }

    /// The funder's spendable balance in zatoshis, as `z_sendmany` sees it.
    pub async fn spendable_zats(&self) -> Result<u64> {
        let bal = self.call("getbalance", json!([])).await?;
        let zec = bal
            .as_f64()
            .ok_or_else(|| anyhow!("funder getbalance did not return a number: {bal}"))?;
        Ok((zec * 1e8).round() as u64)
    }

    /// Send `zatoshis` to `to_address` (a unified, Sapling or transparent
    /// address), returning the txid once the transaction is broadcast (not
    /// mined).
    pub async fn send(&self, to_address: &str, zatoshis: u64) -> Result<String> {
        self.send_with_memo(to_address, zatoshis, None).await
    }

    /// [`Funder::send`] with a text memo on the output, the way a user relays a
    /// memo printed by `zkv sign` from any wallet.
    pub async fn send_with_memo(
        &self,
        to_address: &str,
        zatoshis: u64,
        memo: Option<&str>,
    ) -> Result<String> {
        let mut output = json!({ "address": to_address, "amount": zec_str(zatoshis) });
        if let Some(memo) = memo {
            let hex: String = memo.bytes().map(|b| format!("{b:02x}")).collect();
            output["memo"] = Value::String(hex);
        }
        let opid = self
            .call_str("z_sendmany", json!([self.source_ua, [output]]))
            .await
            .with_context(|| format!("funder z_sendmany {zatoshis} zat to {to_address}"))?;
        let result = self.await_opid(&opid, Duration::from_secs(600)).await?;
        result["txid"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("z_sendmany operation carried no txid: {result}"))
    }

    /// Drive an async operation to completion and return its `result`, failing
    /// with the operation's own error. Polls the destructive
    /// `z_getoperationresult`, which only reports finished operations, so a
    /// returned entry is always terminal.
    async fn await_opid(&self, opid: &str, timeout: Duration) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let res = self.call("z_getoperationresult", json!([[opid]])).await?;
            if let Some(entry) = res.as_array().and_then(|a| a.first()) {
                if entry.get("status").and_then(|s| s.as_str()) != Some("success") {
                    bail!("funder operation {opid} failed: {entry}");
                }
                return Ok(entry.get("result").cloned().unwrap_or(Value::Null));
            }
            if Instant::now() >= deadline {
                bail!("funder operation {opid} did not finish within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// One JSON-RPC 1.0 call with Basic auth, bitcoind's dialect.
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({ "jsonrpc": "1.0", "id": "harness", "method": method, "params": params });
        let resp = self
            .http
            .post(&self.base_url)
            .basic_auth(&self.user, Some(&self.password))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("funder {method}: request"))?;
        let envelope: Value = resp
            .json()
            .await
            .with_context(|| format!("funder {method}: decode response"))?;
        if let Some(err) = envelope.get("error").filter(|e| !e.is_null()) {
            bail!("funder {method}: {err}");
        }
        Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
    }

    /// [`Funder::call`] for a method whose result is a string.
    async fn call_str(&self, method: &str, params: Value) -> Result<String> {
        let v = self.call(method, params).await?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("funder {method} did not return a string: {v}"))
    }

    async fn wait_until_rpc_up(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                bail!(
                    "funder zecd exited during startup ({status}); \
                     set FUNDER_STDERR=<file> to capture its logs"
                );
            }
            if self.call("uptime", json!([])).await.is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("funder zecd RPC did not come up within 60s");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

impl Drop for Funder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where the funder daemon's logs go: the file `$FUNDER_STDERR` names, else
/// nowhere (mirroring `ZEBRAD_STDERR`).
fn funder_stderr() -> Result<Stdio> {
    match std::env::var_os("FUNDER_STDERR") {
        Some(p) => Ok(Stdio::from(
            std::fs::File::create(&p).context("create FUNDER_STDERR file")?,
        )),
        None => Ok(Stdio::null()),
    }
}

/// Write the funder's `zecd.toml`.
///
/// Only long-stable keys belong here: the funder is a pinned release, and zecd
/// rejects unknown config keys, so a knob from a newer release would stop it
/// at startup. [`assert_funder_config_check_passes`] enforces that.
///
/// The `[spend]` confirmation depths are load-bearing: `z_shieldcoinbase`
/// produces a single note with no change, so at the default depths a funder
/// paying two databases in a row would hit `-6` on the second send while its
/// own change confirmed. The harness owns the chain and mines every block, so
/// there is no reorg risk to hedge.
fn write_funder_toml(dir: &Path, cfg: &FunderConfig) -> Result<()> {
    let toml = format!(
        r#"network = "regtest"
datadir = "{datadir}"
default_wallet = "default"

[wallets.default]
dir = "{datadir}/default"

[pools]
# Orchard is the funder's own pool (spend source and shielding destination);
# Sapling stays enabled so it can still pay a Sapling-pool database.
enabled = ["sapling", "orchard"]
default_receivers = ["orchard"]
# Needed to see and sweep the transparent coinbase.
transparent = true

[backend]
server = "zebra://127.0.0.1:{zebra_rpc_port}"
connect_timeout_secs = 5
reconnect_base_secs = 1
reconnect_max_secs = 2

[rpc]
bind = "127.0.0.1"
port = {rpc_port}
user = "{user}"
password = "{password}"

[keys]
auto_unlock = true

[sync]
interval_secs = 2
rebroadcast_secs = 2

[spend]
trusted_confirmations = 1
untrusted_confirmations = 1
"#,
        datadir = dir.display(),
        zebra_rpc_port = cfg.zebra_rpc_port,
        rpc_port = cfg.rpc_port,
        user = cfg.user,
        password = cfg.password,
    );
    std::fs::write(dir.join("zecd.toml"), toml).context("write zecd.toml")
}

/// A `Command` for the funder binary with the regtest activation heights set
/// to the chain's. The funder must commit to the same consensus branch ids as
/// zebra and zkv, or the node rejects everything it sends: NU6.3 follows
/// [`nu6_3_height`] (the zebrad config's source too), and NU7 is removed,
/// because zkv's regtest chain never schedules it. Every funder spawn goes
/// through here.
fn funder_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    match nu6_3_height() {
        Some(h) => {
            cmd.env(FUNDER_NU63_HEIGHT_ENV, h.to_string());
        }
        None => {
            cmd.env_remove(FUNDER_NU63_HEIGHT_ENV);
        }
    }
    cmd.env_remove(FUNDER_NU7_HEIGHT_ENV);
    cmd.env_remove("ZECD_MNEMONIC");
    cmd
}

/// Ask the pinned funder release whether it accepts the config the harness
/// wrote for it (`zecd config check`), so a key it does not know fails here,
/// named, instead of as a daemon that never answers.
fn assert_funder_config_check_passes(bin: &Path, dir: &Path) -> Result<()> {
    let conf = dir.join("zecd.toml");
    let out = funder_command(bin)
        .args(["config", "check", "--conf", conf.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .context("spawn funder config check")?;
    if !out.status.success() {
        bail!(
            "the pinned funder release rejects the config the harness wrote for it              (write_funder_toml must use only keys that release knows):
{}{}",
            String::from_utf8_lossy(&out.stdout),
            tail(&String::from_utf8_lossy(&out.stderr), 30)
        );
    }
    Ok(())
}

/// `zecd init --restore` the funder's wallet, retried while the upstream
/// settles. The datadir is reset between attempts so a partial init can't
/// wedge the next one; the mnemonic goes in on stdin, never on the command
/// line.
async fn funder_init_with_retry(bin: &Path, dir: &Path, cfg: &FunderConfig) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match run_funder_init(bin, dir) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e.context("funder zecd init failed after retries"));
                }
                for entry in std::fs::read_dir(dir).context("read funder datadir for reset")? {
                    let path = entry?.path();
                    if path.is_dir() {
                        let _ = std::fs::remove_dir_all(&path);
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                }
                write_funder_toml(dir, cfg)?;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn run_funder_init(bin: &Path, dir: &Path) -> Result<()> {
    let mut child = funder_command(bin)
        .args([
            "--datadir",
            dir.to_str().unwrap(),
            "--regtest",
            "init",
            "--restore",
            "--birthday",
            &FUNDER_BIRTHDAY.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn funder zecd init")?;
    // Dropping the handle closes the pipe, so init sees EOF after the phrase.
    child
        .stdin
        .take()
        .context("funder init stdin not piped")?
        .write_all(format!("{FUNDER_MNEMONIC}\n").as_bytes())
        .context("write the mnemonic to funder zecd init")?;
    let out = child
        .wait_with_output()
        .context("wait for funder zecd init")?;
    if !out.status.success() {
        bail!(
            "funder zecd init failed ({}):\n{}",
            out.status,
            tail(&String::from_utf8_lossy(&out.stderr), 30)
        );
    }
    Ok(())
}

/// Format zatoshis as an 8-dp decimal string, the amount shape zecd's send
/// RPCs take.
fn zec_str(zat: u64) -> String {
    format!("{}.{:08}", zat / 100_000_000, zat % 100_000_000)
}

// =============================== zkv (the system under test) ===============================

/// Locate the built `zkv` binary: `$ZKV_BIN` if set, else the parent
/// workspace's release build.
pub fn zkv_bin() -> PathBuf {
    if let Ok(p) = std::env::var("ZKV_BIN") {
        return PathBuf::from(p);
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .map(|p| p.join("target/release/zkv"))
        .unwrap_or_else(|| PathBuf::from("zkv"))
}

/// The captured result of one `zkv` invocation.
pub struct ZkvOutput {
    pub status_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Drives the real `zkv` CLI binary against an isolated data directory and a
/// local regtest lightwalletd. Every method is a fresh subprocess, exactly as
/// a user runs the tool; nothing shortcuts through the library.
pub struct Zkv {
    bin: PathBuf,
    /// Shared so two handles can drive *different binaries* against the same
    /// data directory, which is what an upgrade test needs: one zkv version
    /// lays down a database, another opens it. The directory is deleted once
    /// the last handle drops.
    data_dir: std::sync::Arc<tempfile::TempDir>,
    /// `host:port` of the regtest lightwalletd, passed as `--server` to every
    /// chain-touching command.
    server: String,
}

impl Zkv {
    /// Set up an isolated zkv home pointed at the given lightwalletd gRPC
    /// port. Pre-creates the `.demo-oracles-provisioned` marker so the CLI's
    /// one-time demo auto-provision (which would dial the public testnet on
    /// every command until it succeeds) never fires in the sandboxed run.
    pub fn new(lwd_grpc_port: u16) -> Result<Zkv> {
        Zkv::with_bin(zkv_bin(), lwd_grpc_port)
    }

    /// [`Zkv::new`] with an explicit binary, for driving a specific build (an
    /// older release, say) rather than the one under test.
    pub fn with_bin(bin: PathBuf, lwd_grpc_port: u16) -> Result<Zkv> {
        if !bin.is_file() {
            bail!(
                "zkv binary not found at {} - build it first (cargo build --release -p zcash_zkv \
                 --bin zkv) or set $ZKV_BIN",
                bin.display()
            );
        }
        let data_dir = tempfile::tempdir().context("create zkv data dir")?;
        std::fs::write(data_dir.path().join(".demo-oracles-provisioned"), b"")
            .context("write demo marker")?;
        Ok(Zkv {
            bin,
            data_dir: std::sync::Arc::new(data_dir),
            server: format!("127.0.0.1:{lwd_grpc_port}"),
        })
    }

    /// Another handle onto *this* data directory, running a different binary.
    ///
    /// The point of an upgrade test: whatever the first handle created, the
    /// second one opens in place, exactly as a user who replaced their
    /// installed binary would.
    pub fn with_other_bin(&self, bin: PathBuf) -> Result<Zkv> {
        if !bin.is_file() {
            bail!("zkv binary not found at {}", bin.display());
        }
        Ok(Zkv {
            bin,
            data_dir: std::sync::Arc::clone(&self.data_dir),
            server: self.server.clone(),
        })
    }

    /// The data directory (owned by this handle; deleted when it drops).
    pub fn data_dir(&self) -> &Path {
        self.data_dir.path()
    }

    fn command(&self, db: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("--data-dir").arg(self.data_dir.path());
        if let Some(db) = db {
            cmd.args(["--db", db]);
        }
        cmd.args(args);
        cmd
    }

    /// Run an offline `zkv` command (no `--server`), capturing output.
    pub fn run_local(&self, db: Option<&str>, args: &[&str]) -> Result<ZkvOutput> {
        let out = self
            .command(db, args)
            .output()
            .with_context(|| format!("spawn zkv {args:?}"))?;
        Ok(capture(out))
    }

    /// Run a chain-touching `zkv` command with `--server` appended, capturing
    /// output.
    pub fn run_online(&self, db: Option<&str>, args: &[&str]) -> Result<ZkvOutput> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend_from_slice(&["--server", &self.server]);
        self.run_local(db, &full)
    }

    /// Spawn a chain-touching `zkv` command **without waiting for it**, with
    /// both streams piped for later capture.
    ///
    /// Every other runner blocks until the child exits, which is exactly wrong
    /// for testing what two zkv processes do to each other: the interesting
    /// behaviour happens while the first one is still running.
    ///
    /// Only for children that stay under the pipe buffer (~64 KiB) before
    /// exiting: nothing drains the pipes until [`ZkvChild::wait_with_output`],
    /// so a chattier command would deadlock against a full one. Use
    /// [`Zkv::spawn_online_quiet`] for a long-lived child whose output is
    /// never read.
    pub fn spawn_online(&self, db: Option<&str>, args: &[&str]) -> Result<ZkvChild> {
        self.spawn_with(db, args, Stdio::piped(), Stdio::piped())
    }

    /// [`Zkv::spawn_online`] with stdout discarded and stderr inherited, so the
    /// child's logs show up under `--nocapture` and nothing can fill a pipe.
    pub fn spawn_online_quiet(&self, db: Option<&str>, args: &[&str]) -> Result<ZkvChild> {
        self.spawn_with(db, args, Stdio::null(), Stdio::inherit())
    }

    fn spawn_with(
        &self,
        db: Option<&str>,
        args: &[&str],
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<ZkvChild> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend_from_slice(&["--server", &self.server]);
        let child = self
            .command(db, &full)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .with_context(|| format!("spawn zkv {args:?}"))?;
        Ok(ZkvChild {
            child: Some(child),
            label: format!("zkv {}", args.join(" ")),
        })
    }

    /// Run the `batch_write` example against this home, returning its txid.
    ///
    /// `Database::write_many` has no CLI surface, and this harness has no zkv
    /// dependency, so a compiled example is the only way to reach it as a
    /// subprocess. `ops` is the `;`-separated `key=value` form the example
    /// parses, where a bare segment is a DEL.
    ///
    /// The example resolves its data directory from `$ZKV_DATA` and its server
    /// from `$ZKV_SERVER`, rather than the `--data-dir`/`--server` flags the
    /// CLI takes.
    pub fn batch_write(&self, bin: &Path, db: &str, ops: &str) -> Result<String> {
        let out = Command::new(bin)
            .env("ZKV_DATA", self.data_dir.path())
            .env("ZKV_SERVER", &self.server)
            .env("ZKV_DB", db)
            .env("ZKV_BATCH", ops)
            .output()
            .with_context(|| format!("spawn {}", bin.display()))?;
        let out = capture(out);
        ensure_ok(&out, &["batch_write", ops])?;
        Ok(out.stdout.trim().to_owned())
    }

    /// This database's directory, which is also the wallet engine's datadir
    /// (and so the directory whose `.lock` the node takes).
    pub fn db_dir(&self, name: &str) -> PathBuf {
        self.data_dir.path().join(name)
    }

    /// Like [`Zkv::run_online`] but errors (with both streams attached)
    /// unless the command exited 0. Returns stdout.
    pub fn ok_online(&self, db: Option<&str>, args: &[&str]) -> Result<String> {
        let out = self.run_online(db, args)?;
        ensure_ok(&out, args)?;
        Ok(out.stdout)
    }

    /// Like [`Zkv::run_local`] but errors unless the command exited 0.
    /// Returns stdout.
    pub fn ok_local(&self, db: Option<&str>, args: &[&str]) -> Result<String> {
        let out = self.run_local(db, args)?;
        ensure_ok(&out, args)?;
        Ok(out.stdout)
    }

    /// Create a fresh regtest database non-interactively (no INIT broadcast
    /// yet; the wallet is unfunded). Returns `(zkv_address, funding_ua)`.
    pub fn create_db(&self, name: &str) -> Result<(String, String)> {
        self.ok_online(
            None,
            &["init", name, "--network", "regtest", "--non-interactive"],
        )
        .context("zkv init --non-interactive")?;
        let addr = self.address(name)?;
        let funding = self.funding_address(name)?;
        Ok((addr, funding))
    }

    /// The database's `zkvregtest1...` address (offline read).
    pub fn address(&self, name: &str) -> Result<String> {
        Ok(self.ok_local(Some(name), &["address"])?.trim().to_owned())
    }

    /// The database's shielded funding UA (offline read).
    pub fn funding_address(&self, name: &str) -> Result<String> {
        Ok(self
            .ok_local(Some(name), &["address", "--funding"])?
            .trim()
            .to_owned())
    }

    /// Resume `zkv init` on a funded database to broadcast INIT and wait for
    /// its confirmation, mining a block every couple of seconds so the poll
    /// loop can make progress. `zkv init`'s poll interval is 15s, so this
    /// completes in a few cycles.
    pub async fn init_until_confirmed(
        &self,
        name: &str,
        zebrad: &Zebrad,
        timeout: Duration,
    ) -> Result<()> {
        // Inherit stderr so the poll loop's status lines land in the test log
        // (visible with --nocapture); stdout carries only funding info we
        // already have.
        let mut child = self
            .command(None, &["init", name, "--init-timeout", "600"])
            .args(["--server", &self.server])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("spawn zkv init (resume)")?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().context("wait on zkv init")? {
                if status.success() {
                    return Ok(());
                }
                bail!("zkv init (resume) exited with {status}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("zkv init did not confirm INIT within {timeout:?}");
            }
            zebrad
                .generate_blocks(1)
                .await
                .context("mine while waiting for INIT")?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// `zkv set <key> <value>`; returns the broadcast txid.
    pub fn set(&self, name: &str, key: &str, value: &str) -> Result<String> {
        Ok(self
            .ok_online(Some(name), &["set", key, value])?
            .trim()
            .to_owned())
    }

    /// `zkv del <key>`; returns the broadcast txid.
    pub fn del(&self, name: &str, key: &str) -> Result<String> {
        Ok(self.ok_online(Some(name), &["del", key])?.trim().to_owned())
    }

    /// `zkv get <key> --output json -c <confirmations>`: `Ok(Some(value))`
    /// for a confirmed value, `Ok(None)` when the key has no confirmed value,
    /// `Err` for anything else (not initialized, sync failure, ...).
    pub fn get(&self, name: &str, key: &str, confirmations: u32) -> Result<Option<String>> {
        let confs = confirmations.to_string();
        let out = self.run_online(
            Some(name),
            &["get", key, "--output", "json", "--confirmations", &confs],
        )?;
        // The command exits 1 for a key without a confirmed value but still
        // prints the JSON record; only a run with no JSON on stdout is a real
        // failure.
        let parsed: Value = match serde_json::from_str(out.stdout.trim()) {
            Ok(v) => v,
            Err(_) => bail!(
                "zkv get {key} produced no JSON (exit ok: {}):\nstdout: {}\nstderr: {}",
                out.status_ok,
                out.stdout,
                tail(&out.stderr, 15),
            ),
        };
        Ok(parsed
            .get("value")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned()))
    }

    /// `zkv keys <pattern> --output json`: the matching key names.
    pub fn keys(&self, name: &str, pattern: &str, confirmations: u32) -> Result<Vec<String>> {
        let confs = confirmations.to_string();
        let stdout = self.ok_online(
            Some(name),
            &[
                "keys",
                pattern,
                "--output",
                "json",
                "--confirmations",
                &confs,
            ],
        )?;
        let parsed: Value = serde_json::from_str(stdout.trim()).context("parse keys JSON")?;
        Ok(parsed
            .get("keys")
            .and_then(|k| k.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// `zkv history --all --output json -c <confirmations>`, parsed.
    pub fn history_json(&self, name: &str, confirmations: u32) -> Result<Value> {
        let confs = confirmations.to_string();
        let stdout = self.ok_online(
            Some(name),
            &[
                "history",
                "--all",
                "--output",
                "json",
                "--confirmations",
                &confs,
            ],
        )?;
        serde_json::from_str(stdout.trim()).context("parse history JSON")
    }

    /// `zkv roles -c <confirmations>` with stdout piped, so the stable
    /// one-record-per-line machine format is returned.
    pub fn roles_raw(&self, name: &str, confirmations: u32) -> Result<String> {
        let confs = confirmations.to_string();
        self.ok_online(Some(name), &["roles", "--confirmations", &confs])
    }

    /// `zkv balance`: the total balance in TAZ, as printed on stdout
    /// (`<decimal> TAZ`; only the number is returned).
    pub fn balance(&self, name: &str) -> Result<f64> {
        let stdout = self.ok_online(Some(name), &["balance"])?;
        stdout
            .split_whitespace()
            .next()
            .unwrap_or("")
            .parse::<f64>()
            .with_context(|| format!("parse balance {stdout:?}"))
    }

    /// `zkv watch <address> <name>`: import a watch-only replica.
    pub fn watch(&self, address: &str, name: &str) -> Result<()> {
        self.ok_online(None, &["watch", address, name]).map(|_| ())
    }

    /// `zkv inspect <address> --output json` (offline), parsed.
    pub fn inspect_json(&self, address: &str) -> Result<Value> {
        let stdout = self.ok_local(None, &["inspect", address, "--output", "json"])?;
        serde_json::from_str(stdout.trim()).context("parse inspect JSON")
    }

    /// `zkv shallow get <key> --address <addr>`: the db-less shallow read.
    /// Returns the bare value printed for a single exact key.
    pub fn shallow_get(&self, address: &str, key: &str, max_depth: u32) -> Result<String> {
        let depth = max_depth.to_string();
        let stdout = self.ok_online(
            None,
            &[
                "shallow",
                "get",
                key,
                "--address",
                address,
                "--max-depth",
                &depth,
                "--confirmations",
                "1",
            ],
        )?;
        Ok(stdout.trim().to_owned())
    }
}

fn capture(out: Output) -> ZkvOutput {
    ZkvOutput {
        status_ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn ensure_ok(out: &ZkvOutput, args: &[&str]) -> Result<()> {
    if out.status_ok {
        return Ok(());
    }
    bail!(
        "zkv {args:?} failed:\nstdout: {}\nstderr: {}",
        out.stdout,
        tail(&out.stderr, 25),
    )
}

// =============================== funded stack ===============================

/// External (untrusted) receives are spendable at 10 confirmations under the
/// default ZIP-315 policy; a couple extra cover tip skew.
pub const FUNDING_CONFIRMATIONS: u32 = 12;

/// A regtest chain with a funded `zecd` wallet in front of it, ready to pay a
/// zkv database.
///
/// This is the expensive part of any funded test (mine, mature, shield: a
/// minute or two and ~140 blocks), so it lives here rather than in one test
/// file: a second funded test that copied it would pay the whole cost again to
/// reach the same starting point.
pub struct FundedStack {
    pub zebrad: Zebrad,
    pub lwd: Lightwalletd,
    pub funder: Funder,
}

impl FundedStack {
    /// Bring up zebrad + lightwalletd and fund the funder.
    ///
    /// The funder's miner address is derived offline before the node exists,
    /// so zebra mines to the funder from genesis: no seed blocks to a throwaway
    /// address and no miner-swap restart (zebra's asynchronous non-finalized
    /// backup can drop just-mined blocks across one). Every later block pays the
    /// funder too, which is harmless: `z_shieldcoinbase` skips immature
    /// coinbase.
    pub async fn up(zebrad_bin: &Path, lwd_bin: &Path, funder_bin: &Path) -> Result<FundedStack> {
        let miner_taddr = derive_funder_transparent_address(funder_bin, 0)
            .context("derive the funder's miner address offline")?;
        let zebrad = Zebrad::start_with_miner(zebrad_bin, &miner_taddr)
            .await
            .context("start zebrad mining to the funder")?;
        zebrad
            .generate_blocks(FUNDER_COINBASES + MATURITY_TAIL)
            .await
            .context("mine and mature the funder's coinbases")?;

        let lwd = Lightwalletd::start(lwd_bin, zebrad.rpc_port)
            .await
            .context("start lightwalletd")?;

        let funder = Funder::init(funder_bin, zebrad.rpc_port)
            .await
            .context("initialise the funding wallet")?;
        // The daemon and the offline derivation must agree on the mnemonic's
        // addresses, or the coinbase zebra has been mining belongs to nobody.
        // A fresh wallet's first issued address is index 1 (account creation
        // already exposed index 0, the miner address).
        let expected_issued = derive_funder_transparent_address(funder_bin, 1)
            .context("derive the funder's expected first issued address offline")?;
        anyhow::ensure!(
            funder.transparent_address() == expected_issued,
            "the funder daemon issued {} as its first transparent address, but offline \
             derive-address puts index 1 at {expected_issued} (and mined-to index 0 at \
             {miner_taddr})",
            funder.transparent_address()
        );
        funder
            .sync(&zebrad)
            .await
            .context("funder sync (coinbase)")?;
        let shield_txid = funder
            .shield()
            .await
            .context("shield the funder's coinbase")?;
        funder
            .wait_until_mined(&zebrad, &shield_txid)
            .await
            .context("confirm the funder's shielding transaction")?;
        zebrad
            .generate_blocks(SHIELD_CONFIRMATIONS)
            .await
            .context("age the funder's shielded note")?;
        funder
            .sync(&zebrad)
            .await
            .context("funder sync (shielded)")?;
        // Fail here rather than in whichever test first asks to be paid.
        anyhow::ensure!(
            funder.spendable_zats().await? > 0,
            "the funder shielded its coinbase in {shield_txid} but has no spendable balance"
        );

        Ok(FundedStack {
            zebrad,
            lwd,
            funder,
        })
    }

    /// Send `zats` to a zkv database's funding address and mine it to
    /// spendability: block by block until it confirms, then the rest of
    /// [`FUNDING_CONFIRMATIONS`].
    pub async fn fund(&self, funding_ua: &str, zats: u64) -> Result<()> {
        self.fund_with_memo(funding_ua, zats, None).await
    }

    /// [`FundedStack::fund`] with a text memo on the payment.
    pub async fn fund_with_memo(
        &self,
        funding_ua: &str,
        zats: u64,
        memo: Option<&str>,
    ) -> Result<()> {
        let txid = self
            .funder
            .send_with_memo(funding_ua, zats, memo)
            .await
            .context("fund the zkv wallet")?;
        self.funder
            .wait_until_mined(&self.zebrad, &txid)
            .await
            .context("confirm the funding send")?;
        self.zebrad
            .generate_blocks(FUNDING_CONFIRMATIONS - 1)
            .await
            .context("confirm the funding send to spendability")?;
        // The funder pays the next database from the change of this send.
        self.funder.sync(&self.zebrad).await
    }
}

// =============================== process + lock helpers ===============================

/// A `zkv` process running detached from the caller.
///
/// Killed on drop, so a test that panics mid-way cannot leave a node behind
/// holding a datadir lock: the next test's stack would then fail in a way that
/// looks nothing like the actual failure.
pub struct ZkvChild {
    child: Option<Child>,
    label: String,
}

impl ZkvChild {
    /// Whether the child is still running. Reaps it if it has exited, so a
    /// polling caller does not leave a zombie.
    pub fn is_running(&mut self) -> Result<bool> {
        let Some(child) = self.child.as_mut() else {
            return Ok(false);
        };
        match child.try_wait().context("try_wait on zkv child")? {
            Some(_) => Ok(false),
            None => Ok(true),
        }
    }

    /// Kill the child and reap it. Idempotent, and also run on drop.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Wait for the child to exit, then collect both streams.
    ///
    /// Polls rather than blocking on `wait_with_output`, so the tokio runtime
    /// keeps turning and other tasks in the test still make progress. Kills the
    /// child and errors if it outlives `timeout`.
    pub async fn wait_with_output(mut self, timeout: Duration) -> Result<ZkvOutput> {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.is_running()? {
                break;
            }
            if Instant::now() >= deadline {
                self.kill();
                bail!("`{}` did not exit within {timeout:?}", self.label);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let child = self
            .child
            .take()
            .ok_or_else(|| anyhow!("`{}` was already reaped", self.label))?;
        let out = child
            .wait_with_output()
            .with_context(|| format!("collect output of `{}`", self.label))?;
        Ok(capture(out))
    }
}

impl Drop for ZkvChild {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Whether *another process* holds the wallet engine's advisory lock on
/// `<db_dir>/.lock`.
///
/// The same `flock(2)` zecd's node takes, reached through std's file locks, so
/// this needs no new dependency and no `flock(1)` binary. `false` when the file
/// does not exist yet, which is the state before any node has ever run.
///
/// Winning the lock here holds it for microseconds before releasing, which
/// cannot disturb a zkv process that retries for a minute.
pub fn datadir_lock_held(db_dir: &Path) -> Result<bool> {
    let path = db_dir.join(".lock");
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(anyhow!("probing {}: {e}", path.display())),
    }
}

/// Wait until [`datadir_lock_held`] reports true on `probes` consecutive polls
/// a second apart.
///
/// Consecutive, deliberately. `zkv init`'s resume path opens and drops one
/// engine for its pre-check sync before `poll_for_init` takes the lock again,
/// so there is a brief window where the lock is free even though the process
/// is about to hold it for minutes. A single sighting is not the steady state,
/// and a test that raced that window would be flaky in a way that looks like a
/// locking bug.
pub async fn wait_for_datadir_lock(db_dir: &Path, probes: u32, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut streak = 0;
    loop {
        streak = if datadir_lock_held(db_dir)? {
            streak + 1
        } else {
            0
        };
        if streak >= probes {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "no process held {}/.lock for {probes} consecutive probes within {timeout:?}",
                db_dir.display()
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Poll `check` every two seconds until it returns true.
///
/// Errors from `check` are tolerated until the deadline: a command run against
/// a chain that has not caught up yet fails before it succeeds, and that is the
/// condition being waited on rather than a fault.
pub async fn wait_until(
    mut check: impl FnMut() -> Result<bool>,
    what: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if matches!(check(), Ok(true)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out after {timeout:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

// =============================== the GUI server ===============================

/// A running `zkv gui-browser`, with its session token, driven over HTTP.
///
/// The GUI is the surface with no live-chain coverage at all, and the one
/// where a regression already reached CI green during the zecd port (its
/// auto-sync loop deadlocking against its own node's datadir lock). Driving
/// the real server over its real API is the only way to catch that shape of
/// bug from outside.
pub struct GuiServer {
    child: ZkvChild,
    base: String,
    token: String,
    http: reqwest::Client,
}

impl GuiServer {
    /// Spawn the server against `zkv`'s data directory and lightwalletd, wait
    /// for it to answer, and scrape the session token it injects into
    /// `index.html`.
    ///
    /// Sharing the data directory is not incidental: the CLI and the GUI must
    /// see the same databases for any of this to mean anything, and it is also
    /// what stops the auto-sync loop's first statement (`demo::ensure`) from
    /// dialing a public testnet server, since [`Zkv::with_bin`] has already
    /// written the `.demo-oracles-provisioned` marker there.
    pub async fn start(zkv: &Zkv, timeout: Duration) -> Result<GuiServer> {
        let port = pick_port().context("pick a port for the GUI")?;
        let port_arg = port.to_string();
        // Stderr inherited so the server's logs are visible under --nocapture;
        // nothing here ever reads them, so a pipe could only fill up.
        let mut child =
            zkv.spawn_online_quiet(None, &["gui-browser", "--port", &port_arg, "--no-open"])?;

        let base = format!("http://127.0.0.1:{port}");
        // `.no_proxy()`: the URL is loopback, but a machine with $HTTP_PROXY
        // set would otherwise try to tunnel it, and fail in a way that looks
        // nothing like the real problem.
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(120))
            .build()
            .context("build the GUI http client")?;

        let deadline = Instant::now() + timeout;
        let index = loop {
            // Check liveness first: a server that died on startup should fail
            // with its own exit rather than burn the whole timeout.
            if !child.is_running()? {
                bail!("`zkv gui-browser` exited before it served anything");
            }
            if let Ok(resp) = http.get(&base).send().await {
                if resp.status().is_success() {
                    break resp.text().await.context("read index.html")?;
                }
            }
            if Instant::now() >= deadline {
                bail!("`zkv gui-browser` did not answer on {base} within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };

        let token = scrape_token(&index)?;
        Ok(GuiServer {
            child,
            base,
            token,
            http,
        })
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// `GET <path>`, with the session token. Returns the status and the parsed
    /// body (`Value::Null` when the body is not JSON).
    pub async fn get(&self, path: &str) -> Result<(u16, Value)> {
        self.send(
            self.http.get(format!("{}{path}", self.base)),
            Some(&self.token),
        )
        .await
    }

    /// `POST <path>` with a JSON body and the session token.
    pub async fn post(&self, path: &str, body: Value) -> Result<(u16, Value)> {
        self.send(
            self.http.post(format!("{}{path}", self.base)).json(&body),
            Some(&self.token),
        )
        .await
    }

    /// `GET <path>` with a deliberately wrong or absent token and/or `Host`,
    /// for exercising the security guard.
    pub async fn get_raw(
        &self,
        path: &str,
        token: Option<&str>,
        host: Option<&str>,
    ) -> Result<(u16, Value)> {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if let Some(host) = host {
            req = req.header("host", host);
        }
        self.send(req, token).await
    }

    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        token: Option<&str>,
    ) -> Result<(u16, Value)> {
        let req = match token {
            Some(t) => req.header("x-zkv-token", t),
            None => req,
        };
        let resp = req.send().await.context("GUI request")?;
        let status = resp.status().as_u16();
        let text = resp.text().await.context("read GUI response body")?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }

    /// Kill the server and reap it.
    ///
    /// `serve` only shuts down gracefully on Ctrl-C, which a plain `Child`
    /// cannot send, so this is a SIGKILL. That is also worth exercising: the
    /// kernel releases the datadir lock on process death, so the next CLI
    /// command should find nothing to clean up.
    pub fn shutdown(mut self) {
        self.child.kill();
    }
}

/// Pull the session token out of the served `index.html`.
///
/// The server substitutes it into `window.ZKV_TOKEN = "__ZKV_TOKEN__";`, which
/// is exactly how the real frontend gets it. Failing on the un-substituted
/// placeholder matters: that is the shape of breakage this would otherwise
/// sail past, handing every later request a token the server never minted.
fn scrape_token(index: &str) -> Result<String> {
    const NEEDLE: &str = "window.ZKV_TOKEN = \"";
    let token = index
        .split_once(NEEDLE)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(token, _)| token.to_owned())
        .ok_or_else(|| anyhow!("no `{NEEDLE}...` in the served index.html"))?;
    if token.is_empty() || token.contains("__ZKV_TOKEN__") {
        bail!("index.html served an unsubstituted session token: {token:?}");
    }
    Ok(token)
}

// =============================== helpers ===============================

/// JSON-RPC 2.0 call to zebrad; returns the `result` or an error carrying the
/// message.
async fn zebra_rpc_call(url: &str, method: &str, params: Value) -> Result<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let resp = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .context("zebra rpc request")?;
    let envelope: Value = resp.json().await.context("decode zebra rpc response")?;
    if let Some(err) = envelope.get("error").filter(|e| !e.is_null()) {
        bail!("zebra rpc error from {method}: {err}");
    }
    Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
}

fn tail(s: &str, lines: usize) -> String {
    let all: Vec<&str> = s.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The token scrape, against the exact markup the server serves.
    ///
    /// The placeholder case is the one worth pinning: a build that shipped
    /// `index.html` without substituting the token would otherwise hand every
    /// later request a string the server never minted, and the failure would
    /// surface as a pile of confusing 401s rather than as the real problem.
    #[test]
    fn the_token_scrape_reads_a_real_token_and_rejects_a_placeholder() {
        let page = |script: &str| format!("<html><head>{script}</head><body></body></html>");

        let token = scrape_token(&page(
            r#"<script nonce="abc">window.ZKV_TOKEN = "s3cret";</script>"#,
        ))
        .expect("scrape a substituted token");
        assert_eq!(token, "s3cret");

        for bad in [
            r#"<script>window.ZKV_TOKEN = "__ZKV_TOKEN__";</script>"#,
            r#"<script>window.ZKV_TOKEN = "";</script>"#,
        ] {
            assert!(
                scrape_token(&page(bad)).is_err(),
                "an unsubstituted or empty token must be refused: {bad}",
            );
        }
        assert!(
            scrape_token(&page("<script>nothing here</script>")).is_err(),
            "a page with no token at all must be refused",
        );
    }

    /// The lock probe the contention test rests on, exercised against a real
    /// `flock` rather than a mock.
    ///
    /// It works in one process because `flock` is per open file description,
    /// not per process: two separate `open`s conflict with each other. That is
    /// the same non-reentrancy that means no zkv code may hold this lock
    /// across a call that starts a node, and it is what lets this test run
    /// with no chain and no second binary.
    #[test]
    fn the_lock_probe_sees_a_held_datadir_and_a_free_one() {
        let dir = tempfile::tempdir().expect("temp dir");

        // No `.lock` yet: the state before any node has ever run.
        assert!(
            !datadir_lock_held(dir.path()).expect("probe a lockless dir"),
            "a directory with no .lock cannot be held",
        );

        std::fs::write(dir.path().join(".lock"), b"").expect("create .lock");
        assert!(
            !datadir_lock_held(dir.path()).expect("probe an unheld lock"),
            "an existing but unlocked .lock must read as free",
        );

        let held = std::fs::File::open(dir.path().join(".lock")).expect("open .lock");
        held.try_lock().expect("take the lock");
        assert!(
            datadir_lock_held(dir.path()).expect("probe a held lock"),
            "a held .lock must read as held",
        );

        // Releasing makes it free again, so a probe that won the lock earlier
        // cannot have left it stuck.
        held.unlock().expect("release");
        assert!(
            !datadir_lock_held(dir.path()).expect("probe after release"),
            "the lock must read as free once released",
        );
    }
}

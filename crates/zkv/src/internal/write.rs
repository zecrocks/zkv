//! Shared SET/DEL helpers: sign a memo, build a payment-to-self, optionally broadcast.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use anyhow::anyhow;
use zcash_address::ZcashAddress;
use zcash_client_backend::data_api::{wallet::ConfirmationsPolicy, WalletRead};
use zcash_protocol::{
    memo::{Memo, MemoBytes},
    value::Zatoshis,
};
use zip321::{Payment, TransactionRequest};

use crate::{
    config::{Role, WalletConfig},
    data::{get_db_paths, open_wallet_db},
    engine::{Engine, EngineError},
    internal::{
        account::{account_keys, signing_key},
        pending::{self, PendingEntry},
        protocol::{
            bind_comment, build_init_memo, build_memo_with_comment, management_counter,
            own_section, parse_pubkey, parse_text_memo, parse_void, pubkey_bech32, sign_command,
            signed_init_payload, signed_payload, signing_domain, BatchAnchor, ConfigState,
            DataWrite, DropReason, InitState, Op, PendingOp, ReplayResult, Setting, VersionState,
            CONFIG_OFF,
        },
        state::{load_state_for, registry_at_tip, INIT_CONFIRMATIONS},
    },
    ui::format_zec,
};

/// Typed write-path failures that the [`Database`](crate::db::Database) facade
/// maps to structured [`ZkvError`](crate::db::ZkvError) variants.
///
/// Carried as the source of an [`anyhow::Error`] (via `bail!`/`.into()`), so the
/// `anyhow::Result` signatures and the human-readable CLI output are unchanged,
/// while the facade recovers the structured form with `downcast_ref` instead of
/// parsing the message text. Keep each `Display` arm byte-for-byte in sync with
/// what the facade and the producer-side tests expect.
#[derive(Debug)]
pub enum WriteError {
    /// This machine holds only a viewing key (config role is `Watch`).
    WatchOnly { db: String },
    /// The signing key isn't authorized for this data op on this key.
    UnauthorizedData { op: String, key: String },
    /// The database takes open writes, but only under the signer's own section,
    /// and the signing key holds no grant that covers this key.
    OutsideOwnSection { key: String, section: String },
    /// The database has settings in force that this build does not know, so it
    /// cannot tell which writes readers would honor.
    UnsupportedConfig { settings: Vec<String> },
    /// A management op (`OWNER*`/`WRITER*`/`CONFIG`/`VERSION`) was attempted by a
    /// non-owner.
    OwnerOnly { op: String },
    /// No `INIT` memo has been broadcast yet.
    NotInitialized { db: String },
    /// Replay stopped at an off-chain batch whose file is not here, so nothing
    /// signed now could carry the right sequence. Holds the reason.
    BatchUnavailable(String),
    /// `INIT` is broadcast but hasn't reached the write-confirmation threshold.
    Initializing {
        db: String,
        done: u32,
        required: u32,
    },
    /// A `VERSION` memo blocks writes from this (older) client build.
    ClientUpgradeRequired { required: u32, supported: u32 },
    /// The funding wallet can't cover the ZIP-317 fee.
    InsufficientFunds {
        available: u64,
        required: u64,
        pending: u64,
        network: crate::data::Network,
    },
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::WatchOnly { db } => {
                write!(f, "{db:?} is a watch-only database; you can't sign writes")
            }
            WriteError::UnauthorizedData { op, key } => write!(
                f,
                "the signing key is not authorized to {op} {key:?} \
                 (no owner/writer entry, or out of scope)",
            ),
            WriteError::OutsideOwnSection { key, section } => write!(
                f,
                "the signing key is not authorized to write {key:?}; this database takes open \
                 writes only in the signer's own section, i.e. keys like \"{section}<name>\"",
            ),
            WriteError::UnsupportedConfig { settings } => write!(
                f,
                "this database uses settings this build does not support ({}); update zkv to \
                 the latest version",
                settings.join(", "),
            ),
            WriteError::OwnerOnly { op } => write!(
                f,
                "only an owner can run {op}; the signing key is not an owner",
            ),
            WriteError::BatchUnavailable(reason) => write!(
                f,
                "{reason}; until it is fetched, or an owner voids it with `zkv admin batch void`, \
                 this database cannot be written to",
            ),
            WriteError::NotInitialized { db } => write!(
                f,
                "database {db:?} is not yet initialized; broadcast INIT via `zkv init` \
                 (or fund this wallet so `zkv sync` can)",
            ),
            WriteError::Initializing { db, done, required } => write!(
                f,
                "database {db:?} is not yet initialized (INIT seen at {done}/{required} \
                 confirmations; wait {} more block(s))",
                required.saturating_sub(*done),
            ),
            WriteError::ClientUpgradeRequired {
                required,
                supported,
            } => write!(
                f,
                "this database has been upgraded to version {required} and blocks writes for \
                 clients older than that (this build supports up to version {supported}); \
                 update zkv to the latest version",
            ),
            WriteError::InsufficientFunds {
                available,
                required,
                pending,
                network,
            } => {
                if *pending > 0 {
                    write!(
                        f,
                        "Insufficient balance: {available} zats spendable, {required} zats needed \
                         (including fee).\n{pending} zats incoming ({}, confirming). Wait for \
                         confirmations and try again.",
                        format_zec(*pending as i64, *network).trim(),
                    )
                } else {
                    write!(
                        f,
                        "Insufficient balance: {available} zats spendable, {required} zats needed \
                         (including fee).\nSend funds to this database's funding UA (see `zkv show`) \
                         and re-run after they confirm.",
                    )
                }
            }
        }
    }
}

impl std::error::Error for WriteError {}

/// Best-effort append to the per-db pending cache after a successful broadcast.
/// Failure here doesn't fail the user-facing command; the broadcast already
/// succeeded; we'd just lose the "# mempool:" annotation in subsequent reads
/// until either `zkv get --confirmations=0` runs or the tx mines.
fn record_pending(db_name: &str, txid: &str, op: Op, key: &str, value: Option<&str>, memo: &str) {
    let entry = pending_entry(txid, op, key, value, memo);
    if let Err(e) = pending::append(db_name, entry) {
        tracing::warn!("recording pending tx {txid}: {e:#}");
    }
}

fn pending_entry(txid: &str, op: Op, key: &str, value: Option<&str>, memo: &str) -> PendingEntry {
    PendingEntry {
        txid: txid.to_owned(),
        op: op.as_str().to_owned(),
        key: key.to_owned(),
        value: value.map(str::to_owned),
        memo: Some(memo.to_owned()),
        broadcast_at_unix: pending::now_unix(),
    }
}

/// Record the ops of a batch just anchored in `txid`, so that until the anchor
/// is mined they show as in flight and later writes to the same keys take the
/// sequences after theirs.
pub fn record_pending_batch(db_name: &str, txid: &str, memos: &[&str]) {
    let entries = memos
        .iter()
        .filter_map(|memo| Some((memo, parse_text_memo(memo)?)))
        .map(|(memo, cmd)| pending_entry(txid, cmd.op, &cmd.key, cmd.value.as_deref(), memo))
        .collect();
    if let Err(e) = pending::append_all(db_name, entries) {
        tracing::warn!("recording pending batch {txid}: {e:#}");
    }
}

pub struct PreparedWrite {
    pub zkv_addr: String,
    pub recipient_ua: String,
    pub memo_text: String,
    /// What the output carrying the memo pays the database's address, in
    /// zatoshi. Zero for everything but an open write to a database that sets
    /// `min_write_zat`.
    pub pay_zat: u64,
    pub request: TransactionRequest,
}

/// Common setup: read config, decrypt seed, derive signing key + recipient UA.
struct Prep {
    zkv_addr: String,
    /// The database's [`receiver_domain`](crate::internal::protocol::receiver_domain)
    /// (what `ZKV0` signatures bind to; see [`signing_domain`]).
    receiver_hex: String,
    recipient_ua: String,
    sk: secp256k1::SecretKey,
}

fn prepare_common(db_name: &str, signer: Option<&str>) -> anyhow::Result<Prep> {
    let cfg = WalletConfig::read(db_name)?;
    let signer = signer.filter(|s| *s != db_name);
    let Some(signer) = signer else {
        if cfg.role != Role::Admin {
            anyhow::bail!(WriteError::WatchOnly {
                db: db_name.to_owned(),
            });
        }
        let keys = account_keys(&cfg, db_name)?;
        let account_index = keys
            .account_index
            .ok_or_else(|| anyhow!("watch-only account can't sign"))?;
        let sk = signing_key(&cfg, account_index)?;
        return Ok(Prep {
            zkv_addr: keys.zkv_addr,
            receiver_hex: keys.receiver_hex,
            recipient_ua: keys.recipient_ua,
            sk,
        });
    };
    // Writing as another database: the target supplies the receiver, the
    // address and the recipient UA (it may well be watch-only), and the
    // signer supplies the key. The signer's key is its own root key, the
    // `zkvid1...` an owner of the target granted with `roles writer add` or
    // `roles owner add`; whether that grant exists is checked by the caller
    // against the target's replayed registry, exactly as for a root write.
    let keys = account_keys(&cfg, db_name)?;
    let signer_cfg = WalletConfig::read(signer)?;
    if signer_cfg.role != Role::Admin {
        anyhow::bail!(WriteError::WatchOnly {
            db: signer.to_owned(),
        });
    }
    if signer_cfg.network != cfg.network {
        anyhow::bail!(
            "{signer:?} is a {:?} database and {db_name:?} is a {:?} one; a signer must be on the \
             same network as the database it writes to",
            signer_cfg.network,
            cfg.network,
        );
    }
    let signer_keys = account_keys(&signer_cfg, signer)?;
    let account_index = signer_keys
        .account_index
        .ok_or_else(|| anyhow!("watch-only account can't sign"))?;
    let sk = signing_key(&signer_cfg, account_index)?;
    Ok(Prep {
        zkv_addr: keys.zkv_addr,
        receiver_hex: keys.receiver_hex,
        recipient_ua: keys.recipient_ua,
        sk,
    })
}

/// Count this client's distinct in-flight (broadcast, unconfirmed) writes to
/// `key` whose op is in `ops`, so the write path can sign over the *next*
/// version and a writer's own rapid successive same-key writes don't
/// self-conflict (each lands on a fresh version rather than all colliding on
/// `confirmed_version`).
///
/// A transaction can hold several writes to one key (a batch), and each counts.
///
/// Sources, matched up by txid (mirroring `db::merge_pending`): the wallet's
/// mempool view (`result.state[key].pending`, data ops only; management ops
/// aren't projected into key-state) ∪ `pending.toml` rows for this key whose op
/// matches. Trade-off: an in-flight op that never confirms keeps inflating the
/// count until it ages out of `pending.toml` (~1h), stalling later same-key
/// writes; that is the documented optimistic-concurrency wart.
fn inflight_count(db_name: &str, result: &ReplayResult, key: &str, ops: &[&str]) -> u64 {
    // Per transaction, how many of its writes each source saw. They are the same
    // writes, so the larger count is the right one.
    let mut by_txid: HashMap<&str, (u64, u64)> = HashMap::new();
    let seen = result.state.get(key).map_or(&[][..], |ks| &ks.pending);
    for txid in seen.iter().map(PendingOp::txid).filter(|t| !t.is_empty()) {
        by_txid.entry(txid).or_default().0 += 1;
    }
    let local = pending::load(db_name).unwrap_or_default();
    for e in &local {
        if e.key == key && ops.contains(&e.op.as_str()) && !e.txid.is_empty() {
            by_txid.entry(&e.txid).or_default().1 += 1;
        }
    }
    by_txid.values().map(|(a, b)| a.max(b)).sum()
}

/// Data ops that share the per-key replay-protection version.
const DATA_OPS: &[&str] = &["SET", "SETL", "DEL"];
/// Management ops that share the per-target (or, for `CONFIG`, per-setting)
/// replay-protection version.
const MGMT_OPS: &[&str] = &[
    "OWNERADD",
    "OWNERDEL",
    "WRITERADD",
    "WRITERDEL",
    "CONFIG",
    "BATCH",
];

/// The authorization pre-check: refuse to broadcast a data write that readers
/// would drop, and return what the write has to pay (zatoshi) for them to
/// honor it. See [`AuthRegistry::authorize`](crate::internal::protocol::AuthRegistry::authorize).
fn required_payment(result: &ReplayResult, write: &DataWrite<'_>) -> anyhow::Result<u64> {
    result
        .auth
        .authorize(write, &result.config)
        .map_err(|reason| {
            match reason {
                DropReason::OutsideOwnSection => WriteError::OutsideOwnSection {
                    key: write.key.to_owned(),
                    section: own_section(write.signer),
                },
                _ => WriteError::UnauthorizedData {
                    op: write.op.as_str().to_owned(),
                    key: write.key.to_owned(),
                },
            }
            .into()
        })
}

/// Build a single memo output (the unit of a zkv write), paying `value` zatoshi
/// to the database's address. Shared by
/// the single-write path ([`build_request`]) and the batch path
/// ([`prepare_batch`]), which collects many of these into one request.
fn build_payment(recipient_ua: &str, memo_text: &str, pay_zat: u64) -> anyhow::Result<Payment> {
    let recipient =
        ZcashAddress::from_str(recipient_ua).map_err(|e| anyhow!("bad recipient UA: {e}"))?;
    let value = Zatoshis::from_u64(pay_zat).map_err(|e| anyhow!("bad payment amount: {e}"))?;
    Payment::new(
        recipient,
        // An ordinary write is memo-only: a zero-value shielded output (in the
        // database's pool). Zcash imposes no dust threshold on shielded
        // outputs, so the tx only ever costs the fee. An open write is the
        // exception: it pays the database's `min_write_zat` here.
        Some(value),
        Some(MemoBytes::from(Memo::from_str(memo_text)?)),
        None,
        None,
        vec![],
    )
    .map_err(|e| anyhow!("failed to build payment: {e}"))
}

fn build_request(
    recipient_ua: &str,
    memo_text: &str,
    pay_zat: u64,
) -> anyhow::Result<TransactionRequest> {
    let payment = build_payment(recipient_ua, memo_text, pay_zat)?;
    TransactionRequest::new(vec![payment]).map_err(|e| anyhow!("bad tx request: {e}"))
}

/// Sign + build a SET/DEL memo + assemble a `TransactionRequest`. Bails if
/// the database is not yet initialized (the INIT memo has not confirmed at
/// the write threshold) or if this database's signing key lacks the authority
/// to perform `op` on `key`. Does NOT broadcast.
pub fn prepare(
    db_name: &str,
    signer: Option<&str>,
    op: Op,
    key: &str,
    value: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<PreparedWrite> {
    // Refuse writes until INIT has reached the write threshold. Readers will
    // silently drop pre-INIT writes anyway (per the replay rules); failing
    // fast here saves the user a wasted tx fee.
    let result = load_state_for(db_name, INIT_CONFIRMATIONS, false, &[key])?;
    ensure_initialized(db_name, &result.init)?;
    ensure_not_finalized(db_name, result.finalized)?;
    ensure_not_halted(&result)?;
    ensure_client_supported(&result.version)?;
    ensure_config_supported(&result.config)?;

    let mut prep = prepare_common(db_name, signer)?;
    let signer_hex = pubkey_bech32(&crate::internal::protocol::pubkey_of(&prep.sk));
    let key_exists = result
        .state
        .get(key)
        .is_some_and(|ks| ks.confirmed.is_some());
    let write = DataWrite {
        signer: &signer_hex,
        op,
        key,
        key_exists,
    };
    let pay_zat = required_payment(&result, &write)?;

    // Sign over the receiver-bound, version-stamped domain. The version is the
    // confirmed per-key count plus this client's own in-flight writes to `key`,
    // so back-to-back same-key writes each land on a fresh version (readers
    // advance `kv_versions` on pending ops too, so all stay visible).
    let version = result.kv_versions.get(key).copied().unwrap_or(0)
        + inflight_count(db_name, &result, key, DATA_OPS);
    // A first-line comment is signed too: its hash is folded into the domain.
    let domain = bind_comment(&signing_domain(&prep.receiver_hex, op, version), comment);
    let payload = signed_payload(&domain, op, key, value);
    let sig = sign_command(&prep.sk, &payload);
    // Wipe the signing key as soon as we're done with it (best-effort; secp256k1
    // has no zeroize-on-drop) so it doesn't linger in process memory.
    prep.sk.non_secure_erase();
    // The sequence rides on the wire (compact prefix on the signature line) so
    // readers know which version this write referenced without guessing.
    let memo = build_memo_with_comment(op, key, value, version, &sig, comment)?;
    let memo_text = match Memo::try_from(memo)? {
        Memo::Text(t) => t.to_string(),
        _ => unreachable!("we just built a text memo"),
    };
    let request = build_request(&prep.recipient_ua, &memo_text, pay_zat)?;
    Ok(PreparedWrite {
        zkv_addr: prep.zkv_addr,
        recipient_ua: prep.recipient_ua,
        memo_text,
        pay_zat,
        request,
    })
}

/// One data op (`SET`/`SETL`/`DEL`) in a batch write, as handed to the
/// internal layer. Borrows from the caller; the facade builds these from its
/// public `WriteOp`.
pub struct BatchItem<'a> {
    pub op: Op,
    pub key: &'a str,
    pub value: Option<&'a str>,
    /// Optional signed first-line comment for this op's memo.
    pub comment: Option<&'a str>,
}

/// One planned batch op with its resolved replay version and the key-existence
/// flag (as of this op, accounting for earlier ops in the same batch) used for
/// the authorization check.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BatchPlanItem {
    op: Op,
    key: String,
    value: Option<String>,
    comment: Option<String>,
    version: u64,
    key_exists: bool,
}

/// Resolve the per-key replay version (and running key-existence) for each op in
/// a batch. Pure: no I/O, so it is unit-testable in isolation.
///
/// `base(key)` is the version the *first* batch op touching `key` should sign
/// over: the confirmed per-key count plus this client's distinct in-flight
/// txids for the key (the same value the single-write path uses). Each
/// subsequent op on the same key advances a local counter, so two ops on one
/// key in one tx get consecutive versions, exactly as a reader advances
/// `kv_versions` across the outputs of that tx. Distinct keys are independent.
///
/// `key_exists` mirrors how a reader judges create-vs-update *within* the tx: a
/// `SET`/`SETL` earlier in the batch makes a later op on that key see the key as
/// existing; a `DEL` makes a later op see it as absent. Seeded from
/// `confirmed_exists` (keys with a confirmed value at batch start).
fn sequence_versions(
    items: &[BatchItem<'_>],
    mut base: impl FnMut(&str) -> u64,
    confirmed_exists: &HashSet<String>,
) -> Vec<BatchPlanItem> {
    let mut local_count: HashMap<&str, u64> = HashMap::new();
    let mut exists: HashMap<&str, bool> = HashMap::new();
    let mut plan = Vec::with_capacity(items.len());
    for item in items {
        let seen = local_count.get(item.key).copied().unwrap_or(0);
        let version = base(item.key) + seen;
        local_count.insert(item.key, seen + 1);

        let key_exists = exists
            .get(item.key)
            .copied()
            .unwrap_or_else(|| confirmed_exists.contains(item.key));
        // Advance running existence for the next op on this key.
        exists.insert(item.key, matches!(item.op, Op::Set | Op::SetL));

        plan.push(BatchPlanItem {
            op: item.op,
            key: item.key.to_owned(),
            value: item.value.map(str::to_owned),
            comment: item.comment.map(str::to_owned),
            version,
            key_exists,
        });
    }
    plan
}

/// A prepared batch write: one [`TransactionRequest`] carrying N memo
/// outputs (one per op), plus the per-op memo texts so the broadcaster can
/// record one `pending.toml` row per op (all sharing the one txid).
pub struct PreparedBatch {
    pub zkv_addr: String,
    pub recipient_ua: String,
    pub plan_ops: Vec<(Op, String, Option<String>)>,
    pub memo_texts: Vec<String>,
    pub request: TransactionRequest,
}

/// One signed data write of several, before it is given a home: an output of its
/// own in one transaction, or a place in an off-chain batch file.
pub struct SignedWrite {
    pub op: Op,
    pub key: String,
    pub value: Option<String>,
    pub memo_text: String,
    /// What its output has to pay, if it gets one (see [`PreparedWrite::pay_zat`]).
    pub pay_zat: u64,
}

/// Check and sign several data writes that will be replayed in this order.
fn sign_writes(
    db_name: &str,
    signer: Option<&str>,
    ops: &[BatchItem<'_>],
) -> anyhow::Result<(Prep, Vec<SignedWrite>)> {
    if ops.is_empty() {
        anyhow::bail!("empty batch: nothing to write");
    }

    let keys: Vec<&str> = ops.iter().map(|i| i.key).collect();
    let result = load_state_for(db_name, INIT_CONFIRMATIONS, false, &keys)?;
    ensure_initialized(db_name, &result.init)?;
    ensure_not_finalized(db_name, result.finalized)?;
    ensure_not_halted(&result)?;
    ensure_client_supported(&result.version)?;
    ensure_config_supported(&result.config)?;

    let mut prep = prepare_common(db_name, signer)?;
    let signer_hex = pubkey_bech32(&crate::internal::protocol::pubkey_of(&prep.sk));

    // Base version per distinct key (confirmed count + in-flight txids). Memoize
    // so `inflight_count` (which reads pending.toml) runs at most once per key.
    let mut base_cache: HashMap<String, u64> = HashMap::new();
    let base = |key: &str| -> u64 {
        if let Some(v) = base_cache.get(key) {
            return *v;
        }
        let v = result.kv_versions.get(key).copied().unwrap_or(0)
            + inflight_count(db_name, &result, key, DATA_OPS);
        base_cache.insert(key.to_owned(), v);
        v
    };

    let confirmed_exists: HashSet<String> = ops
        .iter()
        .map(|i| i.key)
        .filter(|k| {
            result
                .state
                .get(*k)
                .is_some_and(|ks| ks.confirmed.is_some())
        })
        .map(str::to_owned)
        .collect();

    let plan = sequence_versions(ops, base, &confirmed_exists);

    let mut writes = Vec::with_capacity(plan.len());
    for item in plan {
        // Authorization pre-check per op, judged against existence as of this op
        // (so a create earlier in the batch makes a later write an update).
        let write = DataWrite {
            signer: &signer_hex,
            op: item.op,
            key: &item.key,
            key_exists: item.key_exists,
        };
        // Readers judge each memo on its own output, so every open write in the
        // batch pays the minimum itself.
        let pay_zat = required_payment(&result, &write)?;
        let domain = bind_comment(
            &signing_domain(&prep.receiver_hex, item.op, item.version),
            item.comment.as_deref(),
        );
        let payload = signed_payload(&domain, item.op, &item.key, item.value.as_deref());
        let sig = sign_command(&prep.sk, &payload);
        let memo = build_memo_with_comment(
            item.op,
            &item.key,
            item.value.as_deref(),
            item.version,
            &sig,
            item.comment.as_deref(),
        )?;
        let memo_text = match Memo::try_from(memo)? {
            Memo::Text(t) => t.to_string(),
            _ => unreachable!("we just built a text memo"),
        };
        writes.push(SignedWrite {
            op: item.op,
            key: item.key,
            value: item.value,
            memo_text,
            pay_zat,
        });
    }
    // Wipe the signing key once every op in the batch is signed (best-effort;
    // secp256k1 has no zeroize-on-drop).
    prep.sk.non_secure_erase();
    Ok((prep, writes))
}

/// Sign data writes for an off-chain batch file, without spending anything.
/// Whoever anchors the file vouches for it, so none of them owes a payment.
pub fn sign_batch_ops(
    db_name: &str,
    signer: Option<&str>,
    ops: &[BatchItem<'_>],
) -> anyhow::Result<Vec<String>> {
    let (_, writes) = sign_writes(db_name, signer, ops)?;
    Ok(writes.into_iter().map(|w| w.memo_text).collect())
}

/// Sign + build N SET/DEL memos + assemble ONE `TransactionRequest` (a
/// "sendmany"). Amortizes the expensive setup: one `load_state`, one seed
/// decrypt, and one `inflight_count` per distinct key. Same init/finalized/
/// version-write gates as [`prepare`], checked once for the whole batch. Bails
/// on an empty batch or if this signing key lacks authority for any op. Does NOT
/// broadcast.
pub fn prepare_batch(
    db_name: &str,
    signer: Option<&str>,
    ops: &[BatchItem<'_>],
) -> anyhow::Result<PreparedBatch> {
    let (prep, writes) = sign_writes(db_name, signer, ops)?;
    let mut payments = Vec::with_capacity(writes.len());
    let mut memo_texts = Vec::with_capacity(writes.len());
    let mut plan_ops = Vec::with_capacity(writes.len());
    for w in writes {
        payments.push(build_payment(&prep.recipient_ua, &w.memo_text, w.pay_zat)?);
        memo_texts.push(w.memo_text);
        plan_ops.push((w.op, w.key, w.value));
    }

    let request = TransactionRequest::new(payments).map_err(|e| anyhow!("bad tx request: {e}"))?;
    Ok(PreparedBatch {
        zkv_addr: prep.zkv_addr,
        recipient_ua: prep.recipient_ua,
        plan_ops,
        memo_texts,
        request,
    })
}

/// Sign + build an owner-only management memo (`OWNERADD`/`OWNERDEL`/
/// `WRITERADD`/`WRITERDEL`/`CONFIG`/`FINALIZE`). `target` is the affected pubkey
/// (`zkvid1…` or hex), or the setting's name for `CONFIG`; `arg` is the
/// capability string for `WRITERADD` or the setting's value for `CONFIG`
/// (ignored otherwise). Bails if the database isn't initialized or this signing key is
/// not a current owner. Does NOT broadcast.
pub fn prepare_management(
    db_name: &str,
    signer: Option<&str>,
    op: Op,
    target: &str,
    arg: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<PreparedWrite> {
    debug_assert!(op.is_management(), "prepare_management on a non-mgmt op");
    // Accept a pubkey target as either the canonical `zkvid1…` Bech32m form or
    // raw compressed/uncompressed hex, and normalize to the canonical form. This
    // is the one place CLI/GUI input crosses into the protocol; the wire memo,
    // the signed payload, and the authorization registry all key on the
    // canonical string (`pubkey_bech32`), so we pin it here and use it for
    // everything downstream. Normalizing also means we never broadcast a memo
    // that replay would silently drop as an unparseable target. FINALIZE carries
    // no target, and CONFIG, BATCH and VOID name something else, so there's
    // nothing to parse there.
    let target_str = match op {
        Op::Finalize => String::new(),
        Op::Config | Op::Batch | Op::Void => target.to_owned(),
        _ => {
            let target_pk = parse_pubkey(target).ok_or_else(|| {
                anyhow!(
                    "target {target:?} is not a valid pubkey (expected a zkvid1… key or \
                     compressed hex)"
                )
            })?;
            pubkey_bech32(&target_pk)
        }
    };
    let counter = management_counter(op, &target_str);
    let result = load_state_for(db_name, INIT_CONFIRMATIONS, false, &[&counter])?;
    ensure_initialized(db_name, &result.init)?;
    // A VOID is how an owner gets past a batch nobody can fetch, and it acts at
    // the batch's anchor, so neither the halt nor a later FINALIZE rules it out.
    if op != Op::Void {
        ensure_not_finalized(db_name, result.finalized)?;
        ensure_not_halted(&result)?;
    }
    ensure_client_supported(&result.version)?;
    // CONFIG itself stays possible under a setting this build does not know:
    // turning that setting off is how an owner recovers.
    if op == Op::Config {
        validate_setting(&result.config, &target_str, arg)?;
    } else {
        ensure_config_supported(&result.config)?;
    }

    let mut prep = prepare_common(db_name, signer)?;
    let signer_hex = pubkey_bech32(&crate::internal::protocol::pubkey_of(&prep.sk));
    // A halted replay has not seen the role changes after the missing batch, but
    // readers judge a VOID by the owners where it lands.
    let is_owner = if op == Op::Void {
        registry_at_tip(db_name, INIT_CONFIRMATIONS)?.is_owner(&signer_hex)
    } else {
        result.auth.is_owner(&signer_hex)
    };
    if !is_owner {
        anyhow::bail!(WriteError::OwnerOnly {
            op: op.as_str().to_owned(),
        });
    }
    let value = match op {
        Op::WriterAdd => Some(arg.ok_or_else(|| anyhow!("WRITERADD requires a scope"))?),
        Op::Config => Some(arg.ok_or_else(|| anyhow!("CONFIG requires a value"))?),
        Op::Batch => {
            let anchor = arg.filter(|v| BatchAnchor::parse(&target_str, v).is_some());
            if !result.config.offchain() {
                anyhow::bail!(
                    "this database does not take off-chain batches; an owner turns them on with \
                     `zkv admin config offchain on`"
                );
            }
            Some(anchor.ok_or_else(|| anyhow!("not a valid batch anchor"))?)
        }
        Op::Void => {
            let index = arg.filter(|v| parse_void(&target_str, v).is_some());
            Some(index.ok_or_else(|| {
                anyhow!("VOID takes the anchor's transaction id and its output index")
            })?)
        }
        _ => None,
    };

    // Sign over the receiver-bound domain stamped with the target's version
    // (confirmed count + this client's in-flight management ops to the target),
    // so a verbatim re-broadcast of a stale OWNER*/WRITER* memo recovers the
    // wrong signer once the target's version has advanced.
    let version = result.target_versions.get(&counter).copied().unwrap_or(0)
        + inflight_count(db_name, &result, &target_str, MGMT_OPS);
    let domain = bind_comment(&signing_domain(&prep.receiver_hex, op, version), comment);
    let payload = signed_payload(&domain, op, &target_str, value);
    let sig = sign_command(&prep.sk, &payload);
    // Wipe the signing key as soon as we're done with it (best-effort).
    prep.sk.non_secure_erase();
    let memo = build_memo_with_comment(op, &target_str, value, version, &sig, comment)?;
    let memo_text = match Memo::try_from(memo)? {
        Memo::Text(t) => t.to_string(),
        _ => unreachable!("we just built a text memo"),
    };
    let request = build_request(&prep.recipient_ua, &memo_text, 0)?;
    Ok(PreparedWrite {
        zkv_addr: prep.zkv_addr,
        recipient_ua: prep.recipient_ua,
        memo_text,
        pay_zat: 0,
        request,
    })
}

/// Shared init-state guard: bail with a typed, actionable error unless the
/// database is initialized.
fn ensure_initialized(db_name: &str, init: &InitState) -> anyhow::Result<()> {
    match init {
        InitState::Initialized => Ok(()),
        InitState::Initializing { done, required } => Err(WriteError::Initializing {
            db: db_name.to_owned(),
            done: *done,
            required: *required,
        }
        .into()),
        InitState::Uninitialized => Err(WriteError::NotInitialized {
            db: db_name.to_owned(),
        }
        .into()),
    }
}

/// Refuse any write to a sealed database. A confirmed FINALIZE is a one-way
/// latch; readers drop every subsequent write. We fail fast here instead
/// of wasting a tx fee on a memo nobody will honor.
fn ensure_not_finalized(db_name: &str, finalized: bool) -> anyhow::Result<()> {
    if finalized {
        anyhow::bail!("database {db_name:?} is finalized; no further writes are possible");
    }
    Ok(())
}

/// Shared write-side version guard. Bails if the database has been upgraded
/// past this build's [`MAX_DB_VERSION`](crate::internal::protocol::MAX_DB_VERSION)
/// and the controlling `VERSION` memo blocks writes (`blockwrite`/`blockall`),
/// so an out-of-date client doesn't broadcast a write the new epoch's rules may
/// misinterpret. The facade downcasts the typed
/// [`WriteError::ClientUpgradeRequired`] and surfaces it as
/// `db::ZkvError::ClientUpgradeRequired`.
fn ensure_not_halted(result: &ReplayResult) -> anyhow::Result<()> {
    match &result.halted {
        Some(halted) => Err(WriteError::BatchUnavailable(halted.to_string()).into()),
        None => Ok(()),
    }
}

fn ensure_client_supported(version: &VersionState) -> anyhow::Result<()> {
    if version.blocks_write() {
        return Err(WriteError::ClientUpgradeRequired {
            required: version.version,
            supported: crate::internal::protocol::MAX_DB_VERSION,
        }
        .into());
    }
    Ok(())
}

/// Refuse a data write or role change while a setting this build does not know is
/// in force: it may change which writes readers honor.
fn ensure_config_supported(config: &ConfigState) -> anyhow::Result<()> {
    let settings = config.unsupported();
    if !settings.is_empty() {
        return Err(WriteError::UnsupportedConfig { settings }.into());
    }
    Ok(())
}

/// Check a `CONFIG` before paying for it. Readers fail closed on a setting or
/// value they do not know, so a typo here would lock them all out until it is
/// undone.
fn validate_setting(
    current: &ConfigState,
    setting: &str,
    value: Option<&str>,
) -> anyhow::Result<()> {
    let value = value.ok_or_else(|| anyhow!("CONFIG requires a value"))?;
    match Setting::parse(setting) {
        Some(s) if s.accepts(value) => Ok(()),
        Some(s) => anyhow::bail!("{setting} takes {}, not {value:?}", s.expects()),
        None if value == CONFIG_OFF && current.entries().any(|(k, _)| k == setting) => Ok(()),
        None => anyhow::bail!(
            "unknown setting {setting:?}; the settings are: {}",
            Setting::ALL.map(Setting::as_str).join(", ")
        ),
    }
}

/// Sign + build the INIT memo + assemble a `TransactionRequest`. Skips the
/// init-state guard (this is what gets you out of `Uninitialized`). Does NOT
/// broadcast. The caller is responsible for not double-broadcasting; the next
/// sync will surface the in-flight INIT as `Initializing`.
pub fn prepare_init(db_name: &str) -> anyhow::Result<PreparedWrite> {
    let mut prep = prepare_common(db_name, None)?;
    // INIT binds only the receiver; the wire memo still echoes the human address
    // (advisory, unsigned) so `zkv history` can show the database it claims.
    let payload = signed_init_payload(&prep.receiver_hex);
    let sig = sign_command(&prep.sk, &payload);
    // Wipe the signing key as soon as we're done with it (best-effort).
    prep.sk.non_secure_erase();
    let memo = build_init_memo(&prep.zkv_addr, &sig)?;
    let memo_text = match Memo::try_from(memo)? {
        Memo::Text(t) => t.to_string(),
        _ => unreachable!("we just built a text memo"),
    };
    let request = build_request(&prep.recipient_ua, &memo_text, 0)?;
    Ok(PreparedWrite {
        zkv_addr: prep.zkv_addr,
        recipient_ua: prep.recipient_ua,
        memo_text,
        pay_zat: 0,
        request,
    })
}

/// Broadcast a freshly-built INIT. Caller has already established (a) the DB
/// is in Uninitialized state, and (b) the wallet has spendable funds.
pub async fn broadcast_init(db_name: &str, engine: &Engine) -> anyhow::Result<String> {
    // No `DbLock` here. The node holds zecd's datadir lock, which is the same
    // `.lock` file, and taking ours as well would deadlock against it: `flock`
    // is not reentrant across separate handles, and zkv's own reentrancy
    // registry knows nothing about the node's handle. The node's lock covers
    // this whole span, and its busy-wait preserves the "wait your turn"
    // behaviour every zkv command has always had.
    let prepared = prepare_init(db_name)?;
    tracing::debug!(
        zkv_addr = %prepared.zkv_addr,
        recipient_ua = %prepared.recipient_ua,
        "preparing INIT",
    );
    let txid = engine
        .ship(prepared.request)
        .await
        .map_err(|e| insufficient_from_engine(e, db_name))?;
    // INIT's "key" is the zkv address (matching the confirmed kv_history row),
    // so the History view's per-key filter excludes it but the genesis entry
    // still renders.
    record_pending(
        db_name,
        &txid,
        Op::Init,
        &prepared.zkv_addr,
        None,
        &prepared.memo_text,
    );
    Ok(txid)
}

/// Sync (unless `no_sync`), prepare, broadcast. Returns the broadcast txid.
///
/// `no_sync` only skips the pre-broadcast sync; the memo is still signed
/// and broadcast immediately. No stdout/stderr output; the caller decides
/// how to surface the txid (CLI commands print it; library consumers use
/// the returned string).
// Each argument is a distinct input of one write (where it goes, who signs,
// through which engine, and the op itself); a struct would only move them.
#[allow(clippy::too_many_arguments)]
pub async fn write_and_broadcast(
    db_name: &str,
    signer: Option<&str>,
    engine: &Engine,
    no_sync: bool,
    op: Op,
    key: &str,
    value: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<String> {
    // See `broadcast_init` on why this takes no `DbLock`: the node's datadir
    // lock is the same file, and it spans the sync and the send together.
    if !no_sync {
        engine.sync_to_tip(None).await?;
        // The read paths prune `pending.toml` after their sync; a write-only
        // client (an oracle that only ever calls `set`) never takes one, so
        // without this its pending file is pruned only by the staleness cutoff
        // an hour later, and until then every version this picks treats
        // long-confirmed writes as still in flight.
        crate::internal::sync::after_sync(db_name, engine.connection()).await;
    }

    let prepared = prepare(db_name, signer, op, key, value, comment)?;
    tracing::debug!(
        zkv_addr = %prepared.zkv_addr,
        recipient_ua = %prepared.recipient_ua,
        "preparing {} {}", op.as_str(), key,
    );

    let txid = engine
        .ship(prepared.request)
        .await
        .map_err(|e| insufficient_from_engine(e, signer.unwrap_or(db_name)))?;
    record_pending(db_name, &txid, op, key, value, &prepared.memo_text);
    Ok(txid)
}

/// Sync (unless `no_sync`), prepare, and broadcast a batch of data writes as
/// ONE transaction (a "sendmany"): N memo outputs, one ZIP-317 fee,
/// one txid. Returns the single broadcast txid. `no_sync` only skips the
/// pre-broadcast sync; the batch is still broadcast immediately.
///
/// Records one `pending.toml` row per op, all sharing the one txid (matching
/// `merge_pending`'s dedup-by-txid and the read path's per-output scan).
pub async fn write_many_and_broadcast(
    db_name: &str,
    signer: Option<&str>,
    engine: &Engine,
    no_sync: bool,
    ops: &[BatchItem<'_>],
) -> anyhow::Result<String> {
    // See `broadcast_init` on why this takes no `DbLock`: the node's datadir
    // lock is the same file, and it spans the sync and the send together.
    if !no_sync {
        engine.sync_to_tip(None).await?;
        // The read paths prune `pending.toml` after their sync; a write-only
        // client (an oracle that only ever calls `set`) never takes one, so
        // without this its pending file is pruned only by the staleness cutoff
        // an hour later, and until then every version this picks treats
        // long-confirmed writes as still in flight.
        crate::internal::sync::after_sync(db_name, engine.connection()).await;
    }

    let prepared = prepare_batch(db_name, signer, ops)?;
    tracing::debug!(
        zkv_addr = %prepared.zkv_addr,
        recipient_ua = %prepared.recipient_ua,
        "preparing sendmany of {} ops", prepared.plan_ops.len(),
    );

    let txid = engine
        .ship(prepared.request)
        .await
        .map_err(|e| insufficient_from_engine(e, signer.unwrap_or(db_name)))?;
    for ((op, key, value), memo_text) in prepared.plan_ops.iter().zip(&prepared.memo_texts) {
        record_pending(db_name, &txid, *op, key, value.as_deref(), memo_text);
    }
    Ok(txid)
}

/// Sync (unless `no_sync`), prepare, and broadcast an owner/writer management
/// memo. `target` is the affected pubkey (zkvid1… or hex); `scope` is the
/// capability string for `WRITERADD`. Returns the broadcast txid. `no_sync`
/// only skips the pre-broadcast sync; the memo is still broadcast immediately.
///
/// Management ops are recorded in `pending.toml` with the op name, the target
/// pubkey as the "key", and the scope as the "value"; `merge_pending`
/// only synthesizes data ops, so a pending management op never masquerades as
/// a key/value (its effect only shows once confirmed, like any registry op).
// Each argument is a distinct input of one write (where it goes, who signs,
// through which engine, and the op itself); a struct would only move them.
#[allow(clippy::too_many_arguments)]
pub async fn manage_and_broadcast(
    db_name: &str,
    signer: Option<&str>,
    engine: &Engine,
    no_sync: bool,
    op: Op,
    target: &str,
    scope: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<String> {
    // See `broadcast_init` on why this takes no `DbLock`: the node's datadir
    // lock is the same file, and it spans the sync and the send together.
    if !no_sync {
        engine.sync_to_tip(None).await?;
        // The read paths prune `pending.toml` after their sync; a write-only
        // client (an oracle that only ever calls `set`) never takes one, so
        // without this its pending file is pruned only by the staleness cutoff
        // an hour later, and until then every version this picks treats
        // long-confirmed writes as still in flight.
        crate::internal::sync::after_sync(db_name, engine.connection()).await;
    }

    let prepared = prepare_management(db_name, signer, op, target, scope, comment)?;
    tracing::debug!(
        zkv_addr = %prepared.zkv_addr,
        recipient_ua = %prepared.recipient_ua,
        "preparing {} {target}", op.as_str(),
    );

    let txid = engine
        .ship(prepared.request)
        .await
        .map_err(|e| insufficient_from_engine(e, signer.unwrap_or(db_name)))?;
    record_pending(db_name, &txid, op, target, scope, &prepared.memo_text);
    Ok(txid)
}

/// `(spendable, pending)` for this database, in zatoshis.
///
/// Both come from one wallet summary, since every caller wants them together
/// and opening the wallet database twice to read one number each would be
/// wasteful. `(0, 0)` when the wallet has never been scanned.
fn balances_zats(db_name: &str) -> anyhow::Result<(u64, u64)> {
    let cfg = WalletConfig::read(db_name)?;
    let (_, db_data_path) = get_db_paths(db_name)?;
    let db_data = open_wallet_db(db_data_path, cfg.network)?;
    let summary = match db_data.get_wallet_summary(ConfirmationsPolicy::default())? {
        Some(s) => s,
        None => return Ok((0, 0)),
    };
    let mut spendable: u64 = 0;
    let mut pending: u64 = 0;
    for b in summary.account_balances().values() {
        spendable += u64::from(b.spendable_value());
        pending += u64::from(b.value_pending_spendability());
        pending += u64::from(b.change_pending_confirmation());
        pending += u64::from(b.unshielded_balance().total());
    }
    Ok((spendable, pending))
}

/// Rewrite the engine's "insufficient funds" into the structured
/// [`WriteError::InsufficientFunds`] the facade and its consumers expect.
///
/// The node reports the amounts behind a `-6` in process
/// (`EngineError::Rpc::funds`), so the numbers come from the wallet that
/// actually refused the send: `required` is what the input selector needed
/// including the real fee, not an estimate of it.
///
/// zkv falls back to reading its own balances when the node cannot say. Each
/// amount is optional upstream, deliberately: a genuine zero and "not known
/// here" are different answers, and only the fallback should be reached for
/// the latter. `required` then reverts to [`MIN_WRITE_FEE_ZATS`], which for a
/// zkv write is a faithful floor (a memo output is normally zero-value, so the
/// whole requirement is the fee) but understates a write that has to spend
/// several notes or pay a `min_write_zat`.
pub(crate) fn insufficient_from_engine(err: EngineError, db_name: &str) -> anyhow::Error {
    let EngineError::Rpc {
        code,
        ref message,
        ref funds,
    } = err
    else {
        return err.into();
    };
    if code != crate::engine::codes::INSUFFICIENT_FUNDS {
        return err.into();
    }
    let network = WalletConfig::read(db_name)
        .map(|c| c.network)
        .unwrap_or(crate::data::Network::Main);

    // Pending is the node's when it spoke: value awaiting confirmations, its
    // own change included. Mature transparent coinbase is deliberately left
    // out, as `balances_zats` leaves it out: it is spendable only through
    // `z_shieldcoinbase`, so counting it would promise funds no write can use.
    let reported = funds.as_ref().and_then(|f| {
        Some((
            f.available?,
            f.required?,
            f.pending_incoming.saturating_add(f.pending_change),
        ))
    });

    let (available, required, pending) = match reported {
        Some(amounts) => {
            tracing::debug!(%message, "the node reported the amounts behind its refusal");
            amounts
        }
        None => {
            let (available, pending) = balances_zats(db_name).unwrap_or((0, 0));
            tracing::debug!(
                %message,
                "the node did not report amounts; falling back to local balances",
            );
            (available, MIN_WRITE_FEE_ZATS, pending)
        }
    };

    WriteError::InsufficientFunds {
        available,
        required,
        pending,
        network,
    }
    .into()
}

/// The ZIP-317 fee for the smallest possible zkv write: one shielded input,
/// one zero-value memo output, one change output. The fallback `required`
/// for the case where the node refuses a send without saying how much it
/// needed; see [`insufficient_from_engine`].
const MIN_WRITE_FEE_ZATS: u64 = 10_000;

/// Sign and print a data memo (`SET`/`SETL`/`DEL`) only, no sync, no
/// broadcast. Backs `zkv sign set` / `zkv sign del`.
pub fn write_and_print(
    db_name: &str,
    signer: Option<&str>,
    op: Op,
    key: &str,
    value: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<()> {
    let prepared = prepare(db_name, signer, op, key, value, comment)?;
    print_prepared(op, key, &prepared);
    Ok(())
}

/// Sign and print an owner/writer management memo (`OWNER*`/`WRITER*`) only;
/// no sync, no broadcast. Backs `zkv sign owner …` / `zkv sign writer …`.
/// `target` is the affected pubkey; `scope` is the capability string for
/// `WRITERADD` (ignored otherwise).
pub fn manage_and_print(
    db_name: &str,
    signer: Option<&str>,
    op: Op,
    target: &str,
    scope: Option<&str>,
    comment: Option<&str>,
) -> anyhow::Result<()> {
    let prepared = prepare_management(db_name, signer, op, target, scope, comment)?;
    print_prepared(op, target, &prepared);
    Ok(())
}

/// Print a prepared (but un-broadcast) memo: human-readable framing on stderr,
/// the raw memo text on stdout so it can be piped to a relaying wallet.
fn print_prepared(op: Op, key: &str, prepared: &PreparedWrite) {
    eprintln!("zkv {} {} → {}", op.as_str(), key, prepared.zkv_addr);
    eprintln!("  recipient (single-pool UA): {}", prepared.recipient_ua);
    eprintln!();
    eprintln!("--- begin zkv memo ---");
    println!("{}", prepared.memo_text);
    eprintln!("--- end zkv memo ---");
    eprintln!();
    if prepared.pay_zat == 0 {
        eprintln!("Send a zero-value (memo-only) shielded payment to the recipient UA above with this exact memo.");
    } else {
        eprintln!(
            "Send a shielded payment of at least {} zatoshi to the recipient UA above with this \
             exact memo; with less, readers ignore the write.",
            prepared.pay_zat
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::protocol::{BlockSet, MAX_DB_VERSION};

    fn item<'a>(op: Op, key: &'a str, value: Option<&'a str>) -> BatchItem<'a> {
        BatchItem {
            op,
            key,
            value,
            comment: None,
        }
    }

    fn exists(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    /// Each (version, key_exists) pair, for terse assertions.
    fn vx(plan: &[BatchPlanItem]) -> Vec<(u64, bool)> {
        plan.iter().map(|p| (p.version, p.key_exists)).collect()
    }

    #[test]
    fn empty_batch_yields_empty_plan() {
        let plan = sequence_versions(&[], |_| 0, &exists(&[]));
        assert!(plan.is_empty());
    }

    #[test]
    fn distinct_keys_use_independent_bases() {
        // base(a)=0, base(b)=5; each first-touch op signs over its own base.
        let items = [item(Op::Set, "a", Some("1")), item(Op::Set, "b", Some("2"))];
        let plan = sequence_versions(&items, |k| if k == "b" { 5 } else { 0 }, &exists(&[]));
        assert_eq!(
            plan.iter().map(|p| p.version).collect::<Vec<_>>(),
            vec![0, 5]
        );
    }

    #[test]
    fn same_key_gets_consecutive_versions() {
        // Two ops on one key in one tx advance the local counter from the base.
        let items = [
            item(Op::Set, "a", Some("1")),
            item(Op::Set, "a", Some("2")),
            item(Op::Del, "a", None),
        ];
        let plan = sequence_versions(&items, |_| 2, &exists(&["a"]));
        assert_eq!(
            plan.iter().map(|p| p.version).collect::<Vec<_>>(),
            vec![2, 3, 4],
        );
    }

    #[test]
    fn in_batch_create_makes_later_op_an_update() {
        // confirmed_exists empty: first Set is a create (key_exists=false), the
        // following Del sees the key created earlier in the batch.
        let items = [item(Op::Set, "a", Some("1")), item(Op::Del, "a", None)];
        let plan = sequence_versions(&items, |_| 0, &exists(&[]));
        assert_eq!(vx(&plan), vec![(0, false), (1, true)]);
    }

    #[test]
    fn in_batch_del_makes_later_set_a_create() {
        // confirmed_exists {a}: first Del sees it (key_exists=true); the later
        // Set re-creates it (key_exists=false).
        let items = [item(Op::Del, "a", None), item(Op::Set, "a", Some("1"))];
        let plan = sequence_versions(&items, |_| 0, &exists(&["a"]));
        assert_eq!(vx(&plan), vec![(0, true), (1, false)]);
    }

    #[test]
    fn interleaved_keys_track_per_key_state() {
        // a, b, a: a's counter advances across the gap, b is independent.
        let items = [
            item(Op::Set, "a", Some("1")),
            item(Op::Set, "b", Some("2")),
            item(Op::Set, "a", Some("3")),
        ];
        let plan = sequence_versions(&items, |_| 0, &exists(&[]));
        assert_eq!(
            plan.iter()
                .map(|p| (p.key.as_str(), p.version))
                .collect::<Vec<_>>(),
            vec![("a", 0), ("b", 0), ("a", 1)],
        );
    }

    // These pin the *producer* side of the error contract the facade's
    // classifiers depend on (see the matching tests in `db.rs`): if any of
    // these messages is reworded, the structured `ZkvError` the facade returns
    // silently degrades to `ZkvError::Other`.

    #[test]
    fn ensure_initialized_initializing_message() {
        let init = InitState::Initializing {
            done: 1,
            required: 3,
        };
        let msg = format!("{:#}", ensure_initialized("demo", &init).unwrap_err());
        assert!(msg.contains("is not yet initialized"), "{msg}");
        assert!(msg.contains("INIT seen at 1/3"), "{msg}");
    }

    #[test]
    fn ensure_initialized_uninitialized_message() {
        let msg = format!(
            "{:#}",
            ensure_initialized("demo", &InitState::Uninitialized).unwrap_err()
        );
        assert!(msg.contains("is not yet initialized"), "{msg}");
        assert!(!msg.contains("INIT seen at"), "{msg}");
    }

    #[test]
    fn ensure_initialized_passes_when_initialized() {
        assert!(ensure_initialized("demo", &InitState::Initialized).is_ok());
    }

    #[test]
    fn ensure_client_supported_blockwrite_message() {
        let v = VersionState {
            version: MAX_DB_VERSION + 1,
            blocks: BlockSet::parse("blockwrite").unwrap(),
        };
        let msg = format!("{:#}", ensure_client_supported(&v).unwrap_err());
        assert!(msg.contains("blocks writes for clients older"), "{msg}");
        assert!(
            msg.contains(&format!("upgraded to version {}", MAX_DB_VERSION + 1)),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("supports up to version {MAX_DB_VERSION}")),
            "{msg}"
        );
    }

    #[test]
    fn ensure_client_supported_passes_when_not_blocking() {
        let v = VersionState {
            version: MAX_DB_VERSION,
            blocks: BlockSet::parse("warn").unwrap(),
        };
        assert!(ensure_client_supported(&v).is_ok());
    }

    #[test]
    fn validate_setting_refuses_what_readers_would_not_understand() {
        let mut current = ConfigState::default();
        let check = |c: &ConfigState, k, v| validate_setting(c, k, Some(v));
        assert!(check(&current, "open_namespaces", "on").is_ok());
        assert!(check(&current, "min_write_zat", "1000").is_ok());
        assert!(check(&current, "min_write_zat", "0.1").is_err());
        assert!(check(&current, "open_namespace", "on").is_err());
        assert!(validate_setting(&current, "open_namespaces", None).is_err());

        // A setting from a newer build can be turned off, only when it is on.
        assert!(check(&current, "not_invented_yet", "off").is_err());
        current.apply("not_invented_yet", "on");
        assert!(check(&current, "not_invented_yet", "off").is_ok());
        assert!(check(&current, "not_invented_yet", "on").is_err());
        assert!(ensure_config_supported(&current).is_err());
    }

    #[test]
    fn required_payment_prices_open_writes_and_explains_refusals() {
        let me = pubkey_bech32(
            &secp256k1::SecretKey::from_secret_bytes([7; 32])
                .unwrap()
                .public_key(),
        );
        let mine = format!("{}a", own_section(&me));
        let write = |key| DataWrite {
            signer: &me,
            op: Op::Set,
            key,
            key_exists: false,
        };
        let mut state = ReplayResult::default();
        let refusal = |s: &ReplayResult, key| {
            required_payment(s, &write(key))
                .unwrap_err()
                .downcast::<WriteError>()
                .unwrap()
        };
        assert!(matches!(
            refusal(&state, &mine),
            WriteError::UnauthorizedData { .. }
        ));
        state.config.apply("open_namespaces", "on");
        assert_eq!(required_payment(&state, &write(&mine)).unwrap(), 0);
        state.config.apply("min_write_zat", "1000");
        assert_eq!(required_payment(&state, &write(&mine)).unwrap(), 1000);
        assert!(matches!(
            refusal(&state, "plain"),
            WriteError::OutsideOwnSection { section, .. } if section == own_section(&me)
        ));
    }

    #[test]
    fn build_request_rejects_bad_recipient() {
        let err = build_request("not-a-zcash-address", "ZKV0 SET k v", 0).unwrap_err();
        assert!(format!("{err:#}").contains("bad recipient UA"));
    }

    /// The node's own numbers are preferred over zkv's local reading, and the
    /// fee estimate is only a fallback.
    ///
    /// `available`/`required` are optional upstream on purpose: a genuine zero
    /// and "not known here" are different answers, so a partial report must
    /// fall back rather than present a confident zero. These cases run without
    /// a database, so the fallback's local balance read fails and lands on
    /// `(0, 0)`; what is asserted is which branch was taken.
    #[test]
    fn insufficient_funds_prefers_the_amounts_the_node_reported() {
        use crate::engine::InsufficientFunds;

        let rpc = |funds: Option<InsufficientFunds>| EngineError::Rpc {
            code: crate::engine::codes::INSUFFICIENT_FUNDS,
            message: "Insufficient funds".into(),
            funds,
        };
        let mapped = |e: EngineError| {
            let err = insufficient_from_engine(e, "no-such-database-for-this-test");
            match err.downcast::<WriteError>() {
                Ok(WriteError::InsufficientFunds {
                    available,
                    required,
                    pending,
                    ..
                }) => (available, required, pending),
                other => panic!("expected a structured insufficient-funds error, got {other:?}"),
            }
        };

        // `InsufficientFunds` is `#[non_exhaustive]`, so it is built by
        // mutation rather than with a struct literal.
        let funds = |available, required, pending_incoming, pending_change| {
            let mut f = InsufficientFunds::default();
            f.available = available;
            f.required = required;
            f.pending_incoming = pending_incoming;
            f.pending_change = pending_change;
            // Never spendable by an ordinary send, so it must not be counted.
            f.mature_coinbase = 999_999;
            f
        };

        // Fully reported: the node's figures, with both pending buckets summed
        // and the mature coinbase left out.
        assert_eq!(
            mapped(rpc(Some(funds(Some(7_000), Some(10_000), 300, 40)))),
            (7_000, 10_000, 340),
        );

        // No detail at all, and a partial report: both take the fallback, so
        // `required` is zkv's fee floor rather than a confident zero.
        assert_eq!(mapped(rpc(None)), (0, MIN_WRITE_FEE_ZATS, 0));
        assert_eq!(
            mapped(rpc(Some(funds(Some(7_000), None, 0, 0)))),
            (0, MIN_WRITE_FEE_ZATS, 0),
        );

        // Another code carries through untouched: only `-6` has these amounts.
        let other = insufficient_from_engine(
            EngineError::Rpc {
                code: crate::engine::codes::UNKNOWN_WALLET,
                message: "no such wallet".into(),
                funds: None,
            },
            "no-such-database-for-this-test",
        );
        assert!(other.downcast::<WriteError>().is_err());
    }
}

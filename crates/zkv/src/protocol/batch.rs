//! Off-chain batches: one on-chain `BATCH` memo that stands for a file of
//! ordinary signed data memos kept on Arweave, and the `VOID` that cancels one.
//!
//! The rule everything here serves: every reader reaches the same state, or
//! says it cannot. A reader that lacks a batch's file therefore stops at the
//! anchor ([`HaltedBatch`]); it never skips the batch and carries on.

use super::*;

/// The largest batch file, in bytes. An anchor that declares more is malformed,
/// so no reader can be made to download without bound.
pub const MAX_BATCH_BYTES: u32 = 1 << 20;

/// First token pair of a batch file.
const FILE_MAGIC: &str = "ZKV0 FILE ";

const ARWEAVE_SCHEME: &str = "ar://";

/// Length of an Arweave id: 32 bytes in unpadded base64url.
const ARWEAVE_ID_LEN: usize = 43;

/// What a `BATCH` memo commits to: `ZKV0 BATCH <sha256> <len> <count>
/// <locator>...`. The hash identifies the file wherever it is found, so a
/// locator is only a hint about where to look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchAnchor {
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
    /// The file's exact length in bytes.
    pub len: u32,
    /// How many ops the file holds.
    pub count: u32,
    /// Where the file is, as written. At least one is an `ar://` address:
    /// readers replay a batch forever, so it has to live in permanent storage.
    pub locators: Vec<String>,
}

impl BatchAnchor {
    /// The anchor for `file`, stored on Arweave as `arweave_id`.
    pub fn for_file(file: &[u8], arweave_id: &str) -> anyhow::Result<Self> {
        let count = parse_batch_file(file).ok_or_else(|| anyhow!("not a valid batch file"))?;
        let anchor = BatchAnchor {
            sha256: hex::encode(Sha256::digest(file)),
            len: u32::try_from(file.len())?,
            count: u32::try_from(count.len())?,
            locators: vec![format!("{ARWEAVE_SCHEME}{arweave_id}")],
        };
        if anchor.arweave_ids().next().is_none() {
            bail!("{arweave_id:?} is not an Arweave id ({ARWEAVE_ID_LEN} base64url characters)");
        }
        Ok(anchor)
    }

    /// Parse the memo's `key` (the hash) and `value` (everything after it).
    /// Strict: one meaning has one wire form.
    pub fn parse(key: &str, value: &str) -> Option<Self> {
        let mut tokens = value.split(' ');
        let len = canonical_u32(tokens.next()?)?;
        let count = canonical_u32(tokens.next()?)?;
        let locators: Vec<String> = tokens.map(str::to_owned).collect();
        let permanent = locators.iter().any(|l| {
            l.strip_prefix(ARWEAVE_SCHEME)
                .is_some_and(|id| !id.is_empty())
        });
        (is_hex32(key)
            && (1..=MAX_BATCH_BYTES).contains(&len)
            && count > 0
            && permanent
            && locators.iter().all(|l| !l.is_empty()))
        .then(|| BatchAnchor {
            sha256: key.to_owned(),
            len,
            count,
            locators,
        })
    }

    /// The memo's `value`; its `key` is [`BatchAnchor::sha256`].
    pub fn to_value(&self) -> String {
        format!("{} {} {}", self.len, self.count, self.locators.join(" "))
    }

    /// The ids this build can fetch. A locator in a form it does not know is
    /// skipped here rather than making the anchor malformed, so that builds
    /// which do know it still agree that the batch counts.
    pub fn arweave_ids(&self) -> impl Iterator<Item = &str> {
        self.locators.iter().filter_map(|l| {
            l.strip_prefix(ARWEAVE_SCHEME).filter(|id| {
                id.len() == ARWEAVE_ID_LEN
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        })
    }

    /// The file's ops, or `None` when the file is not a valid batch of `count`
    /// ops. Everyone who has the file agrees on that, so an invalid file is
    /// dropped, unlike a missing one.
    fn ops(&self, file: &[u8]) -> Option<Vec<String>> {
        parse_batch_file(file).filter(|ops| ops.len() == self.count as usize)
    }
}

/// The batch a `VOID <txid> <output_index>` memo names, from its `key` and
/// `value`. It names the `BATCH` memo and not the file, so voiding one anchor
/// leaves another anchor of the same file alone.
pub fn parse_void(key: &str, value: &str) -> Option<(String, u32)> {
    Some((
        is_hex32(key).then(|| key.to_owned())?,
        canonical_u32(value)?,
    ))
}

fn canonical_u32(s: &str) -> Option<u32> {
    s.parse().ok().filter(|n: &u32| n.to_string() == s)
}

fn is_hex32(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Encode signed data memos, in order, as a batch file:
///
/// ```text
/// ZKV0 FILE <count>
/// <byte_len>
/// <memo, exactly byte_len bytes>
/// ...
/// ```
///
/// Each memo is what the author would have broadcast on its own, signature
/// included, so whoever anchors the file cannot change it.
pub fn encode_batch_file(ops: &[String]) -> anyhow::Result<Vec<u8>> {
    let mut out = format!("{FILE_MAGIC}{}\n", ops.len());
    for op in ops {
        if !is_data_memo(op) {
            bail!("only signed SET, SETL and DEL memos can go in a batch: {op:?}");
        }
        out.push_str(&format!("{}\n{op}\n", op.len()));
    }
    if ops.is_empty() {
        bail!("a batch needs at least one op");
    }
    if out.len() > MAX_BATCH_BYTES as usize {
        bail!(
            "the batch is {} bytes; the limit is {MAX_BATCH_BYTES}, so split it",
            out.len()
        );
    }
    Ok(out.into_bytes())
}

/// Parse a batch file into its memos. `None` unless the whole file is well
/// formed and every op in it is a data memo.
pub fn parse_batch_file(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.len() > MAX_BATCH_BYTES as usize {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let (count, mut rest) = text.strip_prefix(FILE_MAGIC)?.split_once('\n')?;
    let count = canonical_u32(count)?;
    let mut ops = Vec::new();
    while !rest.is_empty() {
        let (len, body) = rest.split_once('\n')?;
        let len = canonical_u32(len)? as usize;
        let op = body.get(..len)?;
        rest = body.get(len..)?.strip_prefix('\n')?;
        if !is_data_memo(op) {
            return None;
        }
        ops.push(op.to_owned());
    }
    (count > 0 && ops.len() == count as usize).then_some(ops)
}

fn is_data_memo(text: &str) -> bool {
    parse_text_memo(text).is_some_and(|cmd| cmd.op.is_data())
}

/// A memo's place in the chain, which is also its place in the replay order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoPosition {
    /// `None` while unmined.
    pub height: Option<u32>,
    /// Display-order txid hex.
    pub txid: String,
    pub output_index: u32,
}

impl MemoPosition {
    /// Replay order: height, then the txid's internal (reversed) bytes, then
    /// output index, with unmined memos last.
    fn order(&self) -> (u32, Vec<u8>, u32) {
        let mut txid = hex::decode(&self.txid).unwrap_or_default();
        txid.reverse();
        (self.height.unwrap_or(u32::MAX), txid, self.output_index)
    }

    pub(crate) fn is_after(&self, other: &MemoPosition) -> bool {
        self.order() > other.order()
    }
}

/// A mined memo, as [`collect_voids`] reads it.
pub struct MinedMemo<'a> {
    pub text: &'a str,
    pub at: MemoPosition,
    /// Deep enough for the reader's confirmation threshold.
    pub confirmed: bool,
    /// Buried past reorg depth, so the persisted snapshot may rely on it.
    pub settled: bool,
}

/// A mined `VOID` signed by someone who owned the database at that point,
/// collected ahead of replay by [`collect_voids`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchVoid {
    /// The anchor it cancels.
    pub txid: String,
    pub output_index: u32,
    pub at: MemoPosition,
    /// See [`MinedMemo::confirmed`].
    pub confirmed: bool,
    /// See [`MinedMemo::settled`].
    pub settled: bool,
}

impl BatchVoid {
    /// Whether this cancels the batch anchored at `anchor`.
    pub(crate) fn cancels(&self, anchor: &MemoPosition) -> bool {
        self.txid == anchor.txid
            && self.output_index == anchor.output_index
            && self.at.is_after(anchor)
    }
}

/// Find the `VOID`s that count among `memos` (mined, in chain order), and the
/// registry once all of them have been replayed. `seed` is the state just before
/// the first one.
///
/// This is what lets a reader get past a batch whose file is gone: a file holds
/// data writes only ([`parse_batch_file`]), and no rule about who owns the
/// database looks at data, so ownership is known at every point in the chain
/// whether or not the files are. Every reader therefore agrees on who owned the
/// database where a `VOID` stands. Letting a file, or a data write, change the
/// registry would break that.
pub fn collect_voids<'a>(
    memos: impl IntoIterator<Item = MinedMemo<'a>>,
    seed: Option<ReplayResult>,
    receiver: &str,
    pk: &secp256k1::PublicKey,
) -> (Vec<BatchVoid>, AuthRegistry) {
    let mut acc = seed.unwrap_or_default();
    let folder = Folder::new(receiver, pk, BatchContext::NONE);
    let mut voids = Vec::new();
    for memo in memos {
        let Some(cmd) = parse_text_memo(memo.text).filter(|c| !c.op.is_data() && c.op != Op::Batch)
        else {
            continue;
        };
        let row = MemoRow {
            text: memo.text,
            at: &memo.at,
            status: &WriteStatus::Confirmed,
            block_time: None,
            paid: 0,
        };
        let mut honored = false;
        folder.fold(&row, &mut acc, |_, outcome, _, _| {
            honored = outcome == RowOutcome::Applied;
        });
        if cmd.op != Op::Void || !honored {
            continue;
        }
        if let Some((txid, output_index)) = parse_void(&cmd.key, cmd.value.as_deref().unwrap_or(""))
        {
            voids.push(BatchVoid {
                txid,
                output_index,
                at: memo.at,
                confirmed: memo.confirmed,
                settled: memo.settled,
            });
        }
    }
    (voids, acc.auth)
}

/// Where replay gets batch files from.
pub trait BatchFiles {
    /// The bytes whose SHA-256 is `sha256`, or `None` if they are not held
    /// locally. Implementations must have checked the hash.
    fn load(&self, sha256: &str) -> Option<Vec<u8>>;
}

/// No files: replay halts at the first batch.
pub struct NoBatchFiles;

impl BatchFiles for NoBatchFiles {
    fn load(&self, _: &str) -> Option<Vec<u8>> {
        None
    }
}

/// What replay needs beyond the memo stream to honor batches.
#[derive(Clone, Copy)]
pub struct BatchContext<'a> {
    pub files: &'a dyn BatchFiles,
    /// What [`collect_voids`] found in the stream, wherever it stands.
    pub voids: &'a [BatchVoid],
}

impl BatchContext<'static> {
    /// Halts at the first batch.
    pub const NONE: BatchContext<'static> = BatchContext {
        files: &NoBatchFiles,
        voids: &[],
    };
}

/// What to do at an honored anchor.
pub(crate) enum BatchVerdict {
    /// Replay these memos here.
    Replay(Vec<String>),
    /// An owner cancelled the batch.
    Voided,
    /// The file is not a valid batch.
    Invalid,
    /// The file is not held locally.
    Missing,
}

impl BatchContext<'_> {
    pub(crate) fn voids_of<'v>(
        &'v self,
        at: &'v MemoPosition,
    ) -> impl Iterator<Item = &'v BatchVoid> {
        self.voids.iter().filter(move |v| v.cancels(at))
    }

    /// Judge an anchor by its file alone.
    pub(crate) fn open(&self, anchor: &BatchAnchor) -> BatchVerdict {
        match self.files.load(&anchor.sha256) {
            None => BatchVerdict::Missing,
            Some(file) if file.len() != anchor.len as usize => BatchVerdict::Invalid,
            Some(file) => match anchor.ops(&file) {
                Some(ops) => BatchVerdict::Replay(ops),
                None => BatchVerdict::Invalid,
            },
        }
    }
}

/// The batch a replay stopped at because its file is not held locally. State
/// reads as of just before the anchor until the file is fetched or an owner
/// voids the batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HaltedBatch {
    pub anchor: BatchAnchor,
    pub at: MemoPosition,
}

impl fmt::Display for HaltedBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the file of the batch anchored in {}:{}",
            self.at.txid, self.at.output_index
        )?;
        if let Some(height) = self.at.height {
            write!(f, " (block {height})")?;
        }
        write!(
            f,
            " could not be fetched from {}",
            self.anchor.locators.join(", ")
        )
    }
}

/// Which batch a write came from, and its place in the file (from 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchRef {
    pub sha256: String,
    pub index: u32,
}

use super::*;

/// The value that turns any setting off, i.e. returns it to its default.
///
/// It works for *every* setting name, including ones this build does not know,
/// so an owner can always undo a setting that locks older clients out.
pub const CONFIG_OFF: &str = "off";

/// The value that turns a boolean setting on.
const CONFIG_ON: &str = "on";

/// Prefix of a setting's entry in the management replay counters
/// (`target_versions`), whose other entries are `zkvid1…` target pubkeys.
const CONFIG_VERSION_PREFIX: &str = "config:";

/// The same for a batch, counted by its file's hash. This is what stops anyone
/// from bringing a voided batch back by broadcasting its anchor again.
const BATCH_VERSION_PREFIX: &str = "batch:";

/// A database setting this build understands, changed by `ZKV0 CONFIG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Setting {
    /// `open_namespaces on`: any signer may write keys under its own section,
    /// `~<its zkvid>/…`, without a grant. See [`own_section`].
    OpenNamespaces,
    /// `min_write_zat <n>`: a write that relies on `open_namespaces` only
    /// counts if its own output carries at least `n` zatoshi. The output pays
    /// the database's address, so the payment goes to the database's operator.
    /// Owners and granted writers are exempt.
    MinWriteZat,
    /// `offchain on`: owners may anchor files of signed writes kept on Arweave
    /// (`BATCH`), and every reader must fetch and replay them.
    Offchain,
}

impl Setting {
    /// Every setting this build understands, in display order.
    pub const ALL: [Setting; 3] = [
        Setting::OpenNamespaces,
        Setting::MinWriteZat,
        Setting::Offchain,
    ];

    /// The setting's name on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Setting::OpenNamespaces => "open_namespaces",
            Setting::MinWriteZat => "min_write_zat",
            Setting::Offchain => "offchain",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Setting::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The values the setting takes, for help and error text.
    pub fn expects(self) -> &'static str {
        match self {
            Setting::OpenNamespaces | Setting::Offchain => "`on` or `off`",
            Setting::MinWriteZat => "a whole number of zatoshi, or `off`",
        }
    }

    /// Whether this build can honor `value`. Strict about spelling (`on`, not
    /// `ON`; no leading zeros), so one meaning has one wire form.
    pub fn accepts(self, value: &str) -> bool {
        value == CONFIG_OFF
            || match self {
                Setting::OpenNamespaces | Setting::Offchain => value == CONFIG_ON,
                Setting::MinWriteZat => parse_zat(value).is_some(),
            }
    }
}

/// A canonical, in-range zatoshi amount.
fn parse_zat(value: &str) -> Option<u64> {
    let n: u64 = value.parse().ok()?;
    (n <= zcash_protocol::value::MAX_MONEY && n.to_string() == value).then_some(n)
}

/// The database's settings, projected from confirmed `CONFIG` memos. A fresh
/// database has none, which is every setting at its default (off).
///
/// Holds every setting exactly as its owner wrote it, including names and
/// values this build does not understand. Those cannot be ignored: a setting
/// can change which writes count, so a client that skipped one would show state
/// the database's other readers disagree with. [`ConfigState::unsupported`]
/// lists them and callers refuse to read or write while it is non-empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigState(BTreeMap<String, String>);

impl ConfigState {
    /// Apply one confirmed, owner-signed `CONFIG` memo. Last write wins;
    /// [`CONFIG_OFF`] clears the setting.
    pub fn apply(&mut self, setting: &str, value: &str) {
        if value == CONFIG_OFF {
            self.0.remove(setting);
        } else {
            self.0.insert(setting.to_owned(), value.to_owned());
        }
    }

    /// Every setting that is not at its default, as `(name, wire value)`.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The wire value of `setting`, [`CONFIG_OFF`] when it is at its default.
    pub fn value(&self, setting: Setting) -> &str {
        self.0
            .get(setting.as_str())
            .map_or(CONFIG_OFF, String::as_str)
    }

    /// Whether any signer may write under its own section.
    pub fn open_namespaces(&self) -> bool {
        self.value(Setting::OpenNamespaces) == CONFIG_ON
    }

    /// Whether owners may anchor off-chain batches.
    pub fn offchain(&self) -> bool {
        self.value(Setting::Offchain) == CONFIG_ON
    }

    /// The least an open write must pay, in zatoshi. 0 when unset.
    pub fn min_write_zat(&self) -> u64 {
        parse_zat(self.value(Setting::MinWriteZat)).unwrap_or(0)
    }

    /// The settings in force that this build cannot honor, as `name value`:
    /// an unknown name, or a known one with a value from a newer protocol.
    pub fn unsupported(&self) -> Vec<String> {
        self.entries()
            .filter(|(k, v)| !Setting::parse(k).is_some_and(|s| s.accepts(v)))
            .map(|(k, v)| format!("{k} {v}"))
            .collect()
    }
}

/// The section of the key space that belongs to `signer` (a canonical
/// `zkvid1…`) in a database with `open_namespaces on`: `~<signer>/`.
pub fn own_section(signer: &str) -> String {
    format!("~{signer}/")
}

/// Whether `key` names something inside `signer`'s own section. The section
/// itself (nothing after the `/`) is not a key in it.
pub fn in_own_section(signer: &str, key: &str) -> bool {
    key.strip_prefix('~')
        .and_then(|k| k.strip_prefix(signer))
        .and_then(|k| k.strip_prefix('/'))
        .is_some_and(|rest| !rest.is_empty())
}

/// The entry in the management replay counters (`target_versions`) that a
/// management op's wire `key` counts against: the target pubkey as written, or
/// for `CONFIG` and `BATCH` the setting or file hash behind a prefix no pubkey
/// can carry, so no kind can advance another's counter.
pub(crate) fn management_counter(op: Op, key: &str) -> String {
    match op {
        Op::Config => format!("{CONFIG_VERSION_PREFIX}{key}"),
        Op::Batch => format!("{BATCH_VERSION_PREFIX}{key}"),
        _ => key.to_owned(),
    }
}

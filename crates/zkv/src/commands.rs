//! Flat command surface: one file per subcommand under src/commands/.

pub(crate) mod address;
pub(crate) mod admin;
pub(crate) mod balance;
pub(crate) mod connection_args;
pub(crate) mod del;
pub(crate) mod fleet;
pub(crate) mod get;
pub(crate) mod glob;
#[cfg(feature = "gui")]
pub(crate) mod gui;
#[cfg(feature = "gui")]
pub(crate) mod gui_browser;
pub(crate) mod history;
pub(crate) mod init;
pub(crate) mod inspect;
pub(crate) mod keys;
pub(crate) mod list;
pub(crate) mod migrate;
pub(crate) mod owner;
pub(crate) mod remove;
pub(crate) mod restore;
pub(crate) mod roles;
pub(crate) mod send;
pub(crate) mod set;
pub(crate) mod shallow;
pub(crate) mod show;
pub(crate) mod sign;
pub(crate) mod signer_args;
pub(crate) mod sync;
pub(crate) mod use_db;
pub(crate) mod verify;
pub(crate) mod watch;
pub(crate) mod writer;

/// After loading state, gate a read-path command on what the database asks of
/// its clients: its settings and its required protocol version. Bails if it uses
/// a setting this build does not know (the state shown could be wrong), or if
/// the controlling `VERSION` memo blocks reads (`blockread`/`blockall`) for this
/// out-of-date client; otherwise prints an upgrade warning to stderr when the
/// database is merely newer than this build.
pub(crate) fn gate_read(
    state: &crate::internal::protocol::ReplayResult,
    db_name: &str,
) -> anyhow::Result<()> {
    crate::db::require_supported_config(&state.config)?;
    let version = &state.version;
    if version.blocks_read() {
        anyhow::bail!(
            "database {db_name:?} has been upgraded to version {} and blocks reads for this \
             client (which supports up to version {}); update zkv to the latest version",
            version.version,
            crate::internal::protocol::MAX_DB_VERSION,
        );
    }
    if let Some(halted) = &state.halted {
        eprintln!("warning: {halted}; showing the database as it was before that batch");
    }
    if let Some(warning) = version.upgrade_warning() {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

/// Should a read/sync command skip the network scan because the database
/// disabled syncing for this client version (`blocksync`/`blockall`)? Prints a
/// notice and returns `true` when so. Consults only the promoted snapshot
/// version (cheap, no sync), so a freshly-broadcast `blocksync` still allows
/// one more scan until it buries past `SAFE_DEPTH`.
pub(crate) fn blocksync_skip(db_name: &str) -> anyhow::Result<bool> {
    let cached = crate::internal::state::cached_version(db_name)?;
    if cached.blocks_sync() {
        eprintln!(
            "# note: this database disabled syncing for clients older than version {}; \
             showing cached state, update zkv",
            cached.version,
        );
        Ok(true)
    } else {
        Ok(false)
    }
}

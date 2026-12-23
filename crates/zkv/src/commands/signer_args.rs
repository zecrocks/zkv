//! `--as <db>`: write to a database as a delegated signer.
//!
//! Shared by every command that signs a write (`set`, `del`, `sign`, `roles`,
//! `admin finalize`). See [`crate::db::Database::signing_as`].

use clap::Args;

use crate::{
    db::{Database, ZkvError},
    remote::ConnectionArgs,
};

#[derive(Debug, Clone, Args)]
pub(crate) struct SignerArgs {
    /// Sign with another local admin database's key, and pay the fee from its
    /// wallet, instead of this database's own. The signer's root key (its
    /// `zkvid1...`, see `zkv inspect`) must hold an owner or writer grant here.
    /// Lets a watch-only database be written to without its seed.
    #[arg(long = "as", value_name = "SIGNER_DB")]
    pub signer: Option<String>,
}

impl SignerArgs {
    /// Open `name` for writing: with the delegated signer when `--as` was
    /// given, and failing fast (before any status line is printed) when
    /// nothing on this machine can sign for it.
    pub(crate) fn open(&self, name: &str, conn: ConnectionArgs) -> anyhow::Result<Database> {
        let database = Database::open(name, conn)?;
        let database = match self.signer.as_deref() {
            Some(signer) => database.signing_as(signer)?,
            None => database,
        };
        if !database.can_sign() {
            return Err(ZkvError::WatchOnly.into());
        }
        Ok(database)
    }
}

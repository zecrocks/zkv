use clap::{Args, Subcommand};

use crate::{
    data::resolve_db,
    internal::{
        protocol::Op,
        write::{manage_and_print, write_and_print},
    },
};

/// `zkv sign <op> …`: sign a memo and print it without broadcasting.
///
/// Produces the exact signed memo text for any write opcode so it can be
/// relayed through a separately-funded wallet (or the faucet). Authorization
/// is enforced at sign time exactly as it would be on broadcast, so an
/// unauthorized signer fails fast instead of emitting a memo readers drop.
#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,

    /// Sign with another local admin database's key instead of this
    /// database's own (see `zkv set --as`). The signer's root key must hold
    /// an owner or writer grant here.
    #[arg(long = "as", value_name = "SIGNER_DB", global = true)]
    signer: Option<String>,

    /// A one-line comment to sign into the memo, above the command (why a
    /// value changed, who asked). Readers see it in `zkv history`.
    #[arg(long, global = true)]
    comment: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Sign a SET memo (auto-promotes to SETL for empty/newline values).
    Set(SetArgs),
    /// Sign a DEL memo.
    Del(DelArgs),
    /// Sign an owner-management memo (add/remove). Owner-only.
    Owner(OwnerArgs),
    /// Sign a scoped-writer memo (add/remove). Owner-only.
    Writer(WriterArgs),
    /// Sign a FINALIZE memo (permanently seal the database). Owner-only.
    Finalize,
    /// Sign a CONFIG memo (change a database setting). Owner-only.
    Config {
        /// The setting's name (see `zkv admin config --help`).
        setting: String,
        /// The new value; `off` returns the setting to its default.
        value: String,
    },
}

#[derive(Debug, Args)]
struct SetArgs {
    /// The key to set.
    key: String,
    /// The value to set.
    value: String,
}

#[derive(Debug, Args)]
struct DelArgs {
    /// The key to delete.
    key: String,
}

#[derive(Debug, Args)]
struct OwnerArgs {
    #[command(subcommand)]
    action: OwnerAction,
}

#[derive(Debug, Subcommand)]
enum OwnerAction {
    /// Sign an OWNERADD (grant/re-affirm owner authority).
    Add { pubkey: String },
    /// Sign an OWNERDEL (revoke owner authority).
    Remove { pubkey: String },
}

#[derive(Debug, Args)]
struct WriterArgs {
    #[command(subcommand)]
    action: WriterAction,
}

#[derive(Debug, Subcommand)]
enum WriterAction {
    /// Sign a WRITERADD (grant/overwrite a scoped writer).
    Add {
        pubkey: String,
        /// Capability scope: a comma-separated subset of CREATE,UPDATE,DESTROY.
        scope: String,
        /// Confine the grant to one key prefix (whole `/` segments).
        #[arg(long, value_name = "PREFIX")]
        prefix: Option<String>,
    },
    /// Sign a WRITERDEL (revoke a writer entirely).
    Remove { pubkey: String },
}

impl Command {
    pub(crate) fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        let signer = self.signer.as_deref();
        let comment = self.comment.as_deref();
        match self.action {
            Action::Set(a) => {
                // Auto-promote to SETL for empty / newline-containing values;
                // see `commands/set.rs` for the rationale.
                let op = Op::set_for_value(&a.value);
                write_and_print(&name, signer, op, &a.key, Some(&a.value), comment)
            }
            Action::Del(a) => write_and_print(&name, signer, Op::Del, &a.key, None, comment),
            Action::Owner(o) => match o.action {
                OwnerAction::Add { pubkey } => {
                    manage_and_print(&name, signer, Op::OwnerAdd, &pubkey, None, comment)
                }
                OwnerAction::Remove { pubkey } => {
                    manage_and_print(&name, signer, Op::OwnerDel, &pubkey, None, comment)
                }
            },
            Action::Writer(w) => match w.action {
                WriterAction::Add {
                    pubkey,
                    scope,
                    prefix,
                } => {
                    let scope =
                        crate::commands::writer::parse_writer_scope(&scope, prefix.as_deref())?;
                    manage_and_print(
                        &name,
                        signer,
                        Op::WriterAdd,
                        &pubkey,
                        Some(&scope.to_wire()),
                        comment,
                    )
                }
                WriterAction::Remove { pubkey } => {
                    manage_and_print(&name, signer, Op::WriterDel, &pubkey, None, comment)
                }
            },
            Action::Config { setting, value } => {
                manage_and_print(&name, signer, Op::Config, &setting, Some(&value), comment)
            }
            Action::Finalize => manage_and_print(&name, signer, Op::Finalize, "", None, comment),
        }
    }
}

use clap::{Args, Subcommand};

use crate::{
    commands::{connection_args::ConnectionCliArgs, signer_args::SignerArgs},
    data::resolve_db,
    db::{KeyPrefix, Scope},
    ui,
};

/// `zkv roles writer <add|remove>`: manage scoped writers.
///
/// Owner-only. A writer may write only within its scope (`CREATE`, `UPDATE`,
/// `DESTROY`; "CRUD minus R", since reads are public). `add` sets the scope
/// wholesale; a later `add` for the same key replaces it. `remove` revokes
/// the writer entirely.
#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Grant (or overwrite) a writer with the given capability scope.
    Add(AddArgs),
    /// Revoke a writer entirely.
    Remove(RemoveArgs),
}

#[derive(Debug, Args)]
struct AddArgs {
    /// The writer's public key: a zkvid1… key (canonical) or raw compressed hex.
    pubkey: String,

    /// Capability scope: a comma-separated subset of CREATE,UPDATE,DESTROY.
    /// CREATE = set a new key; UPDATE = overwrite an existing key;
    /// DESTROY = delete a key.
    scope: String,

    /// Confine the grant to one key prefix, matched on whole `/` segments:
    /// `--prefix users/alice` covers `users/alice` and `users/alice/…`, not
    /// `users/alicex`. Without it the writer may write any key its scope allows.
    #[arg(long, value_name = "PREFIX")]
    prefix: Option<String>,

    #[command(flatten)]
    connection: ConnectionCliArgs,

    #[command(flatten)]
    signer: SignerArgs,
}

#[derive(Debug, Args)]
struct RemoveArgs {
    /// The writer's public key (a zkvid1… key or raw compressed hex).
    pubkey: String,

    #[command(flatten)]
    connection: ConnectionCliArgs,

    #[command(flatten)]
    signer: SignerArgs,
}

impl Command {
    pub(crate) async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        match self.action {
            Action::Add(a) => {
                let scope = parse_writer_scope(&a.scope, a.prefix.as_deref())?;
                let database = a.signer.open(&name, a.connection.into_inner())?;
                ui::arrow(format!(
                    "{} {} [{}]  {}",
                    ui::bold("WRITERADD"),
                    a.pubkey,
                    scope.to_wire(),
                    ui::dim("broadcasting…"),
                ));
                let txid = database.grant_writer(&a.pubkey, &scope).await?;
                ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
                println!("{txid}");
            }
            Action::Remove(a) => {
                let database = a.signer.open(&name, a.connection.into_inner())?;
                ui::arrow(format!(
                    "{} {}  {}",
                    ui::bold("WRITERDEL"),
                    a.pubkey,
                    ui::dim("broadcasting…"),
                ));
                let txid = database.revoke_writer(&a.pubkey).await?;
                ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
                println!("{txid}");
            }
        }
        Ok(())
    }
}

/// Parse a writer grant from the CLI's two inputs: the capability list and an
/// optional `--prefix`. Shared by `roles writer add` and `sign writer add`.
pub(crate) fn parse_writer_scope(scope: &str, prefix: Option<&str>) -> anyhow::Result<Scope> {
    let caps = Scope::parse(scope)
        .filter(|s| s.prefix().is_none())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid scope {scope:?}: expected a comma-separated subset of \
                 CREATE,UPDATE,DESTROY"
            )
        })?;
    match prefix {
        None => Ok(caps),
        Some(p) => {
            let prefix = KeyPrefix::normalize(p).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid prefix {p:?}: expected a key path such as users/alice \
                     (no whitespace, no empty segment; leave --prefix out to allow every key)"
                )
            })?;
            Ok(caps.with_prefix(prefix))
        }
    }
}

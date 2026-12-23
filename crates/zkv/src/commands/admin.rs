use clap::{Args, Subcommand};

use crate::{
    commands::{connection_args::ConnectionCliArgs, signer_args::SignerArgs},
    data::resolve_db,
    db::{Database, Setting},
    ui,
};

/// `zkv admin <action>`: owner-only database-administration actions.
///
/// `config` shows and changes the database's settings; `finalize` permanently seals the database; `sign` and `verify` are the
/// offline memo-signing and memo-verification tools.
#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Permanently seal the database against all future writes. Owner-only.
    Finalize(FinalizeArgs),

    /// Show the database's settings, or change one (owner-only).
    #[command(after_long_help = CONFIG_HELP)]
    Config(ConfigArgs),

    /// Sign a memo for any write opcode and print it without broadcasting.
    Sign(crate::commands::sign::Command),

    /// Verify the signature on a raw zkv memo (full check against an imported db).
    Verify(crate::commands::verify::Command),
}

const CONFIG_HELP: &str = "\
Settings (all `off` by default; `off` returns any of them to that):

  open_namespaces on
      Anyone may write keys under their own section, `~<their zkvid>/...`, by
      signing with that key. Owners keep full control of every key.

  min_write_zat <zatoshi>
      An open write only counts if it pays this much to the database's own
      address, on top of the network fee. Owners and granted writers never pay.

A change applies to the writes that come after it on chain, once it confirms.";

#[derive(Debug, Args)]
struct ConfigArgs {
    /// The setting to show or change. Leave it out to list them all.
    setting: Option<String>,

    /// The new value. Leave it out to show the current one.
    #[arg(requires = "setting")]
    value: Option<String>,

    /// Don't sync first when showing settings; report last-known state.
    #[arg(long, conflicts_with = "value")]
    offline: bool,

    /// Minimum confirmations for a change to count when showing settings.
    #[arg(short = 'c', long, default_value_t = 3)]
    confirmations: u32,

    #[command(flatten)]
    connection: ConnectionCliArgs,

    #[command(flatten)]
    signer: SignerArgs,
}

#[derive(Debug, Args)]
struct FinalizeArgs {
    /// Skip the confirmation prompt.
    #[arg(short, long)]
    yes: bool,

    #[command(flatten)]
    connection: ConnectionCliArgs,

    #[command(flatten)]
    signer: SignerArgs,
}

impl Command {
    pub(crate) async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        match self.action {
            Action::Finalize(a) => a.run(db).await,
            Action::Config(a) => a.run(db).await,
            Action::Sign(c) => c.run(db),
            Action::Verify(c) => c.run(db).await,
        }
    }
}

impl ConfigArgs {
    async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        let connection = self.connection.into_inner();

        if let (Some(setting), Some(value)) = (&self.setting, &self.value) {
            let database = self.signer.open(&name, connection)?;
            ui::arrow(format!(
                "{}  {setting} {value}  {}",
                ui::bold("CONFIG"),
                ui::dim("broadcasting…")
            ));
            let txid = database.set_config(setting, value).await?;
            ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
            println!("{txid}");
            return Ok(());
        }

        let database = Database::open(&name, connection)?;
        if !self.offline {
            database.sync().await?;
        }
        // Not gated on unsupported settings: this is where an owner finds out
        // which one to turn off.
        let config = database.config(self.confirmations)?;
        if let Some(setting) = &self.setting {
            let value = config.entries().find(|(k, _)| k == setting);
            match (value, Setting::parse(setting)) {
                (Some((_, v)), _) => println!("{v}"),
                (None, Some(known)) => println!("{}", config.value(known)),
                (None, None) => anyhow::bail!("unknown setting {setting:?}"),
            }
            return Ok(());
        }
        for setting in Setting::ALL {
            println!("{} {}", setting.as_str(), config.value(setting));
        }
        for (setting, value) in config.entries() {
            if Setting::parse(setting).is_none() {
                println!("{setting} {value}");
            }
        }
        for unsupported in config.unsupported() {
            ui::warn(format!(
                "this build does not support `{unsupported}`; update zkv to read this database"
            ));
        }
        Ok(())
    }
}

impl FinalizeArgs {
    async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        let connection = self.connection.into_inner();
        let database = self.signer.open(&name, connection)?;

        if !self.yes {
            ui::warn(format!(
                "Finalize database {name:?}? This permanently seals it, no further \
                 writes will EVER be possible, by anyone. This cannot be undone."
            ));
            eprint!("{}", ui::bold("Type 'y' to confirm [y/N]: "));
            use std::io::{BufRead, Write};
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            if line.trim().to_lowercase() != "y" {
                ui::failure("Aborted.");
                return Ok(());
            }
        }

        ui::arrow(format!(
            "{}  {}",
            ui::bold("FINALIZE"),
            ui::dim("broadcasting…")
        ));
        let txid = database.finalize().await?;
        ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
        println!("{txid}");
        Ok(())
    }
}

use clap::{Args, Subcommand};

use anyhow::Context;

use crate::{
    commands::{connection_args::ConnectionCliArgs, signer_args::SignerArgs},
    data::resolve_db,
    db::{BatchEntry, Database, RowOutcome, Setting, WriteOp},
    ui,
};

/// `zkv admin <action>`: owner-only database-administration actions.
///
/// `config` shows and changes the database's settings; `batch` handles off-chain
/// batches; `finalize` permanently seals the database; `sign` and `verify` are the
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

    /// Write many keys for one on-chain memo, from a file kept on Arweave.
    #[command(after_long_help = BATCH_HELP)]
    Batch(BatchArgs),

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

  offchain on
      Owners may put batches of writes in files on Arweave (see `zkv admin batch
      --help`). Every reader then has to download those files, so this makes the
      database depend on them staying available.

A change applies to the writes that come after it on chain, once it confirms.";

const BATCH_HELP: &str = "\
Needs `zkv admin config offchain on` first.

  1. zkv admin batch build writes.jsonl --out batch.zkv
  2. Upload batch.zkv to Arweave as it is, and note its id.
  3. zkv admin batch anchor batch.zkv <id>
     This refuses until Arweave has confirmed the file, about 20 minutes later.

writes.jsonl holds one write per line, replayed in that order:

  {\"set\": \"key\", \"value\": \"v\"}       (and optionally \"comment\": \"why\")
  {\"del\": \"key\"}
  {\"signed\": \"ZKV0 SET ...\"}         a memo someone else signed

If a file is ever lost, readers stop just before its batch. `zkv admin batch
void` cancels the batch so they can carry on without it. Any current owner can.";

#[derive(Debug, Args)]
struct BatchArgs {
    #[command(subcommand)]
    action: BatchAction,
}

#[derive(Debug, Subcommand)]
enum BatchAction {
    /// Sign a list of writes into a batch file. Broadcasts nothing.
    Build {
        /// JSON lines, one write each; `-` reads stdin.
        input: String,

        /// Where to write the batch file.
        #[arg(short, long)]
        out: std::path::PathBuf,

        /// Don't sync first; sign against last-known state.
        #[arg(long)]
        offline: bool,

        #[command(flatten)]
        connection: ConnectionCliArgs,

        #[command(flatten)]
        signer: SignerArgs,
    },

    /// Show what each write in a batch file would do if it were anchored now.
    Check {
        file: std::path::PathBuf,

        /// Don't sync first; check against last-known state.
        #[arg(long)]
        offline: bool,

        #[command(flatten)]
        connection: ConnectionCliArgs,
    },

    /// Put a batch on chain, once its file is on Arweave. Owner-only.
    Anchor {
        file: std::path::PathBuf,

        /// The Arweave id the file was uploaded as.
        arweave_id: String,

        #[command(flatten)]
        connection: ConnectionCliArgs,

        #[command(flatten)]
        signer: SignerArgs,
    },

    /// Cancel an anchored batch, for good. Owner-only.
    Void {
        /// The transaction that anchored it (see `zkv history --output json`).
        txid: String,

        /// The output index of its memo in that transaction.
        output_index: u32,

        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,

        #[command(flatten)]
        connection: ConnectionCliArgs,

        #[command(flatten)]
        signer: SignerArgs,
    },
}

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
            Action::Batch(a) => a.run(db).await,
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

/// Ask for a `y` on stdin, saying so when it is not given.
fn confirmed() -> anyhow::Result<bool> {
    use std::io::{BufRead, Write};
    eprint!("{}", ui::bold("Type 'y' to confirm [y/N]: "));
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let yes = line.trim().eq_ignore_ascii_case("y");
    if !yes {
        ui::failure("Aborted.");
    }
    Ok(yes)
}

impl BatchArgs {
    async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        match self.action {
            BatchAction::Build {
                input,
                out,
                offline,
                connection,
                signer,
            } => {
                let text = if input == "-" {
                    std::io::read_to_string(std::io::stdin())?
                } else {
                    std::fs::read_to_string(&input).with_context(|| format!("read {input}"))?
                };
                let entries = parse_entries(&text)?;
                let database = signer.open(&name, connection.into_inner())?;
                if !offline {
                    database.sync().await?;
                }
                let file = database.build_batch(&entries)?;
                report_dropped(&database, &file)?;
                std::fs::write(&out, &file).with_context(|| format!("write {}", out.display()))?;
                ui::success(format!(
                    "{} writes, {} bytes, in {}",
                    entries.len(),
                    file.len(),
                    out.display()
                ));
                eprintln!("  Upload it to Arweave as it is, then `zkv admin batch anchor`.");
            }
            BatchAction::Check {
                file,
                offline,
                connection,
            } => {
                let bytes = read_batch(&file)?;
                let database = Database::open(&name, connection.into_inner())?;
                if !offline {
                    database.sync().await?;
                }
                for op in database.check_batch(&bytes)? {
                    let outcome = match op.outcome {
                        RowOutcome::Dropped(reason) => format!("dropped: {reason}"),
                        _ => "applied".to_owned(),
                    };
                    println!("{}\t{outcome}", op.key);
                }
            }
            BatchAction::Anchor {
                file,
                arweave_id,
                connection,
                signer,
            } => {
                let bytes = read_batch(&file)?;
                let database = signer.open(&name, connection.into_inner())?;
                database.sync().await?;
                report_dropped(&database, &bytes)?;
                ui::arrow(format!(
                    "{}  {arweave_id}  {}",
                    ui::bold("BATCH"),
                    ui::dim("broadcasting…")
                ));
                let txid = database.anchor_batch(&bytes, &arweave_id).await?;
                ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
                println!("{txid}");
            }
            BatchAction::Void {
                txid,
                output_index,
                yes,
                connection,
                signer,
            } => {
                let database = signer.open(&name, connection.into_inner())?;
                if !yes {
                    ui::warn(format!(
                        "Void the batch anchored in {txid}:{output_index}? Everything it wrote \
                         disappears for every reader. This cannot be undone."
                    ));
                    if !confirmed()? {
                        return Ok(());
                    }
                }
                ui::arrow(format!(
                    "{}  {}",
                    ui::bold("VOID"),
                    ui::dim("broadcasting…")
                ));
                let void_txid = database.void_batch(&txid, output_index).await?;
                ui::success(format!("broadcast tx {}", ui::short_hash(&void_txid)));
                println!("{void_txid}");
            }
        }
        Ok(())
    }
}

fn read_batch(path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("read {}", path.display()))
}

/// Warn about the ops of a batch that readers would drop as things stand.
fn report_dropped(database: &Database, file: &[u8]) -> anyhow::Result<()> {
    for op in database.check_batch(file)? {
        if let RowOutcome::Dropped(reason) = op.outcome {
            ui::warn(format!(
                "readers will drop the write to {:?}: {reason}",
                op.key
            ));
        }
    }
    Ok(())
}

/// The JSON-lines input of `batch build`.
fn parse_entries(text: &str) -> anyhow::Result<Vec<BatchEntry>> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Line {
        Set(SetLine),
        Del(DelLine),
        Signed(SignedLine),
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SetLine {
        set: String,
        value: String,
        comment: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DelLine {
        del: String,
        comment: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SignedLine {
        signed: String,
    }

    let lines = text.lines().enumerate();
    lines
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| {
            let line: Line = serde_json::from_str(line).map_err(|_| {
                anyhow::anyhow!(
                    "line {}: expected {{\"set\":..,\"value\":..}}, {{\"del\":..}} or \
                     {{\"signed\":..}}",
                    i + 1
                )
            })?;
            let (op, comment) = match line {
                Line::Signed(l) => return Ok(BatchEntry::Signed(l.signed)),
                Line::Set(l) => (WriteOp::set(l.set, l.value), l.comment),
                Line::Del(l) => (WriteOp::del(l.del), l.comment),
            };
            Ok(BatchEntry::Write(match comment {
                Some(c) => op.with_comment(c),
                None => op,
            }))
        })
        .collect()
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
            if !confirmed()? {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_input_takes_each_kind_of_line_and_names_a_bad_one() {
        let text = "{\"set\":\"a\",\"value\":\"1\",\"comment\":\"why\"}\n\n\
                    {\"del\":\"b\"}\n{\"signed\":\"ZKV0 DEL c\\nff\"}\n";
        assert_eq!(
            parse_entries(text).unwrap(),
            [
                BatchEntry::Write(WriteOp::set("a", "1").with_comment("why")),
                BatchEntry::Write(WriteOp::del("b")),
                BatchEntry::Signed("ZKV0 DEL c\nff".into()),
            ]
        );
        // A misspelt field must not be ignored: it would change what is signed.
        let e = parse_entries("{\"del\":\"b\"}\n{\"set\":\"a\",\"value\":\"1\",\"coment\":\"x\"}");
        assert!(e.unwrap_err().to_string().starts_with("line 2:"));
    }
}

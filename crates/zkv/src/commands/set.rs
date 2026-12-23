use clap::Args;

use crate::{
    commands::{connection_args::ConnectionCliArgs, signer_args::SignerArgs},
    data::resolve_db,
    ui,
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    /// The key to set.
    key: String,

    /// The value to set.
    value: String,

    #[command(flatten)]
    connection: ConnectionCliArgs,

    #[command(flatten)]
    signer: SignerArgs,

    /// Skip the pre-broadcast sync (still broadcasts immediately, just
    /// doesn't refresh the wallet first). Use when you control sync timing.
    #[arg(long = "no-sync", alias = "offline")]
    no_sync: bool,

    /// A one-line comment to sign into the memo (why the value changed, who
    /// asked). Readers see it in `zkv history`; it uses memo space.
    #[arg(long)]
    comment: Option<String>,
}

impl Command {
    pub(crate) async fn run(self, db: Option<String>) -> anyhow::Result<()> {
        let name = resolve_db(db.as_deref())?;
        let connection = self.connection.into_inner();
        // Fails fast when nothing here can sign, before printing the broadcast
        // status line, so the only output is the error (not a stray
        // "broadcasting…" line).
        let database = self.signer.open(&name, connection)?;
        ui::arrow(format!(
            "{} {}  {}",
            ui::bold("SET"),
            self.key,
            ui::dim("broadcasting…"),
        ));
        let txid = match self.comment.as_deref() {
            Some(c) => {
                database
                    .set_with_comment(&self.key, &self.value, c, self.no_sync)
                    .await?
            }
            None if self.no_sync => database.set_no_sync(&self.key, &self.value).await?,
            None => database.set(&self.key, &self.value).await?,
        };
        ui::success(format!("broadcast tx {}", ui::short_hash(&txid)));
        println!("{txid}");
        Ok(())
    }
}

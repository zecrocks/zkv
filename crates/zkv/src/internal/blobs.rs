//! Off-chain batch files: the local cache, and fetching what it lacks.
//!
//! Files are kept by hash under `<db>/blobs/`, beside the snapshot rather than
//! in it, so rebuilding the snapshot does not download them again. Whatever a
//! gateway answers is checked against the hash on chain, so a gateway can
//! withhold a file but cannot change one.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use futures_util::{stream, StreamExt};
use sha2::{Digest, Sha256};

use crate::{
    data::db_dir,
    internal::protocol::{BatchAnchor, BatchFiles, MAX_BATCH_BYTES},
    remote::ConnectionArgs,
};

/// Where Arweave files are read from, in the order tried. Each serves the raw
/// bytes of a transaction, or of an item bundled inside one, at `/raw/<id>`, and
/// answers questions about it at `/graphql`.
const GATEWAYS: &[&str] = &["https://arweave.net", "https://turbo-gateway.com"];

/// Comma-separated replacement for [`GATEWAYS`].
const GATEWAYS_ENV: &str = "ZKV_ARWEAVE_GATEWAYS";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How many Arweave blocks deep a file has to be before it is anchored: about 20
/// minutes. Gateways serve an upload well before Arweave has accepted it, and one
/// that never makes it into a block disappears again.
const ARWEAVE_CONFIRMATIONS: u64 = 10;

/// Files downloaded at once.
const FETCH_CONCURRENCY: usize = 4;

/// The batch files one database holds locally.
pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    pub fn open(db_name: &str) -> anyhow::Result<Self> {
        Ok(BlobStore {
            dir: db_dir(db_name)?.join("blobs"),
        })
    }

    pub fn has(&self, sha256: &str) -> bool {
        self.dir.join(sha256).exists()
    }

    /// Keep `bytes`, returning their hash. Written aside and renamed, so a
    /// crash never leaves half a file under its final name.
    pub fn store(&self, bytes: &[u8]) -> anyhow::Result<String> {
        let sha256 = hex::encode(Sha256::digest(bytes));
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let tmp = self
            .dir
            .join(format!("{sha256}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, self.dir.join(&sha256))
            .with_context(|| format!("rename {}", tmp.display()))?;
        Ok(sha256)
    }
}

impl BatchFiles for BlobStore {
    /// A file that no longer matches its name is removed, so that the next sync
    /// downloads it again.
    fn load(&self, sha256: &str) -> Option<Vec<u8>> {
        let path = self.dir.join(sha256);
        let bytes = std::fs::read(&path).ok()?;
        if hex::encode(Sha256::digest(&bytes)) == sha256 {
            return Some(bytes);
        }
        tracing::warn!("{} is damaged; it will be downloaded again", path.display());
        let _ = std::fs::remove_file(&path);
        None
    }
}

/// Reads batch files from Arweave gateways, over the SOCKS proxy when the
/// connection uses one.
pub struct Fetcher {
    client: reqwest::Client,
    gateways: Vec<String>,
}

impl Fetcher {
    pub fn new(conn: &ConnectionArgs) -> anyhow::Result<Self> {
        let mut client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT);
        if let Some(addr) = conn.socks_proxy() {
            // `socks5h`: the proxy resolves the name, so DNS does not leak.
            client = client.proxy(reqwest::Proxy::all(format!("socks5h://{addr}"))?);
        }
        let gateways = match std::env::var(GATEWAYS_ENV) {
            Ok(list) => list
                .split(',')
                .map(|g| g.trim().trim_end_matches('/').to_owned())
                .filter(|g| !g.is_empty())
                .collect(),
            Err(_) => GATEWAYS.iter().map(|g| (*g).to_owned()).collect(),
        };
        Ok(Fetcher {
            client: client.build()?,
            gateways,
        })
    }

    /// Download the file `anchor` names, from the first gateway that has it.
    pub async fn fetch(&self, anchor: &BatchAnchor) -> anyhow::Result<Vec<u8>> {
        let mut failures = Vec::new();
        for id in anchor.arweave_ids() {
            for gateway in &self.gateways {
                match self.fetch_from(gateway, id, anchor).await {
                    Ok(bytes) => return Ok(bytes),
                    Err(e) => failures.push(format!("{gateway}: {e:#}")),
                }
            }
        }
        if failures.is_empty() {
            bail!(
                "no address this build can read in {}",
                anchor.locators.join(" ")
            );
        }
        Err(anyhow!(failures.join("; ")))
    }

    /// Check that Arweave itself holds the file at `id`, not just a gateway.
    ///
    /// This protects whoever anchors a batch from their own haste. Replay cannot
    /// depend on it, since readers would see different answers over time.
    pub async fn check_permanent(&self, id: &str) -> anyhow::Result<()> {
        let mut failures = Vec::new();
        for gateway in &self.gateways {
            match self.confirmations(gateway, id).await {
                Ok(n) if n >= ARWEAVE_CONFIRMATIONS => return Ok(()),
                Ok(n) => failures.push(format!(
                    "{gateway}: {n} of {ARWEAVE_CONFIRMATIONS} confirmations"
                )),
                Err(e) => failures.push(format!("{gateway}: {e:#}")),
            }
        }
        Err(anyhow!(failures.join("; ")))
    }

    /// How deep `id`, or the bundle that holds it, is buried. 0 if not mined.
    async fn confirmations(&self, gateway: &str, id: &str) -> anyhow::Result<u64> {
        let query = "query($id: ID!) { transaction(id: $id) { block { height } } \
                     blocks(first: 1, sort: HEIGHT_DESC) { edges { node { height } } } }";
        let answer: serde_json::Value = self
            .client
            .post(format!("{gateway}/graphql"))
            .json(&serde_json::json!({ "query": query, "variables": { "id": id } }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let data = &answer["data"];
        let tip = data["blocks"]["edges"][0]["node"]["height"]
            .as_u64()
            .ok_or_else(|| anyhow!("no answer about the file"))?;
        Ok(match data["transaction"]["block"]["height"].as_u64() {
            Some(height) => (tip + 1).saturating_sub(height),
            None => 0,
        })
    }

    async fn fetch_from(
        &self,
        gateway: &str,
        id: &str,
        anchor: &BatchAnchor,
    ) -> anyhow::Result<Vec<u8>> {
        let mut resp = self
            .client
            .get(format!("{gateway}/raw/{id}"))
            .send()
            .await?
            .error_for_status()?;
        // Read no more than the file can be, whatever the server sends.
        let mut bytes = Vec::with_capacity(anchor.len as usize);
        while let Some(chunk) = resp.chunk().await? {
            if bytes.len() + chunk.len() > MAX_BATCH_BYTES as usize {
                bail!("the file is over the {MAX_BATCH_BYTES}-byte limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        // Only the hash is checked here. If the anchor is wrong about anything
        // else, every reader has to find that out from the same file.
        if hex::encode(Sha256::digest(&bytes)) != anchor.sha256 {
            bail!("the file does not match the hash on chain");
        }
        Ok(bytes)
    }
}

/// Download every batch file this database is waiting for.
///
/// Best effort: a file that cannot be fetched leaves reads where they were,
/// which is before its anchor, and says so there. Failing the sync over it
/// would only hide the state that can still be read.
pub async fn fetch_missing(db_name: &str, conn: &ConnectionArgs) -> anyhow::Result<()> {
    let store = BlobStore::open(db_name)?;
    let mut fetcher = None;
    loop {
        // Asked again after each round, because replay only gets as far as the
        // files it has.
        let missing = super::state::missing_batches(db_name)?;
        let Some(first) = missing.first().cloned() else {
            return Ok(());
        };
        let fetcher = match &mut fetcher {
            Some(f) => f,
            None => fetcher.insert(Fetcher::new(conn)?),
        };
        let results: Vec<_> = stream::iter(&missing)
            .map(|anchor| {
                let fetcher = &*fetcher;
                async move { (anchor, fetcher.fetch(anchor).await) }
            })
            .buffered(FETCH_CONCURRENCY)
            .collect()
            .await;
        for (anchor, result) in results {
            match result {
                Ok(bytes) => {
                    store.store(&bytes)?;
                }
                Err(e) => tracing::warn!("batch file {}: {e:#}", anchor.sha256),
            }
        }
        if !store.has(&first.sha256) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A gateway that answers every request with `status` and `body`.
    async fn gateway(status: &'static str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 2048];
                let _ = socket.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn a_gateway_can_withhold_a_file_but_not_change_it() {
        let file = b"the file".to_vec();
        let anchor = BatchAnchor {
            sha256: hex::encode(Sha256::digest(&file)),
            len: file.len() as u32,
            count: 1,
            locators: vec![
                "https://example.com/ignored".to_owned(),
                format!("ar://{}", "A".repeat(43)),
            ],
        };
        let absent = gateway("404 Not Found", vec![]).await;
        let altered = gateway("200 OK", b"the  file".to_vec()).await;
        let endless = gateway("200 OK", vec![0; MAX_BATCH_BYTES as usize + 1]).await;
        let honest = gateway("200 OK", file.clone()).await;
        let from = |gateways: &[&String]| Fetcher {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            gateways: gateways.iter().map(|g| (*g).clone()).collect(),
        };

        let bad = [&absent, &altered, &endless];
        let error = from(&bad).fetch(&anchor).await.unwrap_err().to_string();
        assert!(error.contains("404"), "{error}");
        assert!(error.contains("does not match the hash"), "{error}");
        assert!(error.contains("limit"), "{error}");
        let good = [&absent, &altered, &honest];
        assert_eq!(from(&good).fetch(&anchor).await.unwrap(), file);
    }

    #[tokio::test]
    async fn a_file_is_permanent_once_arweave_has_buried_it() {
        let answer = |block: &str| {
            format!(
                r#"{{"data":{{"transaction":{block},"blocks":{{"edges":[{{"node":{{"height":100}}}}]}}}}}}"#
            )
        };
        for (block, permanent) in [
            ("null", false),
            (r#"{"block":null}"#, false),
            (r#"{"block":{"height":92}}"#, false),
            (r#"{"block":{"height":91}}"#, true),
        ] {
            // A gateway that fails is not the last word.
            let broken = gateway("500 Internal Server Error", vec![]).await;
            let fetcher = Fetcher {
                client: reqwest::Client::builder().no_proxy().build().unwrap(),
                gateways: vec![broken, gateway("200 OK", answer(block).into()).await],
            };
            let result = fetcher.check_permanent("id").await;
            assert_eq!(result.is_ok(), permanent, "{block}: {result:?}");
        }
        let fetcher = Fetcher {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            gateways: vec![gateway("200 OK", br#"{"errors":[]}"#.to_vec()).await],
        };
        assert!(fetcher.check_permanent("id").await.is_err());
    }

    #[test]
    fn a_damaged_file_is_discarded_instead_of_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore {
            dir: dir.path().join("blobs"),
        };
        assert_eq!(store.load("ab"), None);
        let sha256 = store.store(b"the file").unwrap();
        assert_eq!(store.load(&sha256).as_deref(), Some(&b"the file"[..]));
        std::fs::write(store.dir.join(&sha256), b"the fil").unwrap();
        assert_eq!(store.load(&sha256), None);
        assert!(!store.has(&sha256), "so the next sync fetches it again");
    }
}

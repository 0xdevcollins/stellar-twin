//! The list of offers on the network's order books.
//!
//! Stellar RPC returns an entry only to someone who knows its key, so it
//! cannot say which offers there are. Horizon can. Twin takes only the list
//! from it: each offer it trades with is then read from Stellar RPC, like any
//! other entry (crate::state).

use anyhow::Result;
use soroban_env_host::xdr::{AccountId, Asset, LedgerKey, LedgerKeyOffer, PoolId, Price};

/// An offer's place on an order book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: i64,
    pub seller: AccountId,
    pub price: Price,
    /// The ledger that last changed it.
    pub last_modified: u32,
}

impl Listed {
    pub fn key(&self) -> LedgerKey {
        LedgerKey::Offer(LedgerKeyOffer {
            seller_id: self.seller.clone(),
            offer_id: self.id,
        })
    }
}

/// Every offer that sells one asset for another.
#[derive(Debug)]
pub struct Listing {
    pub offers: Vec<Listed>,
    /// The ledgers it was read at, from the first to the last: a long list
    /// takes several calls.
    pub read_at: (u32, u32),
}

/// The Horizon of a network that has a public one.
pub fn default_url(passphrase: &str) -> Option<&'static str> {
    match passphrase {
        "Public Global Stellar Network ; September 2015" => Some("https://horizon.stellar.org"),
        "Test SDF Network ; September 2015" => Some("https://horizon-testnet.stellar.org"),
        "Test SDF Future Network ; October 2022" => Some("https://horizon-futurenet.stellar.org"),
        _ => None,
    }
}

#[cfg(not(target_family = "wasm"))]
pub use client::Horizon;
#[cfg(target_family = "wasm")]
pub use page::Horizon;

#[cfg(not(target_family = "wasm"))]
mod client {
    use super::*;
    use anyhow::{anyhow, bail, Context};
    use reqwest::blocking::{Client, Response};
    use serde::Deserialize;
    use soroban_env_host::xdr::Hash;
    use std::collections::BTreeMap;
    use std::sync::OnceLock;
    use std::time::Duration;

    /// The most records Horizon returns in one call.
    const PAGE: usize = 200;
    const ATTEMPTS: u32 = 4;

    pub struct Horizon {
        url: String,
        client: Client,
        /// The passphrase of the network it must serve.
        passphrase: String,
        /// Set once it said that it does.
        checked: OnceLock<()>,
    }

    /// What it says about itself.
    #[derive(Deserialize)]
    struct Root {
        network_passphrase: String,
    }

    #[derive(Deserialize)]
    struct Page<T> {
        #[serde(rename = "_embedded")]
        embedded: Records<T>,
    }

    #[derive(Deserialize)]
    struct Records<T> {
        records: Vec<T>,
    }

    #[derive(Deserialize)]
    struct OfferRecord {
        id: String,
        seller: String,
        price_r: PriceRecord,
        last_modified_ledger: u32,
    }

    #[derive(Deserialize)]
    struct PriceRecord {
        n: i32,
        d: i32,
    }

    #[derive(Deserialize)]
    struct PoolRecord {
        id: String,
    }

    impl OfferRecord {
        fn listed(&self) -> Result<Listed> {
            Ok(Listed {
                id: self.id.parse()?,
                seller: self
                    .seller
                    .parse()
                    .map_err(|_| anyhow!("{} is not an account", self.seller))?,
                price: Price {
                    n: self.price_r.n,
                    d: self.price_r.d,
                },
                last_modified: self.last_modified_ledger,
            })
        }
    }

    /// An asset as Horizon's query parameters name it.
    fn asset_query(side: &str, asset: &Asset) -> Vec<(String, String)> {
        let code = |bytes: &[u8]| {
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };
        let (kind, rest) = match asset {
            Asset::Native => ("native", None),
            Asset::CreditAlphanum4(a) => (
                "credit_alphanum4",
                Some((code(&a.asset_code.0), a.issuer.to_string())),
            ),
            Asset::CreditAlphanum12(a) => (
                "credit_alphanum12",
                Some((code(&a.asset_code.0), a.issuer.to_string())),
            ),
        };
        let mut query = vec![(format!("{side}_asset_type"), kind.to_string())];
        if let Some((code, issuer)) = rest {
            query.push((format!("{side}_asset_code"), code));
            query.push((format!("{side}_asset_issuer"), issuer));
        }
        query
    }

    type Query = Vec<(String, String)>;

    impl Horizon {
        /// The Horizon at `url`, which must be one of the network that
        /// `passphrase` names.
        pub fn new(url: &str, passphrase: &str) -> Result<Self> {
            let client = Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("stellar-twin/", env!("CARGO_PKG_VERSION")))
                .build()
                .context("building the HTTP client")?;
            Ok(Self {
                url: url.trim_end_matches('/').to_string(),
                client,
                passphrase: passphrase.to_string(),
                checked: OnceLock::new(),
            })
        }

        pub fn url(&self) -> &str {
            &self.url
        }

        /// Every offer that sells `selling` for `buying`.
        pub fn offers(&self, selling: &Asset, buying: &Asset) -> Result<Listing> {
            self.check_network()?;
            let mut query = asset_query("selling", selling);
            query.extend(asset_query("buying", buying));
            // A page names where the next one starts, so they cannot be read
            // at the same time; but the list can be read from both ends.
            let met = Meeting::default();
            let (up, down) = std::thread::scope(|s| {
                let down = s.spawn(|| self.walk(&query, false, &met));
                let up = self.walk(&query, true, &met);
                (up, down.join())
            });
            let (mut all, mut read_at) = up?;
            let (rest, at) = down.map_err(|_| anyhow!("reading the order book panicked"))??;
            all.extend(rest);
            read_at = (read_at.0.min(at.0), read_at.1.max(at.1));
            Ok(Listing {
                offers: all.into_values().collect(),
                read_at,
            })
        }

        /// The offers of one account.
        pub fn offers_by(&self, seller: &AccountId) -> Result<Vec<Listed>> {
            self.check_network()?;
            let query = vec![("seller".to_string(), seller.to_string())];
            let (all, _) = self.walk(&query, true, &Meeting::default())?;
            Ok(all.into_values().collect())
        }

        /// The liquidity pools an account has shares of.
        pub fn pools_of(&self, account: &AccountId) -> Result<Vec<PoolId>> {
            self.check_network()?;
            let mut all = Vec::new();
            loop {
                let mut query = vec![
                    ("account".to_string(), account.to_string()),
                    ("limit".to_string(), PAGE.to_string()),
                ];
                if let Some(PoolId(Hash(last))) = all.last() {
                    query.push(("cursor".to_string(), hex::encode(last)));
                }
                let (page, _): (Vec<PoolRecord>, _) = self.get("liquidity_pools", &query)?;
                for record in &page {
                    let id: [u8; 32] = hex::decode(&record.id)?
                        .try_into()
                        .map_err(|_| anyhow!("{} is not a pool", record.id))?;
                    all.push(PoolId(Hash(id)));
                }
                if page.len() < PAGE {
                    return Ok(all);
                }
            }
        }

        /// Reads offers in the order of their IDs, or from the last one back,
        /// until the list ends or meets what the other direction has read.
        fn walk(
            &self,
            query: &Query,
            up: bool,
            met: &Meeting,
        ) -> Result<(BTreeMap<i64, Listed>, (u32, u32))> {
            let mut all = BTreeMap::new();
            let mut read_at = (u32::MAX, 0);
            let mut cursor = None;
            loop {
                let mut query = query.clone();
                query.push(("limit".into(), PAGE.to_string()));
                query.push(("order".into(), if up { "asc" } else { "desc" }.into()));
                if let Some(cursor) = cursor {
                    query.push(("cursor".into(), i64::to_string(&cursor)));
                }
                let (page, ledger): (Vec<OfferRecord>, _) = self.get("offers", &query)?;
                read_at = (read_at.0.min(ledger), read_at.1.max(ledger));
                for record in &page {
                    let offer = record.listed().context("reading an offer")?;
                    cursor = Some(offer.id);
                    all.insert(offer.id, offer);
                }
                let ended = page.len() < PAGE;
                if ended || cursor.is_some_and(|at| met.reached(up, at)) {
                    return Ok((all, read_at));
                }
            }
        }

        /// Another network's Horizon would answer too: that there are no such
        /// offers.
        fn check_network(&self) -> Result<()> {
            if self.checked.get().is_some() {
                return Ok(());
            }
            let url = format!("{}/", self.url);
            let root: Root = self
                .ask(&url, &Query::new())?
                .json()
                .with_context(|| format!("{url} does not say which network it serves"))?;
            if root.network_passphrase != self.passphrase {
                bail!(
                    "it serves {:?}, and the fork is of {:?}: start Twin with another --horizon",
                    root.network_passphrase,
                    self.passphrase
                );
            }
            let _ = self.checked.set(());
            Ok(())
        }

        /// One call for a list, and the ledger it was answered at.
        fn get<T: for<'de> Deserialize<'de>>(
            &self,
            what: &str,
            query: &Query,
        ) -> Result<(Vec<T>, u32)> {
            let url = format!("{}/{what}", self.url);
            let response = self.ask(&url, query)?;
            let ledger = response
                .headers()
                .get("latest-ledger")
                .and_then(|v| v.to_str().ok()?.parse().ok())
                .ok_or_else(|| anyhow!("{url} does not say which ledger it is at"))?;
            let page: Page<T> = response
                .json()
                .with_context(|| format!("{url} returned something unexpected"))?;
            Ok((page.embedded.records, ledger))
        }

        /// One call, tried again if Horizon is busy.
        fn ask(&self, url: &str, query: &Query) -> Result<Response> {
            let mut last_error = anyhow!("no attempt made");
            for attempt in 0..ATTEMPTS {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(250 * 2u64.pow(attempt)));
                }
                let response = match self.client.get(url).query(query).send() {
                    Ok(r) => r,
                    Err(e) => {
                        last_error = anyhow!(e).context(format!("asking {url}"));
                        continue;
                    }
                };
                let status = response.status();
                if status.as_u16() == 429 || status.is_server_error() {
                    last_error = anyhow!("{url} returned HTTP {status}");
                    continue;
                }
                if !status.is_success() {
                    bail!("{url} returned HTTP {status}");
                }
                return Ok(response);
            }
            Err(last_error)
        }
    }

    /// How far two readers that walk towards each other have come.
    #[derive(Default)]
    struct Meeting(std::sync::Mutex<(Option<i64>, Option<i64>)>);

    impl Meeting {
        /// Notes that one of them is at `at`. Whether the other has been
        /// there.
        fn reached(&self, up: bool, at: i64) -> bool {
            let mut both = self.0.lock().unwrap();
            if up {
                both.0 = Some(at);
            } else {
                both.1 = Some(at);
            }
            matches!(*both, (Some(low), Some(high)) if low >= high)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn readers_stop_where_they_meet() {
            let met = Meeting::default();
            assert!(!met.reached(true, 10));
            assert!(!met.reached(false, 90));
            assert!(!met.reached(true, 50));
            // Nothing between 50 and 50 is left.
            assert!(met.reached(false, 50));
            assert!(met.reached(true, 70));
        }

        #[test]
        fn reads_an_offer_record() {
            let json = r#"{"_embedded":{"records":[{"id":"7","seller":
                "GAAZI4TCR3TY5OJHCTJC2A4QSY6CJWJH5IAJTGKIN2ER7LBNVKOCCWN7",
                "amount":"1.0","price_r":{"n":3,"d":2},"last_modified_ledger":9}]}}"#;
            let page: Page<OfferRecord> = serde_json::from_str(json).unwrap();
            let offer = page.embedded.records[0].listed().unwrap();
            assert_eq!((offer.id, offer.last_modified), (7, 9));
            assert_eq!(offer.price, Price { n: 3, d: 2 });
        }

        /// A Horizon of the network `passphrase` names, with no offers.
        fn serve(passphrase: &str) -> String {
            use std::io::{BufRead, BufReader, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let root = format!("{{\"network_passphrase\":\"{passphrase}\"}}");
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let request = lines.next().unwrap().unwrap();
                    while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
                    let body = if request.starts_with("GET / ") {
                        &root
                    } else {
                        "{\"_embedded\":{\"records\":[]}}"
                    };
                    let length = body.len();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nLatest-Ledger: 9\r\nContent-Length: {length}\r\n\
                         Connection: close\r\n\r\n{body}"
                    );
                }
            });
            url
        }

        #[test]
        fn refuses_the_horizon_of_another_network() {
            let url = serve("the main network");
            let asked = |passphrase| {
                let horizon = Horizon::new(&url, passphrase).unwrap();
                horizon.offers(&Asset::Native, &Asset::Native)
            };
            assert_eq!(asked("the main network").unwrap().read_at, (9, 9));
            let why = asked("a test network").err().unwrap().to_string();
            assert!(why.contains("it serves \"the main network\""), "{why}");
        }
    }
}

/// A web page has no blocking HTTP client, so there can be no value of this
/// type.
#[cfg(target_family = "wasm")]
mod page {
    use super::*;
    use anyhow::bail;

    pub enum Horizon {}

    impl Horizon {
        pub fn new(_: &str, _: &str) -> Result<Self> {
            bail!("a Twin in a web page can only be offline")
        }

        pub fn url(&self) -> &str {
            match *self {}
        }

        pub fn offers(&self, _: &Asset, _: &Asset) -> Result<Listing> {
            match *self {}
        }

        pub fn offers_by(&self, _: &AccountId) -> Result<Vec<Listed>> {
            match *self {}
        }

        pub fn pools_of(&self, _: &AccountId) -> Result<Vec<PoolId>> {
            match *self {}
        }
    }
}

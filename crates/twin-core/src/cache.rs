//! A fork on disk: the fork ledger and every entry Twin copied from the
//! network, with its mark.
//!
//! `twin fork --cache <file>` keeps that file up to date while it runs. Given
//! a file that already exists, Twin continues the same fork: the same ledger
//! and the same entries, so nothing is read twice. With `--offline` the file
//! is all there is, and the network is never asked.
//!
//! What was done on the Twin is not in that file, only what came from the
//! network. `twin fork --state <file>` keeps both, in a file of the same kind
//! with the session added (crate::session).

use crate::books::{Book, Pair};
use crate::horizon::Listed;
use crate::impersonate::Actors;
use crate::session::{SavedSession, Session};
use crate::state::{Kept, MainnetCopy, Mark, Served, StoredEntry};
use crate::upstream::LedgerRecord;
use crate::XDR_LIMITS;
use anyhow::{anyhow, bail, Context, Result};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use soroban_env_host::xdr::{Asset, LedgerEntry, LedgerKey, Price, ReadXdr, WriteXdr};
use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Raised when the file's layout changes, so an old file is refused.
const FORMAT: u32 = 1;
/// The same with a session or order books, which a Twin that reads only the
/// first refuses.
const FORMAT_WITH_MORE: u32 = 2;

const SAVE_EVERY: Duration = Duration::from_secs(1);

/// The file: this as JSON, compressed with gzip.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Saved {
    format: u32,
    network_passphrase: String,
    /// The fork ledger, as the network's RPC returned it.
    fork: LedgerRecord,
    /// Sorted by key.
    entries: Vec<SavedEntry>,
    /// The order books read, in the order of their assets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    books: Vec<SavedBook>,
    /// What was done on the Twin, in a `--state` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<SavedSession>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedEntry {
    /// LedgerKey, base64.
    key: String,
    /// LedgerEntry, base64. None if the network had no such entry.
    entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_until: Option<u32>,
    mark: Mark,
    /// The ledger it was read at.
    read_at: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedBook {
    /// Asset, base64.
    selling: String,
    buying: String,
    /// Best first.
    offers: Vec<SavedOffer>,
    /// These are all the offers there were at the fork, and no others.
    proven: bool,
    /// The last ledger they were listed at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listed_at: Option<u32>,
}

/// An offer's ID, seller, price (numerator and denominator) and the ledger
/// that last changed it.
type SavedOffer = (i64, String, i32, i32, u32);

/// A fork read back from disk.
pub struct Loaded {
    pub network_passphrase: String,
    pub fork: LedgerRecord,
    pub entries: Vec<Kept>,
    pub books: Vec<(Pair, Book)>,
    pub session: Option<SavedSession>,
}

/// Reads a fork from `path`. None if there is no such file.
pub fn load(path: &Path) -> Result<Option<Loaded>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    read(file, &path.display().to_string()).map(Some)
}

/// Reads a fork from a cache file's contents. `name` is what errors call it.
pub fn read(source: impl Read, name: &str) -> Result<Loaded> {
    let saved: Saved = serde_json::from_reader(BufReader::new(GzDecoder::new(source)))
        .with_context(|| format!("{name} is not a Twin cache"))?;
    let format = format_of(&saved);
    if saved.format != format {
        bail!(
            "{name} has format {}, and this Twin reads formats {FORMAT} and \
             {FORMAT_WITH_MORE}; delete it to start a new one",
            saved.format
        );
    }
    let entries = saved
        .entries
        .iter()
        .map(SavedEntry::decode)
        .collect::<Result<_>>()
        .with_context(|| format!("reading {name}"))?;
    let books = saved
        .books
        .iter()
        .map(SavedBook::decode)
        .collect::<Result<_>>()
        .with_context(|| format!("reading {name}"))?;
    Ok(Loaded {
        network_passphrase: saved.network_passphrase,
        fork: saved.fork,
        entries,
        books,
        session: saved.session,
    })
}

fn format_of(saved: &Saved) -> u32 {
    if saved.session.is_some() || !saved.books.is_empty() {
        FORMAT_WITH_MORE
    } else {
        FORMAT
    }
}

impl SavedBook {
    fn of((selling, buying): &Pair, book: &Book) -> Result<Self> {
        let offer = |o: &Listed| {
            let seller = o.seller.to_string();
            (o.id, seller, o.price.n, o.price.d, o.last_modified)
        };
        Ok(Self {
            selling: selling.to_xdr_base64(XDR_LIMITS)?,
            buying: buying.to_xdr_base64(XDR_LIMITS)?,
            offers: book.offers.iter().map(offer).collect(),
            proven: book.proven,
            listed_at: book.listed_at,
        })
    }

    fn decode(&self) -> Result<(Pair, Book)> {
        let asset = |xdr| Asset::from_xdr_base64(xdr, XDR_LIMITS).context("decoding an asset");
        let offer = |(id, seller, n, d, last_modified): &SavedOffer| {
            if *n <= 0 || *d <= 0 {
                bail!("offer {id} has no valid price");
            }
            Ok(Listed {
                id: *id,
                seller: seller
                    .parse()
                    .map_err(|_| anyhow!("{seller} is not an account"))?,
                price: Price { n: *n, d: *d },
                last_modified: *last_modified,
            })
        };
        let book = Book {
            offers: self.offers.iter().map(offer).collect::<Result<_>>()?,
            proven: self.proven,
            listed_at: self.listed_at,
        };
        Ok(((asset(&self.selling)?, asset(&self.buying)?), book))
    }
}

impl SavedEntry {
    fn of(kept: &Kept) -> Result<Self> {
        let Served { entry, mark } = &kept.served;
        Ok(Self {
            key: kept.key.to_xdr_base64(XDR_LIMITS)?,
            entry: entry
                .as_ref()
                .map(|e| e.entry.to_xdr_base64(XDR_LIMITS))
                .transpose()?,
            live_until: entry.as_ref().and_then(|e| e.live_until),
            mark: *mark,
            read_at: kept.read_at,
        })
    }

    fn decode(&self) -> Result<Kept> {
        let key = LedgerKey::from_xdr_base64(&self.key, XDR_LIMITS).context("decoding a key")?;
        let entry = match &self.entry {
            Some(xdr) => {
                let entry = LedgerEntry::from_xdr_base64(xdr, XDR_LIMITS)
                    .with_context(|| format!("decoding the entry of {}", self.key))?;
                if entry.to_key() != key {
                    bail!("the entry of {} belongs to another key", self.key);
                }
                Some(StoredEntry {
                    entry: Arc::new(entry),
                    live_until: self.live_until,
                    mark: self.mark,
                })
            }
            None => None,
        };
        if self.mark == Mark::Local {
            bail!("{} is marked local, so it is not the network's", self.key);
        }
        Ok(Kept {
            key,
            served: Served {
                entry,
                mark: self.mark,
            },
            read_at: self.read_at,
        })
    }
}

/// Keeps a fork's file up to date.
pub struct Cache {
    path: PathBuf,
    network_passphrase: String,
    fork: LedgerRecord,
    copy: Arc<MainnetCopy>,
    /// What was done on the Twin, and how often that changed. None if the
    /// file is not to hold it.
    session: Option<Mutex<(u64, Session, Actors)>>,
    /// The revisions of the copy and the session that the file holds. None
    /// before the first write.
    saved: Mutex<Option<(u64, u64)>>,
}

impl Cache {
    /// Writes the fork to `path`, and again whenever the copy has grown,
    /// until the result is dropped.
    pub(crate) fn start(
        path: PathBuf,
        network_passphrase: String,
        fork: LedgerRecord,
        copy: Arc<MainnetCopy>,
        session: Option<(Session, Actors)>,
    ) -> Result<Arc<Self>> {
        let cache = Arc::new(Self {
            path,
            network_passphrase,
            fork,
            copy,
            session: session.map(|(session, actors)| Mutex::new((0, session, actors))),
            saved: Mutex::new(None),
        });
        // Now, so a path that cannot be written stops Twin from starting.
        cache.save()?;
        let weak = Arc::downgrade(&cache);
        std::thread::Builder::new()
            .name("twin-cache".into())
            .spawn(move || keep_saving(weak))
            .context("starting the cache writer")?;
        Ok(cache)
    }

    /// Takes note of what was done on the Twin, if the file is to hold it.
    pub(crate) fn note(&self, now: impl FnOnce() -> (Session, Actors)) {
        if let Some(kept) = &self.session {
            let mut kept = kept.lock().unwrap();
            let (session, actors) = now();
            *kept = (kept.0 + 1, session, actors);
        }
    }

    /// Writes the file if what it holds changed since it was last written.
    pub fn save(&self) -> Result<()> {
        let mut saved = self.saved.lock().unwrap();
        let session = self.session.as_ref().map(|s| s.lock().unwrap().clone());
        let revision = (
            self.copy.revision(),
            session.as_ref().map_or(0, |(revision, ..)| *revision),
        );
        if *saved == Some(revision) {
            return Ok(());
        }
        let session = session
            .map(|(_, session, actors)| SavedSession::of(&session, &actors))
            .transpose()?;
        self.write(session)
            .with_context(|| format!("writing {}", self.path.display()))?;
        *saved = Some(revision);
        Ok(())
    }

    /// Writes a new file and then moves it into place, so a Twin that is
    /// stopped halfway leaves the old one whole.
    fn write(&self, session: Option<SavedSession>) -> Result<()> {
        let mut file = Saved {
            format: FORMAT,
            network_passphrase: self.network_passphrase.clone(),
            fork: self.fork.clone(),
            entries: self
                .copy
                .kept()?
                .iter()
                .map(SavedEntry::of)
                .collect::<Result<_>>()?,
            books: self
                .copy
                .books()
                .kept()
                .iter()
                .map(|(pair, book)| SavedBook::of(pair, book))
                .collect::<Result<_>>()?,
            session,
        };
        file.format = format_of(&file);
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut name = self.path.file_name().context("not a file name")?.to_owned();
        name.push(format!(".{}.tmp", std::process::id()));
        let temporary = self.path.with_file_name(name);
        let written = (|| -> Result<()> {
            let private = file.session.is_some();
            let out = BufWriter::new(create(&temporary, private)?);
            let mut gzip = GzEncoder::new(out, Compression::default());
            serde_json::to_writer(&mut gzip, &file)?;
            gzip.finish()?.flush()?;
            std::fs::rename(&temporary, &self.path)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }
}

/// A new file in place of any other. Only its owner can read a `private` one:
/// a session holds signed transactions.
fn create(path: &Path, private: bool) -> std::io::Result<File> {
    // A file that is there already would keep its own permissions.
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    options.open(path)
}

fn keep_saving(cache: Weak<Cache>) {
    let mut failed = false;
    let mut pause = SAVE_EVERY;
    loop {
        std::thread::sleep(pause);
        let Some(cache) = cache.upgrade() else {
            return;
        };
        let started = Instant::now();
        let outcome = cache.save();
        // A big file takes a while to write: then write it less often.
        pause = SAVE_EVERY.max(started.elapsed() * 5);
        match outcome {
            Ok(()) => failed = false,
            // Once, not every second.
            Err(e) if !failed => {
                tracing::warn!("the cache is out of date: {e:#}");
                failed = true;
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::follow::ForkHistory;
    use crate::state::describe_key;
    use crate::upstream::Upstream;
    use soroban_env_host::xdr::{
        AccountId, LedgerEntryData, LedgerEntryExt, LedgerKeyAccount, PublicKey, Uint256,
    };

    const FORK: u32 = 100;

    fn account(n: u8) -> AccountId {
        AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([n; 32])))
    }

    fn key(n: u8) -> LedgerKey {
        LedgerKey::Account(LedgerKeyAccount {
            account_id: account(n),
        })
    }

    fn kept(n: u8, balance: Option<i64>, mark: Mark) -> Kept {
        Kept {
            key: key(n),
            served: Served {
                entry: balance.map(|b| StoredEntry {
                    entry: Arc::new(LedgerEntry {
                        last_modified_ledger_seq: FORK - 1,
                        data: LedgerEntryData::Account(crate::cheats::new_account(
                            account(n),
                            b,
                            1,
                        )),
                        ext: LedgerEntryExt::V0,
                    }),
                    live_until: None,
                    mark,
                }),
                mark,
            },
            read_at: FORK,
        }
    }

    fn record() -> LedgerRecord {
        LedgerRecord {
            hash: "ab".repeat(32),
            sequence: FORK,
            header_xdr: "header".into(),
            metadata_xdr: "meta".into(),
        }
    }

    /// A file name of its own for each test.
    struct Temporary(PathBuf);

    impl Temporary {
        fn new(name: &str) -> Self {
            let name = format!("twin-cache-{}-{name}", std::process::id());
            Self(std::env::temp_dir().join(name).join("fork.json.gz"))
        }
    }

    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn offline(entries: Vec<Kept>) -> Arc<MainnetCopy> {
        let history = Arc::new(ForkHistory::new(FORK, false));
        let copy = MainnetCopy::new(Arc::new(Upstream::offline()), history, false);
        copy.restore(entries);
        Arc::new(copy)
    }

    #[test]
    fn reads_back_what_it_wrote() {
        let file = Temporary::new("round-trip");
        let entries = vec![
            kept(1, Some(5), Mark::Exact),
            kept(2, Some(6), Mark::Recovered),
            kept(3, None, Mark::Exact),
            kept(4, Some(7), Mark::Unverified),
        ];
        let copy = offline(entries.clone());
        Cache::start(file.0.clone(), "a network".into(), record(), copy, None).unwrap();
        let loaded = load(&file.0).unwrap().unwrap();
        assert_eq!(loaded.network_passphrase, "a network");
        assert_eq!(loaded.fork.sequence, FORK);
        assert_eq!(loaded.fork.metadata_xdr, "meta");
        assert_eq!(loaded.entries, entries);
        // No temporary file is left beside it.
        let files = std::fs::read_dir(file.0.parent().unwrap()).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn writes_again_only_when_the_copy_changed() {
        let file = Temporary::new("again");
        let copy = offline(vec![kept(1, Some(5), Mark::Exact)]);
        let cache = Cache {
            path: file.0.clone(),
            network_passphrase: String::new(),
            fork: record(),
            copy: copy.clone(),
            session: None,
            saved: Mutex::new(None),
        };
        cache.save().unwrap();
        std::fs::remove_file(&file.0).unwrap();
        cache.save().unwrap();
        assert!(load(&file.0).unwrap().is_none());
        copy.restore(vec![kept(2, Some(6), Mark::Exact)]);
        cache.save().unwrap();
        assert_eq!(load(&file.0).unwrap().unwrap().entries.len(), 2);
    }

    #[test]
    fn refuses_files_it_cannot_trust() {
        let file = Temporary::new("refuses");
        std::fs::create_dir_all(file.0.parent().unwrap()).unwrap();
        std::fs::write(&file.0, "not gzip").unwrap();
        let refused = load(&file.0).err().unwrap();
        assert!(format!("{refused:#}").contains("is not a Twin cache"));

        let mut wrong = SavedEntry::of(&kept(1, Some(5), Mark::Exact)).unwrap();
        wrong.key = key(2).to_xdr_base64(XDR_LIMITS).unwrap();
        assert!(wrong.decode().is_err());
        let mut local = SavedEntry::of(&kept(1, Some(5), Mark::Exact)).unwrap();
        local.mark = Mark::Local;
        assert!(local.decode().is_err());
    }

    #[test]
    fn serves_what_it_does_not_hold_as_absent_and_unverified() {
        let copy = offline(vec![kept(1, Some(5), Mark::Exact)]);
        let found = copy.get_many(&[key(1), key(9)]).unwrap();
        assert_eq!(found[0].mark, Mark::Exact);
        assert!(found[0].entry.is_some());
        assert!(found[1].entry.is_none(), "{}", describe_key(&key(9)));
        assert_eq!(found[1].mark, Mark::Unverified);
        assert_eq!(copy.counts().unwrap().not_cached, 1);
        // Nobody asked the network about it, so a file must not say that it
        // was absent: a later Twin could take that for proof.
        let kept: Vec<LedgerKey> = copy.kept().unwrap().into_iter().map(|k| k.key).collect();
        assert_eq!(kept, [key(1)]);
    }
}

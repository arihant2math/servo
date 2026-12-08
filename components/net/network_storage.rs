/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Persistence of cookies, HSTS entries and HTTP authentication credentials.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{iter, thread};

use cookie::{Cookie, SameSite};
use crossbeam_channel::{Receiver, Sender};
use log::{error, warn};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::reg_suffix;
use rusqlite::{Connection, Row, Transaction, params};
use time::{OffsetDateTime, UtcDateTime};

use crate::cookie::ServoCookie;
use crate::cookie_storage::{CookieStorage, reg_host};
use crate::hsts::{HstsEntry, HstsList};
use crate::resource_thread::{AuthCache, AuthCacheEntry};

const DATABASE_FILE_NAME: &str = "network.sqlite";
const SCHEMA_VERSION: i32 = 1;
const MAX_COOKIES_PER_HOST: usize = 150;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS cookies (
        reg_host TEXT NOT NULL,
        domain TEXT NOT NULL,
        path TEXT NOT NULL,
        name TEXT NOT NULL,
        value TEXT NOT NULL,
        host_only INTEGER NOT NULL,
        secure INTEGER NOT NULL,
        http_only INTEGER NOT NULL,
        same_site INTEGER,
        creation_time INTEGER NOT NULL,
        last_access INTEGER NOT NULL,
        expiry_time INTEGER NOT NULL,
        PRIMARY KEY (domain, path, name)
    );
    CREATE INDEX IF NOT EXISTS idx_cookies_reg_host ON cookies(reg_host);
    CREATE TABLE IF NOT EXISTS hsts_entries (
        host TEXT NOT NULL PRIMARY KEY,
        include_subdomains INTEGER NOT NULL,
        expires_at INTEGER
    );
    CREATE TABLE IF NOT EXISTS auth_cache (
        origin TEXT NOT NULL PRIMARY KEY,
        username TEXT NOT NULL,
        password TEXT NOT NULL
    );
";

pub(crate) enum StorageOp {
    UpsertCookie(ServoCookie),
    DeleteCookie {
        domain: String,
        path: String,
        name: String,
    },
    DeleteCookiesForHost(String),
    ClearCookies,
    UpsertHsts(HstsEntry),
    DeleteHsts(String),
    UpsertAuth {
        origin: String,
        entry: AuthCacheEntry,
    },
    Flush(Sender<()>),
    Shutdown(Sender<()>),
}

impl StorageOp {
    fn execute(&self, transaction: &Transaction) -> rusqlite::Result<usize> {
        match self {
            StorageOp::UpsertCookie(cookie) => {
                let domain = cookie.cookie.domain().unwrap_or_default();
                transaction
                    .prepare_cached(
                        "INSERT OR REPLACE INTO cookies (reg_host, domain, path, name, value, \
                         host_only, secure, http_only, same_site, creation_time, last_access, \
                         expiry_time) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    )?
                    .execute(params![
                        reg_host(domain),
                        domain,
                        cookie.cookie.path().unwrap_or_default(),
                        cookie.cookie.name(),
                        cookie.cookie.value(),
                        cookie.host_only,
                        cookie.cookie.secure().unwrap_or(false),
                        cookie.cookie.http_only().unwrap_or(false),
                        cookie.cookie.same_site().map(same_site_to_sql),
                        to_unix_micros(cookie.creation_time),
                        to_unix_micros(cookie.last_access),
                        to_unix_micros(cookie.expiry_time.unwrap_or(UNIX_EPOCH)),
                    ])
            },
            StorageOp::DeleteCookie { domain, path, name } => transaction
                .prepare_cached(
                    "DELETE FROM cookies WHERE domain = ?1 AND path = ?2 AND name = ?3",
                )?
                .execute(params![domain, path, name]),
            StorageOp::DeleteCookiesForHost(reg_host) => transaction
                .prepare_cached("DELETE FROM cookies WHERE reg_host = ?1")?
                .execute([reg_host]),
            StorageOp::ClearCookies => transaction.execute("DELETE FROM cookies", []),
            StorageOp::UpsertHsts(entry) => transaction
                .prepare_cached(
                    "INSERT OR REPLACE INTO hsts_entries (host, include_subdomains, expires_at) \
                     VALUES (?1, ?2, ?3)",
                )?
                .execute(params![
                    entry.host,
                    entry.include_subdomains,
                    entry
                        .expires_at
                        .map(|expires_at| i64::try_from(expires_at.get()).unwrap_or(i64::MAX)),
                ]),
            StorageOp::DeleteHsts(host) => transaction
                .prepare_cached("DELETE FROM hsts_entries WHERE host = ?1")?
                .execute([host]),
            StorageOp::UpsertAuth { origin, entry } => transaction
                .prepare_cached(
                    "INSERT OR REPLACE INTO auth_cache (origin, username, password) \
                     VALUES (?1, ?2, ?3)",
                )?
                .execute(params![origin, entry.user_name, entry.password]),
            StorageOp::Flush(_) | StorageOp::Shutdown(_) => Ok(0),
        }
    }
}

/// A handle to the thread that writes network state to `network.sqlite`.
#[derive(Clone, Debug, MallocSizeOf)]
pub struct NetworkStorageHandle {
    #[ignore_malloc_size_of = "Channels are hard"]
    sender: Sender<StorageOp>,
}

impl NetworkStorageHandle {
    pub(crate) fn send(&self, op: StorageOp) {
        if self.sender.send(op).is_err() {
            warn!("Network storage thread has already shut down");
        }
    }

    pub(crate) fn upsert_cookie(&self, cookie: &ServoCookie) {
        if cookie.persistent {
            self.send(StorageOp::UpsertCookie(cookie.clone()));
        }
    }

    pub(crate) fn delete_cookie(&self, cookie: &ServoCookie) {
        if cookie.persistent {
            self.send(StorageOp::DeleteCookie {
                domain: cookie.cookie.domain().unwrap_or_default().to_owned(),
                path: cookie.cookie.path().unwrap_or_default().to_owned(),
                name: cookie.cookie.name().to_owned(),
            });
        }
    }

    /// Block until all previously queued operations have been committed.
    pub fn flush(&self) {
        self.round_trip(StorageOp::Flush);
    }

    /// Commit all previously queued operations, close the database and stop the
    /// storage thread.
    pub fn shutdown(&self) {
        self.round_trip(StorageOp::Shutdown);
    }

    fn round_trip(&self, op: fn(Sender<()>) -> StorageOp) {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        self.send(op(sender));
        let _ = receiver.recv();
    }
}

/// The network state loaded from `network.sqlite`, with every store attached to `handle`.
pub struct NetworkStorage {
    pub handle: NetworkStorageHandle,
    pub cookie_jar: CookieStorage,
    pub hsts_list: HstsList,
    pub auth_cache: AuthCache,
}

impl NetworkStorage {
    /// Open `network.sqlite` in `directory`, prune expired entries, load the remaining
    /// ones and start the storage thread. Returns `None` if the database is unusable.
    pub fn open(directory: &Path) -> Option<Self> {
        let path = directory.join(DATABASE_FILE_NAME);
        let (connection, cookies_map, hsts_entries_map, auth_entries) = Connection::open(&path)
            .and_then(|connection| {
                initialize(&connection)?;
                let cookies_map = load_cookies(&connection)?;
                let hsts_entries_map = load_hsts_entries(&connection)?;
                let auth_entries = load_auth_entries(&connection)?;
                Ok((connection, cookies_map, hsts_entries_map, auth_entries))
            })
            .inspect_err(|error| error!("Failed to open {}: {error}", path.display()))
            .ok()?;

        let (sender, receiver) = crossbeam_channel::unbounded();
        thread::Builder::new()
            .name("NetworkStorage".to_owned())
            .spawn(move || run(connection, receiver))
            .inspect_err(|error| error!("Failed to spawn network storage thread: {error}"))
            .ok()?;
        let handle = NetworkStorageHandle { sender };

        let mut cookie_jar = CookieStorage::new(MAX_COOKIES_PER_HOST);
        cookie_jar.cookies_map = cookies_map;
        cookie_jar.storage = Some(handle.clone());
        let hsts_list = HstsList {
            entries_map: hsts_entries_map,
            storage: Some(handle.clone()),
        };
        let auth_cache = AuthCache {
            entries: auth_entries,
            storage: Some(handle.clone()),
        };

        Some(Self {
            handle,
            cookie_jar,
            hsts_list,
            auth_cache,
        })
    }
}

fn initialize(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(format!("unsupported schema version {version}")),
        ));
    }
    connection.execute_batch(SCHEMA)?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)
}

fn load_cookies(connection: &Connection) -> rusqlite::Result<HashMap<String, Vec<ServoCookie>>> {
    connection.execute(
        "DELETE FROM cookies WHERE expiry_time <= ?1",
        [to_unix_micros(SystemTime::now())],
    )?;
    let mut statement = connection.prepare(
        "SELECT reg_host, domain, path, name, value, host_only, secure, http_only, same_site, \
         creation_time, last_access, expiry_time FROM cookies",
    )?;
    let mut cookies_map: HashMap<_, Vec<_>> = HashMap::new();
    for (reg_host, cookie) in statement.query_map([], cookie_from_row)?.filter_map(|row| {
        row.inspect_err(|error| error!("Invalid cookie: {error}"))
            .ok()
    }) {
        cookies_map.entry(reg_host).or_default().push(cookie);
    }
    Ok(cookies_map)
}

fn cookie_from_row(row: &Row) -> rusqlite::Result<(String, ServoCookie)> {
    let mut cookie = Cookie::build((row.get::<_, String>(3)?, row.get::<_, String>(4)?))
        .domain(row.get::<_, String>(1)?)
        .path(row.get::<_, String>(2)?)
        .build();
    if row.get(6)? {
        cookie.set_secure(true);
    }
    if row.get(7)? {
        cookie.set_http_only(true);
    }
    cookie.set_same_site(row.get::<_, Option<i64>>(8)?.and_then(same_site_from_sql));
    let expiry_time = from_unix_micros(row.get(11)?);
    cookie.set_expires(OffsetDateTime::from(expiry_time));

    let servo_cookie = ServoCookie {
        cookie,
        host_only: row.get(5)?,
        persistent: true,
        creation_time: from_unix_micros(row.get(9)?),
        last_access: from_unix_micros(row.get(10)?),
        expiry_time: Some(expiry_time),
    };
    Ok((row.get(0)?, servo_cookie))
}

fn load_hsts_entries(connection: &Connection) -> rusqlite::Result<HashMap<String, Vec<HstsEntry>>> {
    connection.execute(
        "DELETE FROM hsts_entries WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        [UtcDateTime::now().unix_timestamp()],
    )?;
    let mut statement =
        connection.prepare("SELECT host, include_subdomains, expires_at FROM hsts_entries")?;
    let mut entries_map: HashMap<_, Vec<_>> = HashMap::new();
    for entry in statement
        .query_map([], |row| {
            Ok(HstsEntry {
                host: row.get(0)?,
                include_subdomains: row.get(1)?,
                expires_at: row.get::<_, Option<i64>>(2)?.map(|expires_at| {
                    u64::try_from(expires_at)
                        .ok()
                        .and_then(NonZeroU64::new)
                        .unwrap_or(NonZeroU64::MIN)
                }),
            })
        })?
        .filter_map(|row| {
            row.inspect_err(|error| error!("Invalid HSTS entry: {error}"))
                .ok()
        })
    {
        entries_map
            .entry(reg_suffix(&entry.host).to_owned())
            .or_default()
            .push(entry);
    }
    Ok(entries_map)
}

fn load_auth_entries(connection: &Connection) -> rusqlite::Result<HashMap<String, AuthCacheEntry>> {
    let mut statement = connection.prepare("SELECT origin, username, password FROM auth_cache")?;
    let entries = statement
        .query_map([], |row| {
            let entry = AuthCacheEntry {
                user_name: row.get(1)?,
                password: row.get(2)?,
            };
            Ok((row.get(0)?, entry))
        })?
        .filter_map(|row| {
            row.inspect_err(|error| error!("Invalid auth entry: {error}"))
                .ok()
        })
        .collect();
    Ok(entries)
}

fn run(mut connection: Connection, receiver: Receiver<StorageOp>) {
    while let Ok(op) = receiver.recv() {
        let batch: Vec<_> = iter::once(op).chain(receiver.try_iter()).collect();
        if let Err(error) = write_batch(&mut connection, &batch) {
            error!("Failed to commit network storage operations: {error}");
        }

        let mut shutdown = None;
        for op in batch {
            match op {
                StorageOp::Flush(ack) => {
                    let _ = ack.send(());
                },
                StorageOp::Shutdown(ack) => shutdown = Some(ack),
                _ => {},
            }
        }
        if let Some(ack) = shutdown {
            if let Err((_, error)) = connection.close() {
                error!("Failed to close network storage: {error}");
            }
            let _ = ack.send(());
            return;
        }
    }
}

fn write_batch(connection: &mut Connection, batch: &[StorageOp]) -> rusqlite::Result<()> {
    let transaction = connection.transaction()?;
    for op in batch {
        if let Err(error) = op.execute(&transaction) {
            error!("Failed to persist network storage operation: {error}");
        }
    }
    transaction.commit()
}

fn same_site_to_sql(same_site: SameSite) -> i64 {
    match same_site {
        SameSite::Strict => 0,
        SameSite::Lax => 1,
        SameSite::None => 2,
    }
}

fn same_site_from_sql(value: i64) -> Option<SameSite> {
    match value {
        0 => Some(SameSite::Strict),
        1 => Some(SameSite::Lax),
        2 => Some(SameSite::None),
        _ => None,
    }
}

fn to_unix_micros(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_micros()).unwrap_or(i64::MAX),
        Err(error) => {
            i64::try_from(error.duration().as_micros()).map_or(i64::MIN, |micros| -micros)
        },
    }
}

fn from_unix_micros(micros: i64) -> SystemTime {
    let duration = Duration::from_micros(micros.unsigned_abs());
    if micros >= 0 {
        UNIX_EPOCH + duration
    } else {
        UNIX_EPOCH - duration
    }
}

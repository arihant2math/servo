/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod engines;

use std::borrow::ToOwned;
use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::thread;

use log::warn;
use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::registered_domain_name;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, perform_memory_report,
};
use profile_traits::path;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::id::WebViewId;
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::client_storage::{ClientStorageThreadHandle, StorageIdentifier, StorageType};
use storage_traits::webstorage_thread::{OriginDescriptor, WebStorageThreadMsg, WebStorageType};

use crate::webstorage::engines::WebStorageEngine;
use crate::webstorage::engines::sqlite::SqliteEngine;

const QUOTA_SIZE_LIMIT: usize = 5 * 1024 * 1024;

/// The name of the database holding the `localStorage` data of a storage bottle.
const LOCAL_STORAGE_DB_NAME: &str = "localstorage";

pub trait WebStorageThreadFactory {
    fn new(
        client_storage: ClientStorageThreadHandle,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> Self;
}

impl WebStorageThreadFactory for GenericSender<WebStorageThreadMsg> {
    fn new(
        client_storage: ClientStorageThreadHandle,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> GenericSender<WebStorageThreadMsg> {
        let (chan, port) = generic_channel::channel().unwrap();
        let chan2 = chan.clone();
        thread::Builder::new()
            .name("WebStorageManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || WebStorageManager::new(port, client_storage).start(),
                    reporter_name,
                    chan2,
                    WebStorageThreadMsg::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");
        chan
    }
}

#[derive(Default, MallocSizeOf)]
pub struct StorageOrigins {
    // TODO: Consider grouping by eTLD+1
    // TODO: Consider ImmutableOrigin instead of String for tracking origins
    origin_descriptors: FxHashMap<String, OriginDescriptor>,
}

impl StorageOrigins {
    fn new() -> Self {
        StorageOrigins {
            origin_descriptors: FxHashMap::default(),
        }
    }

    /// Ensures that an origin descriptor exists for the given origin.
    ///
    /// Returns `true` if a new origin descriptor was created, or `false` if
    /// one already existed.
    fn ensure_origin_descriptor(&mut self, origin: &ImmutableOrigin) -> bool {
        let origin = origin.ascii_serialization().into_owned();
        match self.origin_descriptors.entry(origin.clone()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(OriginDescriptor::new(origin));
                true
            },
        }
    }

    fn origin_descriptors(&self) -> Vec<OriginDescriptor> {
        self.origin_descriptors.values().cloned().collect()
    }

    fn take_origins_for_sites(&mut self, sites: &[String]) -> Vec<ImmutableOrigin> {
        // TODO: This can use `extract_if` once MSVR is bumbed (>=1.88)

        let mut result = Vec::new();

        self.origin_descriptors.retain(|_, descriptor| {
            match origin_for_sites(&descriptor.name, sites) {
                Some(origin) => {
                    result.push(origin);
                    false
                },
                None => true,
            }
        });

        result
    }
}

/// Returns the origin serialized as `origin` if it belongs to one of `sites`.
fn origin_for_sites(origin: &str, sites: &[String]) -> Option<ImmutableOrigin> {
    let url = ServoUrl::parse(origin).expect("Should always be able to parse origins.");
    let Some(domain) = registered_domain_name(&url) else {
        warn!("Failed to get a registered domain name for: {url}");
        return None;
    };
    sites.contains(&domain.to_string()).then(|| url.origin())
}

fn recv_reply<T>(receiver: GenericReceiver<Result<T, String>>) -> Result<T, String>
where
    T: for<'de> Deserialize<'de> + Serialize,
{
    receiver.recv().map_err(|error| error.to_string())?
}

#[derive(Clone, Default, MallocSizeOf)]
pub struct OriginEntry {
    tree: BTreeMap<String, String>,
    size: usize,
}

impl OriginEntry {
    pub fn inner(&self) -> &BTreeMap<String, String> {
        &self.tree
    }

    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        let key_len = key.len();
        let value_len = value.len();
        let old_value = self.tree.insert(key, value);
        let size_change = match &old_value {
            Some(old) => value_len as isize - old.len() as isize,
            None => (key_len + value_len) as isize,
        };
        self.size = (self.size as isize + size_change) as usize;
        old_value
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let old_value = self.tree.remove(key);
        if let Some(old) = &old_value {
            self.size -= key.len() + old.len();
        }
        old_value
    }

    /// Returns whether setting `key` to `value` would change this entry, or `Err(())` if it
    /// would exceed the quota.
    fn check_insert(&self, key: &str, value: &str) -> Result<bool, ()> {
        let mut new_size = self.size + value.len();
        match self.tree.get(key) {
            Some(old_value) if old_value == value => return Ok(false),
            Some(old_value) => new_size -= old_value.len(),
            None => new_size += key.len(),
        }
        if new_size > QUOTA_SIZE_LIMIT {
            Err(())
        } else {
            Ok(true)
        }
    }

    /// Returns whether this entry was not empty.
    pub fn clear(&mut self) -> bool {
        if self.tree.is_empty() {
            return false;
        }
        self.tree.clear();
        self.size = 0;
        true
    }
}

/// The `localStorage` state of an origin, whose database is only created on the first write.
struct WebStorageEnvironment<E: WebStorageEngine> {
    bottle_id: i64,
    engine: Option<E>,
    data: OriginEntry,
}

impl<E: WebStorageEngine> MallocSizeOf for WebStorageEnvironment<E> {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        self.data.size_of(ops)
    }
}

impl<E: WebStorageEngine> WebStorageEnvironment<E> {
    fn new(bottle_id: i64, engine: Option<E>) -> Self {
        WebStorageEnvironment {
            data: engine
                .as_ref()
                .and_then(|engine| engine.load().ok())
                .unwrap_or_default(),
            bottle_id,
            engine,
        }
    }

    fn set(&mut self, key: String, value: String) -> Option<String> {
        if let Some(engine) = &mut self.engine {
            let _ = engine.set(&key, &value);
        }
        self.data.insert(key, value)
    }

    fn remove(&mut self, key: &str) -> Option<String> {
        let old_value = self.data.remove(key)?;
        if let Some(engine) = &mut self.engine {
            let _ = engine.delete(key);
        }
        Some(old_value)
    }

    fn clear(&mut self) -> bool {
        let changed = self.data.clear();
        if changed && let Some(engine) = &mut self.engine {
            let _ = engine.clear();
        }
        changed
    }
}

impl WebStorageEnvironment<SqliteEngine> {
    /// Looks up the existing `localStorage` database of `origin`, without creating it.
    fn open(
        client_storage: &ClientStorageThreadHandle,
        origin: &ImmutableOrigin,
    ) -> Result<Self, String> {
        // <https://html.spec.whatwg.org/multipage/#dom-localstorage>
        // Let map be the result of running obtain a local storage bottle map with this's
        // relevant settings object and "localStorage".
        let bottle_id = recv_reply(client_storage.obtain_a_storage_bottle_map(
            StorageType::Local,
            None,
            StorageIdentifier::LocalStorage,
            origin.clone(),
        ))?
        .bottle_id;
        let engine =
            recv_reply(client_storage.get_database(bottle_id, LOCAL_STORAGE_DB_NAME.to_owned()))?
                .map(|path| SqliteEngine::new(&path))
                .transpose()
                .map_err(|error| error.to_string())?;
        Ok(Self::new(bottle_id, engine))
    }

    fn ensure_database(
        &mut self,
        client_storage: &ClientStorageThreadHandle,
    ) -> Result<(), String> {
        if self.engine.is_none() {
            let (path, _created) = recv_reply(
                client_storage.create_database(self.bottle_id, LOCAL_STORAGE_DB_NAME.to_owned()),
            )?;
            self.engine = Some(SqliteEngine::new(&path).map_err(|error| error.to_string())?);
        }
        Ok(())
    }
}

struct WebStorageManager {
    port: GenericReceiver<WebStorageThreadMsg>,
    client_storage: ClientStorageThreadHandle,
    session_storage_origins: StorageOrigins,
    session_data: FxHashMap<WebViewId, FxHashMap<ImmutableOrigin, OriginEntry>>,
    environments: FxHashMap<ImmutableOrigin, WebStorageEnvironment<SqliteEngine>>,
}

impl WebStorageManager {
    fn new(
        port: GenericReceiver<WebStorageThreadMsg>,
        client_storage: ClientStorageThreadHandle,
    ) -> WebStorageManager {
        WebStorageManager {
            port,
            client_storage,
            session_storage_origins: StorageOrigins::new(),
            session_data: FxHashMap::default(),
            environments: FxHashMap::default(),
        }
    }
}

impl WebStorageManager {
    fn start(&mut self) {
        while let Ok(message) = self.port.recv() {
            match message {
                WebStorageThreadMsg::Length(sender, storage_type, webview_id, url) => {
                    self.length(sender, storage_type, webview_id, url)
                },
                WebStorageThreadMsg::Key(sender, storage_type, webview_id, url, index) => {
                    self.key(sender, storage_type, webview_id, url, index)
                },
                WebStorageThreadMsg::Keys(sender, storage_type, webview_id, url) => {
                    self.keys(sender, storage_type, webview_id, url)
                },
                WebStorageThreadMsg::SetItem(
                    sender,
                    storage_type,
                    webview_id,
                    url,
                    name,
                    value,
                ) => {
                    self.set_item(sender, storage_type, webview_id, url, name, value);
                },
                WebStorageThreadMsg::GetItem(sender, storage_type, webview_id, url, name) => {
                    self.request_item(sender, storage_type, webview_id, url, name)
                },
                WebStorageThreadMsg::RemoveItem(sender, storage_type, webview_id, url, name) => {
                    self.remove_item(sender, storage_type, webview_id, url, name);
                },
                WebStorageThreadMsg::Clear(sender, storage_type, webview_id, url) => {
                    self.clear(sender, storage_type, webview_id, url);
                },
                WebStorageThreadMsg::Clone {
                    sender,
                    src: src_webview_id,
                    dest: dest_webview_id,
                } => {
                    self.clone(src_webview_id, dest_webview_id);
                    let _ = sender.send(());
                },
                WebStorageThreadMsg::ListOrigins(sender, storage_type) => {
                    let _ = sender.send(self.origin_descriptors(storage_type));
                },
                WebStorageThreadMsg::ClearDataForSites(sender, storage_type, sites) => {
                    self.clear_data_for_sites(storage_type, &sites);
                    let _ = sender.send(());
                },
                WebStorageThreadMsg::CollectMemoryReport(sender) => {
                    let reports = self.collect_memory_reports();
                    sender.send(ProcessReports::new(reports));
                },
                WebStorageThreadMsg::Exit(sender) => {
                    // Nothing to do since we save localstorage set eagerly.
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }

    fn collect_memory_reports(&self) -> Vec<Report> {
        let mut reports = vec![];
        perform_memory_report(|ops| {
            reports.push(Report {
                path: path!["storage", "local"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.environments.size_of(ops),
            });

            reports.push(Report {
                path: path!["storage", "session"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.session_data.size_of(ops) + self.session_storage_origins.size_of(ops),
            });
        });
        reports
    }

    /// Returns the `localStorage` environment of `origin`, looking it up on a cache miss.
    fn local_environment<'a>(
        environments: &'a mut FxHashMap<ImmutableOrigin, WebStorageEnvironment<SqliteEngine>>,
        client_storage: &ClientStorageThreadHandle,
        origin: &ImmutableOrigin,
    ) -> Option<&'a mut WebStorageEnvironment<SqliteEngine>> {
        match environments.entry(origin.clone()) {
            Entry::Occupied(entry) => Some(entry.into_mut()),
            Entry::Vacant(entry) => match WebStorageEnvironment::open(client_storage, origin) {
                Ok(environment) => Some(entry.insert(environment)),
                Err(error) => {
                    warn!("Failed to open localStorage of {origin:?}: {error}");
                    None
                },
            },
        }
    }

    /// Returns the origins, with their bottle ids, that have a `localStorage` database.
    fn local_storage_origins(&self) -> Vec<(String, i64)> {
        recv_reply(
            self.client_storage
                .list_origins(StorageType::Local, StorageIdentifier::LocalStorage),
        )
        .unwrap_or_else(|error| {
            warn!("Failed to list localStorage origins: {error}");
            vec![]
        })
    }

    fn select_data(
        &mut self,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: &ImmutableOrigin,
    ) -> Option<&OriginEntry> {
        match storage_type {
            WebStorageType::Session => self
                .session_data
                .get(&webview_id)
                .and_then(|origin_map| origin_map.get(origin)),
            WebStorageType::Local => {
                Self::local_environment(&mut self.environments, &self.client_storage, origin)
                    .map(|environment| &environment.data)
            },
        }
    }

    fn select_session_data_mut(
        &mut self,
        webview_id: WebViewId,
        origin: &ImmutableOrigin,
    ) -> Option<&mut OriginEntry> {
        self.session_data
            .get_mut(&webview_id)
            .and_then(|origin_map| origin_map.get_mut(origin))
    }

    fn length(
        &mut self,
        sender: GenericSender<usize>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let data = self.select_data(storage_type, webview_id, &origin);
        let _ = sender.send(data.map_or(0, |entry| entry.inner().len()));
    }

    fn key(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        index: u32,
    ) {
        let data = self.select_data(storage_type, webview_id, &origin);
        let key = data
            .and_then(|entry| entry.inner().keys().nth(index as usize))
            .cloned();
        let _ = sender.send(key);
    }

    fn keys(
        &mut self,
        sender: GenericSender<Vec<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let data = self.select_data(storage_type, webview_id, &origin);
        let keys = data.map_or(vec![], |entry| entry.inner().keys().cloned().collect());
        let _ = sender.send(keys);
    }

    /// Sends Ok(changed, Some(old_value)) in case there was a previous
    /// value with the same key name but with different value name
    /// otherwise sends Err(()) to indicate that the operation would result in
    /// exceeding the quota limit
    fn set_item(
        &mut self,
        sender: GenericSender<Result<(bool, Option<String>), ()>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
        value: String,
    ) {
        let result = match storage_type {
            WebStorageType::Session => {
                self.session_storage_origins
                    .ensure_origin_descriptor(&origin);
                let entry = self
                    .session_data
                    .entry(webview_id)
                    .or_default()
                    .entry(origin)
                    .or_default();
                entry.check_insert(&name, &value).map(|changed| {
                    if changed {
                        (true, entry.insert(name, value))
                    } else {
                        (false, None)
                    }
                })
            },
            WebStorageType::Local => self.set_local_item(&origin, name, value),
        };
        let _ = sender.send(result);
    }

    fn set_local_item(
        &mut self,
        origin: &ImmutableOrigin,
        name: String,
        value: String,
    ) -> Result<(bool, Option<String>), ()> {
        let environment =
            Self::local_environment(&mut self.environments, &self.client_storage, origin)
                .ok_or(())?;
        if !environment.data.check_insert(&name, &value)? {
            return Ok((false, None));
        }
        if let Err(error) = environment.ensure_database(&self.client_storage) {
            warn!("Failed to create localStorage database of {origin:?}: {error}");
            return Err(());
        }
        Ok((true, environment.set(name, value)))
    }

    fn request_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
    ) {
        let data = self.select_data(storage_type, webview_id, &origin);
        let _ = sender.send(data.and_then(|entry| entry.inner().get(&name)).cloned());
    }

    /// Sends Some(old_value) in case there was a previous value with the key name, otherwise sends None
    fn remove_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
        name: String,
    ) {
        let old_value = match storage_type {
            WebStorageType::Session => self
                .select_session_data_mut(webview_id, &origin)
                .and_then(|entry| entry.remove(&name)),
            WebStorageType::Local => {
                Self::local_environment(&mut self.environments, &self.client_storage, &origin)
                    .and_then(|environment| environment.remove(&name))
            },
        };
        let _ = sender.send(old_value);
    }

    fn clear(
        &mut self,
        sender: GenericSender<bool>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: ImmutableOrigin,
    ) {
        let changed = match storage_type {
            WebStorageType::Session => self
                .select_session_data_mut(webview_id, &origin)
                .is_some_and(|entry| entry.clear()),
            WebStorageType::Local => {
                Self::local_environment(&mut self.environments, &self.client_storage, &origin)
                    .is_some_and(|environment| environment.clear())
            },
        };
        let _ = sender.send(changed);
    }

    fn clone(&mut self, src_webview_id: WebViewId, dest_webview_id: WebViewId) {
        let Some(src_origin_entries) = self.session_data.get(&src_webview_id) else {
            return;
        };

        let dest_origin_entries = src_origin_entries.clone();
        self.session_data
            .insert(dest_webview_id, dest_origin_entries);
    }

    fn origin_descriptors(&mut self, storage_type: WebStorageType) -> Vec<OriginDescriptor> {
        match storage_type {
            WebStorageType::Session => self.session_storage_origins.origin_descriptors(),
            WebStorageType::Local => self
                .local_storage_origins()
                .into_iter()
                .map(|(origin, _)| OriginDescriptor::new(origin))
                .collect(),
        }
    }

    fn clear_data_for_sites(&mut self, storage_type: WebStorageType, sites: &[String]) {
        match storage_type {
            WebStorageType::Session => {
                let origins = self.session_storage_origins.take_origins_for_sites(sites);

                self.session_data.retain(|_, origins_map| {
                    for origin in &origins {
                        origins_map.remove(origin);
                    }
                    !origins_map.is_empty()
                });
            },
            WebStorageType::Local => {
                for (origin, bottle_id) in self.local_storage_origins() {
                    let Some(origin) = origin_for_sites(&origin, sites) else {
                        continue;
                    };

                    // Close the database before deleting its directory.
                    self.environments.remove(&origin);

                    let receiver = self
                        .client_storage
                        .delete_database(bottle_id, LOCAL_STORAGE_DB_NAME.to_owned());
                    if let Err(error) = recv_reply(receiver) {
                        warn!("Failed to delete localStorage of {origin:?}: {error}");
                    }
                }
            },
        }
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::{Deref, DerefMut};

use http::header::VARY;
use http::{HeaderMap, Method};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::http_status::HttpStatus;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::client_storage::StorageProxyMap;

#[derive(Debug, Deserialize, Serialize)]
pub enum CacheStorageError<T> {
    Internal(T),
}

/// The request of an entry in a
/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheRequest {
    pub url: ServoUrl,
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub method: Method,
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub headers: HeaderMap,
}

/// <https://fetch.spec.whatwg.org/#concept-response-type>
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum CacheResponseType {
    Basic,
    Cors,
    Default,
    Error,
    Opaque,
    OpaqueRedirect,
}

/// The response of an entry in a
/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheResponse {
    pub response_type: CacheResponseType,
    pub url: Option<ServoUrl>,
    pub status: HttpStatus,
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub headers: HeaderMap,
    #[serde(with = "serde_bytes")]
    pub body: Option<Vec<u8>>,
}

/// <https://w3c.github.io/ServiceWorker/#dictdef-cachequeryoptions>
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct QueryOptions {
    pub ignore_search: bool,
    pub ignore_method: bool,
    pub ignore_vary: bool,
}

/// The exceptions thrown by <https://w3c.github.io/ServiceWorker/#batch-cache-operations>.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum BatchCacheOperationsError {
    Type,
    InvalidState,
}

/// The field-values of the `Vary` header in `headers`.
pub fn vary_field_values(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CacheStorageThreadHandle {
    sender: GenericSender<CacheStorageThreadMessage>,
}

impl CacheStorageThreadHandle {
    pub fn new(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle { sender }
    }
}

impl From<CacheStorageThreadHandle> for GenericSender<CacheStorageThreadMessage> {
    fn from(handle: CacheStorageThreadHandle) -> Self {
        handle.sender
    }
}

impl From<GenericSender<CacheStorageThreadMessage>> for CacheStorageThreadHandle {
    fn from(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle::new(sender)
    }
}

impl Deref for CacheStorageThreadHandle {
    type Target = GenericSender<CacheStorageThreadMessage>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

impl DerefMut for CacheStorageThreadHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sender
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadMessage {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    HasCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    OpenCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    MatchAll {
        cache_name: String,
        request: Option<CacheRequest>,
        options: QueryOptions,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>, or
    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match> if `cache_name` is `None`.
    Match {
        cache_name: Option<String>,
        request: CacheRequest,
        options: QueryOptions,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations> with "put" operations.
    Put {
        cache_name: String,
        operations: Vec<(CacheRequest, CacheResponse)>,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations> with a "delete" operation.
    Delete {
        cache_name: String,
        request: CacheRequest,
        options: QueryOptions,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    Keys {
        cache_name: String,
        request: Option<CacheRequest>,
        options: QueryOptions,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    DeleteCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    CacheNames {
        origin: ImmutableOrigin,
        callback: GenericCallback<CacheStorageThreadResponse>,
    },
    Exit(GenericSender<()>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadResponse {
    HasCacheResult(Result<bool, String>),
    OpenCacheResult {
        result: Result<(), String>,
        cache_name: String,
    },
    MatchAllResult(Vec<CacheResponse>),
    MatchResult(Option<CacheResponse>),
    PutResult(Result<(), BatchCacheOperationsError>),
    DeleteResult(bool),
    KeysResult(Vec<CacheRequest>),
    DeleteCacheResult(Result<bool, String>),
    CacheNames(Vec<String>),
}

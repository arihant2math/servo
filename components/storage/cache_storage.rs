/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::fmt::Debug;
use std::thread;

use http::Method;
use http::header::{HeaderMap, HeaderName, VARY};
use indexmap::IndexMap;
use log::error;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{
    BatchCacheOperationsError, CacheRequest, CacheResponse, CacheStorageError,
    CacheStorageThreadHandle, CacheStorageThreadMessage, CacheStorageThreadResponse, QueryOptions,
    vary_field_values,
};
use storage_traits::client_storage::StorageProxyMap;

trait CacheStorageEngine {
    type Error: Debug;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<(), CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    fn match_all(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: Option<&CacheRequest>,
        options: QueryOptions,
    ) -> Vec<CacheResponse>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match>
    fn match_response(
        &self,
        origin: &ImmutableOrigin,
        cache_name: Option<&str>,
        request: &CacheRequest,
        options: QueryOptions,
    ) -> Option<CacheResponse>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-put>
    fn put(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        operations: Vec<(CacheRequest, CacheResponse)>,
    ) -> Result<(), BatchCacheOperationsError>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    fn delete(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: CacheRequest,
        options: QueryOptions,
    ) -> bool;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    fn keys(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: Option<&CacheRequest>,
        options: QueryOptions,
    ) -> Vec<CacheRequest>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        proxy_map: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>>;
}

/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>
#[derive(Clone, Default)]
pub struct RequestResponseList {
    /// A list of tuples consisting of a request (a request) and a response (a response)
    pub list: Vec<(CacheRequest, CacheResponse)>,
}

/// <https://w3c.github.io/ServiceWorker/#dfn-cache-batch-operation>
enum CacheBatchOperation {
    Delete {
        request: CacheRequest,
        options: QueryOptions,
    },
    Put {
        request: CacheRequest,
        response: CacheResponse,
    },
}

/// The combined value given `name` and `headers`, or `None` if `headers` does not contain `name`.
fn combined_value(name: &str, headers: &HeaderMap) -> Option<Vec<u8>> {
    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    let mut values = headers.get_all(name).iter().peekable();
    values.peek()?;
    Some(
        values
            .map(|value| value.as_bytes())
            .collect::<Vec<_>>()
            .join(&b", "[..]),
    )
}

/// <https://w3c.github.io/ServiceWorker/#request-matches-cached-item>
fn request_matches_cached_item(
    request_query: &CacheRequest,
    request: &CacheRequest,
    response: Option<&CacheResponse>,
    options: QueryOptions,
) -> bool {
    // Step 1. If options["ignoreMethod"] is false and request’s method is not `GET`, return false.
    if !options.ignore_method && request.method != Method::GET {
        return false;
    }

    // Step 2. Let queryURL be requestQuery’s url.
    let mut query_url = request_query.url.clone();

    // Step 3. Let cachedURL be request’s url.
    let mut cached_url = request.url.clone();

    // Step 4. If options["ignoreSearch"] is true, then:
    if options.ignore_search {
        // Step 4.1. Set cachedURL’s query to the empty string.
        cached_url.as_mut_url().set_query(Some(""));

        // Step 4.2. Set queryURL’s query to the empty string.
        query_url.as_mut_url().set_query(Some(""));
    }

    // Step 5. If queryURL does not equal cachedURL with the exclude fragment flag set, then return false.
    if !query_url.is_equal_excluding_fragments(&cached_url) {
        return false;
    }

    // Step 6. If response is null, options["ignoreVary"] is true, or response’s header list
    // does not contain `Vary`, then return true.
    let Some(response) = response else {
        return true;
    };
    if options.ignore_vary || !response.headers.contains_key(VARY) {
        return true;
    }

    // Step 7. Let fieldValues be the list containing the elements corresponding to the
    // field-values of the Vary header for the value of the header with name `Vary`.
    // Step 8. For each fieldValue in fieldValues:
    // Step 8.1. If fieldValue matches "*", or the combined value given fieldValue and request’s
    // header list does not match the combined value given fieldValue and requestQuery’s header
    // list, then return false.
    // Step 9. Return true.
    vary_field_values(&response.headers).all(|field_value| {
        field_value != "*" &&
            combined_value(field_value, &request.headers) ==
                combined_value(field_value, &request_query.headers)
    })
}

impl RequestResponseList {
    /// <https://w3c.github.io/ServiceWorker/#query-cache>
    /// Note: returns the matching entries rather than copies of them.
    fn query_cache<'a>(
        &'a self,
        request_query: &'a CacheRequest,
        options: QueryOptions,
    ) -> impl Iterator<Item = &'a (CacheRequest, CacheResponse)> {
        // Step 5. For each requestResponse of storage:
        // Step 5.1. Let cachedRequest be requestResponse’s request.
        // Step 5.2. Let cachedResponse be requestResponse’s response.
        // Step 5.3. If Request Matches Cached Item with requestQuery, cachedRequest,
        // cachedResponse, and options returns true, then add requestResponse to resultList.
        self.list
            .iter()
            .filter(move |(cached_request, cached_response)| {
                request_matches_cached_item(
                    request_query,
                    cached_request,
                    Some(cached_response),
                    options,
                )
            })
    }

    /// Removes the entries returned by <https://w3c.github.io/ServiceWorker/#query-cache>
    /// from this list, and returns them.
    fn remove_matching(
        &mut self,
        request_query: &CacheRequest,
        options: QueryOptions,
    ) -> Vec<(CacheRequest, CacheResponse)> {
        let (removed, kept) = std::mem::take(&mut self.list).into_iter().partition(
            |(cached_request, cached_response)| {
                request_matches_cached_item(
                    request_query,
                    cached_request,
                    Some(cached_response),
                    options,
                )
            },
        );
        self.list = kept;
        removed
    }

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations>
    /// Note: the spec's resultList always contains every operation; this returns the entries
    /// removed by "delete" operations instead, as needed by
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>.
    fn batch_cache_operations(
        &mut self,
        operations: Vec<CacheBatchOperation>,
    ) -> Result<Vec<(CacheRequest, CacheResponse)>, BatchCacheOperationsError> {
        // Step 1. Let cache be the relevant request response list.
        // Step 2. Let backupCache be a new request response list that is a copy of cache.
        let backup_cache = self.list.clone();

        // Step 3. Let addedItems be an empty list.
        let mut added_items = RequestResponseList::default();

        // Step 4. Try running the following substeps atomically:
        let result = (|| {
            // Step 4.1. Let resultList be an empty list.
            let mut result_list = Vec::new();

            // Step 4.2. For each operation in operations:
            for operation in operations {
                match operation {
                    // Step 4.2.5. If operation’s type matches "delete", then:
                    CacheBatchOperation::Delete { request, options } => {
                        // Step 4.2.3. If the result of running Query Cache with operation’s
                        // request, operation’s options, and addedItems is not empty, throw an
                        // "InvalidStateError" DOMException.
                        if added_items.query_cache(&request, options).next().is_some() {
                            return Err(BatchCacheOperationsError::InvalidState);
                        }

                        // Step 4.2.5.1. Set requestResponses to the result of running Query
                        // Cache with operation’s request and operation’s options.
                        // Step 4.2.5.2. For each requestResponse in requestResponses:
                        // Step 4.2.5.2.1. Remove the item whose value matches requestResponse
                        // from cache.
                        result_list.extend(self.remove_matching(&request, options));
                    },
                    // Step 4.2.6. Else if operation’s type matches "put", then:
                    CacheBatchOperation::Put { request, response } => {
                        // Step 4.2.3. If the result of running Query Cache with operation’s
                        // request, operation’s options, and addedItems is not empty, throw an
                        // "InvalidStateError" DOMException.
                        if added_items
                            .query_cache(&request, QueryOptions::default())
                            .next()
                            .is_some()
                        {
                            return Err(BatchCacheOperationsError::InvalidState);
                        }

                        // Step 4.2.6.3. If r’s url’s scheme is not one of "http" and "https",
                        // throw a TypeError.
                        if !matches!(request.url.scheme(), "http" | "https") {
                            return Err(BatchCacheOperationsError::Type);
                        }

                        // Step 4.2.6.4. If r’s method is not `GET`, throw a TypeError.
                        if request.method != Method::GET {
                            return Err(BatchCacheOperationsError::Type);
                        }

                        // Step 4.2.6.6. Set requestResponses to the result of running Query
                        // Cache with operation’s request.
                        // Step 4.2.6.7. For each requestResponse of requestResponses:
                        // Step 4.2.6.7.1. Remove the item whose value matches requestResponse
                        // from cache.
                        self.remove_matching(&request, QueryOptions::default());

                        // Step 4.2.6.8. Append operation’s request/operation’s response to cache.
                        self.list.push((request.clone(), response.clone()));

                        // Step 4.2.6.10. Append operation’s request/operation’s response to
                        // addedItems.
                        added_items.list.push((request, response));
                    },
                }
            }

            // Step 4.3. Return resultList.
            Ok(result_list)
        })();

        // Step 5. And then, if an exception was thrown, then:
        if result.is_err() {
            // Step 5.1. Remove all the items from the relevant request response list.
            // Step 5.2. For each requestResponse of backupCache:
            // Step 5.2.1. Append requestResponse to the relevant request response list.
            self.list = backup_cache;
        }

        // Step 5.3. Throw the exception.
        result
    }
}

pub struct MemCacheStorageEngine {
    /// “A name to cache map is an ordered map”
    /// <https://w3c.github.io/ServiceWorker/#dfn-name-to-cache-map>
    caches_by_origin: HashMap<ImmutableOrigin, IndexMap<String, RequestResponseList>>,
}

impl MemCacheStorageEngine {
    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    fn cache(&self, origin: &ImmutableOrigin, cache_name: &str) -> Option<&RequestResponseList> {
        self.caches_by_origin.get(origin)?.get(cache_name)
    }

    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    fn cache_mut(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: &str,
    ) -> Option<&mut RequestResponseList> {
        self.caches_by_origin.get_mut(origin)?.get_mut(cache_name)
    }
}

impl CacheStorageEngine for MemCacheStorageEngine {
    type Error = ();

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    /// The parallel steps.
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 2.1:For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
        // Step 2.2: Resolve promise with false.
        // Note: promise resolved in the callback in CacheStorage.
        Ok(self
            .caches_by_origin
            .get(origin)
            .is_some_and(|caches| caches.contains_key(cache_name)))
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    /// The parallel steps.
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<(), CacheStorageError<Self::Error>> {
        // Step 2.1: For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, then:
        // Resolve promise with a new Cache object that represents value.
        // Note: promise resolved in script.
        if self.has_cache(&origin, &cache_name)? {
            // Step 2.1.2: Abort these steps.
            return Ok(());
        }

        // Step 2.2: Let cache be a new request response list.
        let cache = RequestResponseList::default();

        // Step 2.3: Set the relevant name to cache map[cacheName] to cache.
        // If this cache write operation failed due to exceeding the granted quota limit,
        // reject promise with a QuotaExceededError and abort these steps.
        // Note: there are no quota checks storage side at this point.
        let Ok(response) = proxy_map
            .handle
            .create_database(proxy_map.bottle_id, cache_name.clone())
            .recv()
        else {
            return Err(CacheStorageError::Internal(()));
        };
        if response.is_err() {
            return Err(CacheStorageError::Internal(()));
        }
        self.caches_by_origin
            .entry(origin)
            .or_default()
            .insert(cache_name, cache);

        // Step 2.4: Resolve promise with a new Cache object that represents cache.
        // Note: promise resolved in script.
        Ok(())
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    /// The parallel steps.
    fn match_all(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: Option<&CacheRequest>,
        options: QueryOptions,
    ) -> Vec<CacheResponse> {
        let Some(cache) = self.cache(origin, cache_name) else {
            return Vec::new();
        };

        // Step 5.1. Let responses be an empty list.
        match request {
            // Step 5.2. If the optional argument request is omitted, then:
            // Step 5.2.1. For each requestResponse of the relevant request response list:
            // Step 5.2.1.1. Add a copy of requestResponse’s response to responses.
            None => cache
                .list
                .iter()
                .map(|(_, response)| response.clone())
                .collect(),
            // Step 5.3. Else:
            // Step 5.3.1. Let requestResponses be the result of running Query Cache with r and options.
            // Step 5.3.2. For each requestResponse of requestResponses:
            // Step 5.3.2.1. Add a copy of requestResponse’s response to responses.
            Some(request) => cache
                .query_cache(request, options)
                .map(|(_, response)| response.clone())
                .collect(),
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match>
    /// The parallel steps, which run <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    /// for each cache.
    fn match_response(
        &self,
        origin: &ImmutableOrigin,
        cache_name: Option<&str>,
        request: &CacheRequest,
        options: QueryOptions,
    ) -> Option<CacheResponse> {
        // Step 1. If options["cacheName"] exists, then:
        // Step 1.1.1. For each cacheName → cache of the relevant name to cache map:
        // Step 1.1.1.1. If options["cacheName"] matches cacheName, then resolve promise with
        // the result of running the algorithm specified in match(request, options) of Cache.
        // Step 2. Else:
        // Step 2.2. For each cacheName → cache of the relevant name to cache map, resolve with
        // the result of running match(request, options) of Cache if it is not undefined.
        self.caches_by_origin
            .get(origin)?
            .iter()
            .filter(|(name, _)| cache_name.is_none_or(|cache_name| cache_name == *name))
            .find_map(|(_, cache)| {
                // <https://w3c.github.io/ServiceWorker/#dom-cache-match>
                // Step 2.4.2.1. Resolve promise with the first element of responses.
                cache
                    .query_cache(request, options)
                    .next()
                    .map(|(_, response)| response.clone())
            })
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-put>
    /// Step 19.2.2: Invoke Batch Cache Operations with operations.
    fn put(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        operations: Vec<(CacheRequest, CacheResponse)>,
    ) -> Result<(), BatchCacheOperationsError> {
        let Some(cache) = self.cache_mut(origin, cache_name) else {
            return Ok(());
        };
        let operations = operations
            .into_iter()
            .map(|(request, response)| CacheBatchOperation::Put { request, response })
            .collect();
        cache.batch_cache_operations(operations).map(|_| ())
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    /// Step 12.2: Let requestResponses be the result of running Batch Cache Operations with operations.
    fn delete(
        &mut self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: CacheRequest,
        options: QueryOptions,
    ) -> bool {
        let Some(cache) = self.cache_mut(origin, cache_name) else {
            return false;
        };
        cache
            .batch_cache_operations(vec![CacheBatchOperation::Delete { request, options }])
            .is_ok_and(|request_responses| !request_responses.is_empty())
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    /// The parallel steps.
    fn keys(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        request: Option<&CacheRequest>,
        options: QueryOptions,
    ) -> Vec<CacheRequest> {
        let Some(cache) = self.cache(origin, cache_name) else {
            return Vec::new();
        };

        // Step 5.1. Let requests be an empty list.
        match request {
            // Step 5.2. If the optional argument request is omitted, then:
            // Step 5.2.1. For each requestResponse of the relevant request response list:
            // Step 5.2.1.1. Add requestResponse’s request to requests.
            None => cache
                .list
                .iter()
                .map(|(request, _)| request.clone())
                .collect(),
            // Step 5.3. Else:
            // Step 5.3.1. Let requestResponses be the result of running Query Cache with r and options.
            // Step 5.3.2. For each requestResponse of requestResponses:
            // Step 5.3.2.1. Add requestResponse’s request to requests.
            Some(request) => cache
                .query_cache(request, options)
                .map(|(request, _)| request.clone())
                .collect(),
        }
    }

    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<String> {
        // Step 2.1: Let cacheKeys be the result of getting the keys of the relevant name to cache map.
        // Note: The items in the result ordered set are in the order that their corresponding entry
        // was added to the name to cache map.
        self.caches_by_origin
            .get(origin)
            .map(|caches| caches.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    /// The "running the algorithm specified in has" part, and the parallel steps.
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        proxy: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists,
        // performs the following substeps:
        // Note: skipping th promise here.

        // Step 2.1: If cacheExists is false, then:
        // Step 2.1.1: Return false.
        let Some(caches) = self.caches_by_origin.get_mut(&origin) else {
            return Ok(false);
        };

        // Step 2.3: Run the following substeps in parallel:
        // Step 2.3.1: Remove the relevant name to cache map[cacheName].
        let has = caches.shift_remove(cache_name).is_some();
        if caches.is_empty() {
            self.caches_by_origin.remove(&origin);
        }

        if has {
            let Ok(response) = proxy
                .handle
                .delete_database(proxy.bottle_id, cache_name.to_string())
                .recv()
            else {
                return Err(CacheStorageError::Internal(()));
            };
            if response.is_err() {
                return Err(CacheStorageError::Internal(()));
            }
        }

        // Step 2.3.2: Resolve cacheJobPromise with true.
        // Note: promise resolved in script.
        Ok(has)
    }
}

pub trait CacheStorageThreadFactory {
    fn new() -> Self;
}

impl CacheStorageThreadFactory for CacheStorageThreadHandle {
    // Current memory-only implementation needs no tempdir or config dir.
    fn new() -> CacheStorageThreadHandle {
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let sender_clone = generic_sender.clone();
        thread::Builder::new()
            .name("CacheStorageThread".to_owned())
            .spawn(move || {
                let engine = MemCacheStorageEngine {
                    caches_by_origin: Default::default(),
                };
                let mut cache_storage_thread =
                    CacheStorageThread::new(sender_clone, generic_receiver, engine);
                cache_storage_thread.start();
            })
            .expect("Thread spawning failed");

        CacheStorageThreadHandle::new(generic_sender)
    }
}

struct CacheStorageThread<E: CacheStorageEngine> {
    receiver: GenericReceiver<CacheStorageThreadMessage>,
    // Note: a sender to self might be required later for the storage engine.
    _sender: GenericSender<CacheStorageThreadMessage>,
    engine: E,
}

impl<E> CacheStorageThread<E>
where
    E: CacheStorageEngine,
{
    pub fn new(
        _sender: GenericSender<CacheStorageThreadMessage>,
        receiver: GenericReceiver<CacheStorageThreadMessage>,
        engine: E,
    ) -> CacheStorageThread<E> {
        CacheStorageThread {
            _sender,
            receiver,
            engine,
        }
    }

    pub fn start(&mut self) {
        while let Ok(message) = self.receiver.recv() {
            match message {
                CacheStorageThreadMessage::HasCache {
                    cache_name,
                    callback,
                    proxy: _,
                    origin,
                } => {
                    let result = self.engine.has_cache(&origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::HasCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for HasCache message.");
                    }
                },
                CacheStorageThreadMessage::OpenCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    let result = self
                        .engine
                        .open_cache(origin.clone(), cache_name.clone(), &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::OpenCacheResult {
                            result: result.map_err(|e| format!("{:?}", e)),
                            cache_name,
                        })
                        .is_err()
                    {
                        error!("Failed to send response to script for OpenCache message.");
                    }
                },
                CacheStorageThreadMessage::MatchAll {
                    cache_name,
                    request,
                    options,
                    callback,
                    origin,
                } => {
                    let responses =
                        self.engine
                            .match_all(&origin, &cache_name, request.as_ref(), options);
                    if callback
                        .send(CacheStorageThreadResponse::MatchAllResult(responses))
                        .is_err()
                    {
                        error!("Failed to send response to script for MatchAll message.");
                    }
                },
                CacheStorageThreadMessage::Match {
                    cache_name,
                    request,
                    options,
                    callback,
                    origin,
                } => {
                    let response = self.engine.match_response(
                        &origin,
                        cache_name.as_deref(),
                        &request,
                        options,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchResult(response))
                        .is_err()
                    {
                        error!("Failed to send response to script for Match message.");
                    }
                },
                CacheStorageThreadMessage::Put {
                    cache_name,
                    operations,
                    callback,
                    origin,
                } => {
                    let result = self.engine.put(&origin, &cache_name, operations);
                    if callback
                        .send(CacheStorageThreadResponse::PutResult(result))
                        .is_err()
                    {
                        error!("Failed to send response to script for Put message.");
                    }
                },
                CacheStorageThreadMessage::Delete {
                    cache_name,
                    request,
                    options,
                    callback,
                    origin,
                } => {
                    let deleted = self.engine.delete(&origin, &cache_name, request, options);
                    if callback
                        .send(CacheStorageThreadResponse::DeleteResult(deleted))
                        .is_err()
                    {
                        error!("Failed to send response to script for Delete message.");
                    }
                },
                CacheStorageThreadMessage::Keys {
                    cache_name,
                    request,
                    options,
                    callback,
                    origin,
                } => {
                    let requests =
                        self.engine
                            .keys(&origin, &cache_name, request.as_ref(), options);
                    if callback
                        .send(CacheStorageThreadResponse::KeysResult(requests))
                        .is_err()
                    {
                        error!("Failed to send response to script for Keys message.");
                    }
                },
                CacheStorageThreadMessage::CacheNames { origin, callback } => {
                    let names = self.engine.cache_names(&origin);
                    if callback
                        .send(CacheStorageThreadResponse::CacheNames(names))
                        .is_err()
                    {
                        error!("Failed to send response to script for CacheNames message.");
                    }
                },
                CacheStorageThreadMessage::DeleteCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    let result = self
                        .engine
                        .delete_cache(origin.clone(), &cache_name, &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::DeleteCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for DeleteCache message.");
                    }
                },
                CacheStorageThreadMessage::Exit(sender) => {
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }
}

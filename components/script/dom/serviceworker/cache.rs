/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use dom_struct::dom_struct;
use http::Method;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSend};
use storage_traits::cache_storage::{
    BatchCacheOperationsError, CacheRequest, CacheResponse, CacheResponseType,
    CacheStorageThreadMessage, CacheStorageThreadResponse, QueryOptions, vary_field_values,
};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::{
    RequestInfo, RequestInit, RequestMethods,
};
use crate::dom::bindings::codegen::Bindings::ResponseBinding::{
    ResponseMethods, ResponseType as DOMResponseType,
};
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::CacheQueryOptions;
use crate::dom::bindings::conversions::root_from_handlevalue;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::headers::Guard;
use crate::dom::promise::wait_for_all;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::stream::readablestream::ReadableStream;
use crate::dom::{Promise, RootedPromise, TracedPromise};
use crate::fetch::body::BodyMixin;
use crate::fetch::fetch;

/// <https://w3c.github.io/ServiceWorker/#cache>
#[dom_struct]
pub(crate) struct Cache {
    reflector_: Reflector,

    /// The name used to identify
    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    name: TracedDOMString,

    #[no_trace]
    callback: DomRefCell<Option<GenericCallback<CacheStorageThreadResponse>>>,

    // Dequeue of pending promises for backend operations.
    pending_promises: DomRefCell<VecDeque<TracedPromise>>,
}

impl Cache {
    fn new_inherited(name: DOMString) -> Cache {
        Cache {
            reflector_: Reflector::new(),
            name: name.traced(),
            callback: Default::default(),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope, name: DOMString) -> DomRoot<Cache> {
        reflect_dom_object(cx, Box::new(Cache::new_inherited(name)), global)
    }

    /// Setup the callback to the backend service, if this hasn't been done already.
    fn get_or_setup_callback(&self) -> GenericCallback<CacheStorageThreadResponse> {
        if let Some(cb) = self.callback.borrow().as_ref() {
            return cb.clone();
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => Some(inner),
                Err(err) => {
                    error!("Error in Cache callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let cache = response_listener.root();
                cache.handle_response(cx, response)
            }));
        })
        .expect("Could not create Cache callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    /// Run the parallel steps of an operation in the backend; `promise` is settled with the
    /// result in `handle_response`.
    fn run_in_parallel(
        &self,
        cx: &mut JSContext,
        promise: &RootedPromise,
        message: impl FnOnce(
            String,
            GenericCallback<CacheStorageThreadResponse>,
        ) -> CacheStorageThreadMessage,
    ) {
        let message = message(self.name.to_string(), self.get_or_setup_callback());
        if self.global().storage_threads().send(message).is_err() {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return;
        }

        self.pending_promises
            .borrow_mut()
            .push_back(promise.to_traced());
    }

    fn handle_response(&self, cx: &mut JSContext, response: Option<CacheStorageThreadResponse>) {
        let Some(promise) = self
            .pending_promises
            .borrow_mut()
            .pop_front()
            .map(|promise| promise.root(cx))
        else {
            error!("No pending promise for Cache response.");
            return;
        };
        let Some(response) = response else {
            promise.reject_error(
                cx,
                Error::Operation(Some("No response from Cache backend.".to_string())),
            );
            return;
        };
        let global = self.global();
        match response {
            // <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
            CacheStorageThreadResponse::MatchAllResult(responses) => {
                // Step 5.4. For each response of responses:
                // Step 5.4.1. If response’s type is "opaque" and cross-origin resource policy
                // check with promise’s relevant settings object’s origin, promise’s relevant
                // settings object, "", and response’s internal response returns blocked, then
                // reject promise with a TypeError and abort these steps.
                // TODO: Implement the cross-origin resource policy check.

                // Step 5.5. Queue a task, on promise’s relevant settings object’s responsible
                // event loop using the DOM manipulation task source, to perform the following steps:
                // Note: we are inside the task.

                // Step 5.5.1. Let responseList be a list.
                // Step 5.5.2. For each response of responses:
                // Step 5.5.2.1. Add a new Response object associated with response and a new
                // Headers object whose guard is "immutable" to responseList.
                let response_list: Fallible<Vec<DomRoot<Response>>> = responses
                    .into_iter()
                    .map(|response| response_from_cache(cx, &global, response))
                    .collect();

                // Step 5.5.3. Resolve promise with a frozen array created from responseList, in realm.
                match response_list {
                    Ok(response_list) => promise.resolve_native(cx, &response_list),
                    Err(error) => promise.reject_error(cx, error),
                }
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cache-match>
            CacheStorageThreadResponse::MatchResult(response) => match response {
                // Step 2.4.1. If responses is an empty array, then:
                // Step 2.4.1.1. Resolve promise with undefined.
                None => promise.resolve_native(cx, &()),
                // Step 2.4.2. Else:
                // Step 2.4.2.1. Resolve promise with the first element of responses.
                Some(response) => match response_from_cache(cx, &global, response) {
                    Ok(response) => promise.resolve_native(cx, &response),
                    Err(error) => promise.reject_error(cx, error),
                },
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cache-put>
            CacheStorageThreadResponse::PutResult(result) => match result {
                // Step 19.2.3.1. If errorData is null, resolve cacheJobPromise with undefined.
                Ok(()) => promise.resolve_native(cx, &()),
                // Step 19.2.3.2. Else, reject cacheJobPromise with a new exception with
                // errorData, in realm.
                Err(error) => promise.reject_error(cx, error.convert()),
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
            // Step 12.3.1. If errorData is null, then:
            // Step 12.3.1.1. If requestResponses is not empty, resolve cacheJobPromise with true.
            // Step 12.3.1.2. Else, resolve cacheJobPromise with false.
            CacheStorageThreadResponse::DeleteResult(deleted) => {
                promise.resolve_native(cx, &deleted)
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
            CacheStorageThreadResponse::KeysResult(requests) => {
                // Step 5.4. Queue a task, on promise’s relevant settings object’s responsible
                // event loop using the DOM manipulation task source, to perform the following steps:
                // Note: we are inside the task.

                // Step 5.4.1. Let requestList be a list.
                // Step 5.4.2. For each request of requests:
                // Step 5.4.2.1. Add a new Request object associated with request and a new
                // associated Headers object whose guard is "immutable" to requestList.
                let request_list: Vec<DomRoot<Request>> = requests
                    .into_iter()
                    .map(|request| {
                        Request::new_immutable(
                            cx,
                            &global,
                            request.url,
                            request.method,
                            request.headers,
                        )
                    })
                    .collect();

                // Step 5.4.3. Resolve promise with a frozen array created from requestList, in realm.
                promise.resolve_native(cx, &request_list);
            },
            CacheStorageThreadResponse::DeleteCacheResult(_) |
            CacheStorageThreadResponse::HasCacheResult(_) |
            CacheStorageThreadResponse::OpenCacheResult { .. } |
            CacheStorageThreadResponse::CacheNames(_) => debug_assert!(
                false,
                "Unexpected CacheStorage response in Cache handle_response."
            ),
        }
    }

    /// Reads all bytes of the bodies of the responses of `operations`, and then invokes
    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations> with "put" operations,
    /// settling `promise` with the result.
    fn put_all(
        &self,
        cx: &mut JSContext,
        operations: Vec<(CacheRequest, DomRoot<Response>)>,
        promise: RootedPromise,
    ) {
        let mut readers = Vec::new();
        let mut cache_operations = Vec::with_capacity(operations.len());
        for (index, (request, response)) in operations.into_iter().enumerate() {
            if let Some(stream) = response.body() {
                match stream.acquire_default_reader(cx) {
                    Ok(reader) => readers.push((index, reader)),
                    Err(error) => return promise.reject_error(cx, error),
                }
            }
            cache_operations.push((request, cache_response(cx, &response)));
        }

        if readers.is_empty() {
            return self.send_put(cx, cache_operations, &promise);
        }

        let cache_operations = Rc::new(RefCell::new(cache_operations));
        let remaining = Rc::new(Cell::new(readers.len()));
        let this = Trusted::new(self);
        for (index, reader) in readers {
            let cache_operations = cache_operations.clone();
            let remaining = remaining.clone();
            let this = this.clone();
            let success_promise = promise.clone();
            let failure_promise = promise.clone();
            reader.read_all_bytes(
                cx,
                Rc::new(move |cx, bytes| {
                    cache_operations.borrow_mut()[index].1.body = Some(bytes);
                    remaining.set(remaining.get() - 1);
                    if remaining.get() == 0 {
                        this.root()
                            .send_put(cx, cache_operations.take(), &success_promise);
                    }
                }),
                Rc::new(move |cx, error| failure_promise.reject(cx, error)),
            );
        }
    }

    fn send_put(
        &self,
        cx: &mut JSContext,
        operations: Vec<(CacheRequest, CacheResponse)>,
        promise: &RootedPromise,
    ) {
        let origin = self.global().origin().immutable().clone();
        self.run_in_parallel(cx, promise, |cache_name, callback| {
            CacheStorageThreadMessage::Put {
                cache_name,
                operations,
                callback,
                origin,
            }
        });
    }
}

impl Convert<CacheResponseType> for DOMResponseType {
    fn convert(self) -> CacheResponseType {
        match self {
            DOMResponseType::Basic => CacheResponseType::Basic,
            DOMResponseType::Cors => CacheResponseType::Cors,
            DOMResponseType::Default => CacheResponseType::Default,
            DOMResponseType::Error => CacheResponseType::Error,
            DOMResponseType::Opaque => CacheResponseType::Opaque,
            DOMResponseType::Opaqueredirect => CacheResponseType::OpaqueRedirect,
        }
    }
}

impl Convert<DOMResponseType> for CacheResponseType {
    fn convert(self) -> DOMResponseType {
        match self {
            CacheResponseType::Basic => DOMResponseType::Basic,
            CacheResponseType::Cors => DOMResponseType::Cors,
            CacheResponseType::Default => DOMResponseType::Default,
            CacheResponseType::Error => DOMResponseType::Error,
            CacheResponseType::Opaque => DOMResponseType::Opaque,
            CacheResponseType::OpaqueRedirect => DOMResponseType::Opaqueredirect,
        }
    }
}

impl Convert<Error> for BatchCacheOperationsError {
    fn convert(self) -> Error {
        match self {
            BatchCacheOperationsError::Type => {
                Error::Type(c"Invalid cache batch operation".to_owned())
            },
            BatchCacheOperationsError::InvalidState => Error::InvalidState(Some(
                "Cache batch operations would add duplicate entries".to_owned(),
            )),
        }
    }
}

impl Convert<QueryOptions> for &CacheQueryOptions {
    fn convert(self) -> QueryOptions {
        QueryOptions {
            ignore_search: self.ignoreSearch,
            ignore_method: self.ignoreMethod,
            ignore_vary: self.ignoreVary,
        }
    }
}

/// The request of `request`, as stored in a request response list.
fn cache_request(cx: &mut JSContext, request: &Request) -> CacheRequest {
    let inner_request = request.request();
    CacheRequest {
        url: inner_request.url(),
        method: inner_request.method.clone(),
        headers: request.Headers(cx).get_headers_list(),
    }
}

/// A copy of the response of `response`, without its body.
fn cache_response(cx: &mut JSContext, response: &Response) -> CacheResponse {
    CacheResponse {
        response_type: response.Type().convert(),
        url: response.url(),
        status: response.status(),
        headers: response.Headers(cx).get_headers_list(),
        body: None,
    }
}

/// A new Response object associated with `response` and a new Headers object whose guard is
/// "immutable".
pub(crate) fn response_from_cache(
    cx: &mut JSContext,
    global: &GlobalScope,
    response: CacheResponse,
) -> Fallible<DomRoot<Response>> {
    let response_object = Response::new(cx, global);
    response_object.set_type(cx, response.response_type.convert());
    response_object.set_status(&response.status);
    if let Some(url) = response.url {
        response_object.set_final_url(url);
    }
    let headers = response_object.Headers(cx);
    headers.set_headers(response.headers);
    headers.set_guard(Guard::Immutable);
    if let Some(body) = response.body {
        let stream = ReadableStream::new_from_bytes_with_byte_reading_support(cx, global, body)?;
        response_object.set_body(&stream);
    }
    Ok(response_object)
}

/// The associated request of the result of invoking the initial value of Request as
/// constructor with `request` as its argument.
fn construct_request(
    cx: &mut JSContext,
    global: &GlobalScope,
    request: RequestInfo,
) -> Fallible<DomRoot<Request>> {
    Request::Constructor(cx, global, None, request, &RequestInit::empty())
}

/// Step 2 of <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>,
/// <https://w3c.github.io/ServiceWorker/#dom-cache-delete> and
/// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>.
/// Returns `None` if r’s method is not `GET` and options.ignoreMethod is false.
pub(crate) fn query_request(
    cx: &mut JSContext,
    global: &GlobalScope,
    request: RequestInfo,
    options: QueryOptions,
) -> Fallible<Option<CacheRequest>> {
    match request {
        // Step 2.1. If request is a Request object, then:
        RequestInfo::Request(request) => {
            // Step 2.1.1. Set r to request’s request.
            let r = cache_request(cx, &request);

            // Step 2.1.2. If r’s method is not `GET` and options.ignoreMethod is false,
            // return a promise resolved with an empty array.
            if r.method != Method::GET && !options.ignore_method {
                return Ok(None);
            }
            Ok(Some(r))
        },
        // Step 2.2. Else if request is a string, then:
        // Step 2.2.1. Set r to the associated request of the result of invoking the initial
        // value of Request as constructor with request as its argument. If this throws an
        // exception, return a promise rejected with that exception.
        request @ RequestInfo::USVString(_) => {
            let request = construct_request(cx, global, request)?;
            Ok(Some(cache_request(cx, &request)))
        },
    }
}

fn is_http_scheme(request: &CacheRequest) -> bool {
    matches!(request.url.scheme(), "http" | "https")
}

/// The processResponse steps of <https://w3c.github.io/ServiceWorker/#dom-cache-addall>.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct AddAllProcessResponse {
    response_promise: TracedPromise,
}

impl Callback for AddAllProcessResponse {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let Ok(response) = root_from_handlevalue::<Response>(cx, value) else {
            return self.response_promise.reject_error(
                cx,
                Error::Type(c"Fetch did not return a Response".to_owned()),
            );
        };

        // Step 5.6.1. If response’s type is "error", or response’s status is not an ok status
        // or is 206, reject responsePromise with a TypeError.
        if response.Type() == DOMResponseType::Error || !response.Ok() || response.Status() == 206 {
            return self
                .response_promise
                .reject_error(cx, Error::Type(c"Response is not cacheable".to_owned()));
        }

        // Step 5.6.2. Else if response’s header list contains a header named `Vary`, then:
        // Step 5.6.2.1. Let fieldValues be the list containing the elements corresponding to
        // the field-values of the Vary header.
        // Step 5.6.2.2. For each fieldValue of fieldValues:
        // Step 5.6.2.2.1. If fieldValue matches "*", then:
        if vary_field_values(&response.Headers(cx).get_headers_list()).any(|value| value == "*") {
            // Step 5.6.2.2.1.1. Reject responsePromise with a TypeError.
            // Step 5.6.2.2.1.2. For each fetchController of fetchControllers, abort fetchController.
            // TODO: Abort the other fetches.
            // Step 5.6.2.2.1.3. Abort these steps.
            return self
                .response_promise
                .reject_error(cx, Error::Type(c"Response has a Vary: * header".to_owned()));
        }

        // Step 5.6. To processResponseEndOfBody for response:
        // Step 5.6.2. Resolve responsePromise with response.
        // Note: the body is read, and the aborted flag checked, by `put_all`.
        self.response_promise.resolve_native(cx, &response);
    }
}

/// Rejects responsePromise of <https://w3c.github.io/ServiceWorker/#dom-cache-addall> if the
/// fetch fails.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct AddAllFetchFailed {
    response_promise: TracedPromise,
}

impl Callback for AddAllFetchFailed {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        self.response_promise.reject(cx, value);
    }
}

impl CacheMethods<crate::DomTypeHolder> for Cache {
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    fn Match(
        &self,
        cx: &mut JSContext,
        request: RequestInfo,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();

        // Step 1. Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 2. Run these substeps in parallel:
        // Step 2.1. Let p be the result of running the algorithm specified in
        // matchAll(request, options) method with request and options.
        // Step 2.2. Wait until p settles.
        // Note: the steps of matchAll are run here, and its parallel steps in the backend.
        let options = options.convert();
        let request = match query_request(cx, &global, request, options) {
            Ok(Some(request)) => request,
            // Step 2.4.1. If responses is an empty array, then:
            // Step 2.4.1.1. Resolve promise with undefined.
            Ok(None) => {
                promise.resolve_native(cx, &());
                return promise;
            },
            // Step 2.3. If p rejects with an exception, then:
            // Step 2.3.1. Reject promise with that exception.
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        let origin = global.origin().immutable().clone();
        self.run_in_parallel(cx, &promise, |cache_name, callback| {
            CacheStorageThreadMessage::Match {
                cache_name: Some(cache_name),
                request,
                options,
                callback,
                origin,
            }
        });

        // Step 3. Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    fn MatchAll(
        &self,
        cx: &mut JSContext,
        request: Option<RequestInfo>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 3. Let realm be this’s relevant realm.
        let global = self.global();

        // Step 4. Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 1. Let r be null.
        // Step 2. If the optional argument request is not omitted, then:
        let options = options.convert();
        let r = match request.map(|request| query_request(cx, &global, request, options)) {
            None => None,
            Some(Ok(Some(r))) => Some(r),
            Some(Ok(None)) => {
                promise.resolve_native(cx, &Vec::<DomRoot<Response>>::new());
                return promise;
            },
            Some(Err(error)) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 5. Run these substeps in parallel:
        let origin = global.origin().immutable().clone();
        self.run_in_parallel(cx, &promise, |cache_name, callback| {
            CacheStorageThreadMessage::MatchAll {
                cache_name,
                request: r,
                options,
                callback,
                origin,
            }
        });

        // Step 6. Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-add>
    fn Add(&self, cx: &mut CurrentRealm, request: RequestInfo) -> RootedPromise {
        // Step 1. Let requests be an array containing only request.
        // Step 2. Let responseArrayPromise be the result of running the algorithm specified in
        // addAll(requests) passing requests as the argument.
        // Step 3. Return the result of reacting to responseArrayPromise with a fulfillment
        // handler that returns undefined.
        // Note: the promise returned by addAll is already resolved with undefined.
        self.AddAll(cx, vec![request])
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-addall>
    fn AddAll(&self, cx: &mut CurrentRealm, requests: Vec<RequestInfo>) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new_in_realm(cx);

        // Step 1. Let responsePromises be an empty list.
        // Step 2. Let requestList be an empty list.
        // Step 3. For each request whose type is Request in requests:
        // Step 3.1. Let r be request’s request.
        // Step 3.2. If r’s url’s scheme is not one of "http" and "https", or r’s method is not
        // `GET`, return a promise rejected with a TypeError.
        // Step 4. Let fetchControllers be a list of fetch controllers.
        // Step 5. For each request in requests:
        // Step 5.1. Let r be the associated request of the result of invoking the initial value
        // of Request as constructor with request as its argument. If this throws an exception,
        // return a promise rejected with that exception.
        // Step 5.2. If r’s url’s scheme is not one of "http" and "https", then:
        // Step 5.2.1. For each fetchController of fetchControllers, abort fetchController.
        // Step 5.2.2. Return a promise rejected with a TypeError.
        // Step 5.4. Add r to requestList.
        // Note: all requests are checked before fetching any of them, so there is nothing to
        // abort.
        let mut request_objects = Vec::with_capacity(requests.len());
        for request in requests {
            if let RequestInfo::Request(request) = &request {
                let r = cache_request(cx, request);
                if !is_http_scheme(&r) || r.method != Method::GET {
                    promise.reject_error(cx, Error::Type(c"Request is not cacheable".to_owned()));
                    return promise;
                }
            }
            let request = match construct_request(cx, &global, request) {
                Ok(request) => request,
                Err(error) => {
                    promise.reject_error(cx, error);
                    return promise;
                },
            };
            if !is_http_scheme(&cache_request(cx, &request)) {
                promise.reject_error(cx, Error::Type(c"Request is not cacheable".to_owned()));
                return promise;
            }
            request_objects.push(request);
        }

        let mut request_list = Vec::with_capacity(request_objects.len());
        let mut response_promises = Vec::with_capacity(request_objects.len());
        for request in request_objects {
            request_list.push(cache_request(cx, &request));

            // Step 5.5. Let responsePromise be a new promise.
            let response_promise = Promise::new_in_realm(cx);

            // Step 5.6. Run the following substeps in parallel:
            // Append the result of fetching r.
            let fetch_promise = fetch::Fetch(
                &global,
                RequestInfo::Request(request),
                &RequestInit::empty(),
                cx,
            );
            let handler = PromiseNativeHandler::new(
                cx,
                &global,
                Some(Box::new(AddAllProcessResponse {
                    response_promise: response_promise.to_traced(),
                })),
                Some(Box::new(AddAllFetchFailed {
                    response_promise: response_promise.to_traced(),
                })),
            );
            fetch_promise.append_native_handler(cx, &handler);

            // Step 5.7. Add responsePromise to responsePromises.
            response_promises.push(response_promise);
        }

        // Step 6. Let p be the result of getting a promise to wait for all of responsePromises.
        // Step 7. Return the result of reacting to p with a fulfillment handler that, when
        // called with argument responses, performs the following substeps:
        let this = Trusted::new(self);
        let success_promise = promise.clone();
        let failure_promise = promise.clone();
        wait_for_all(
            cx,
            &global,
            response_promises,
            Rc::new(move |cx, responses| {
                // Step 7.1. Let operations be an empty list.
                // Step 7.2. Let index be zero.
                // Step 7.3. For each response in responses:
                // Step 7.3.1. Let operation be a cache batch operation.
                // Step 7.3.2. Set operation’s type to "put".
                // Step 7.3.3. Set operation’s request to requestList[index].
                // Step 7.3.4. Set operation’s response to response.
                // Step 7.3.5. Append operation to operations.
                // Step 7.3.6. Increment index by one.
                let responses: Result<Vec<DomRoot<Response>>, ()> = responses
                    .into_iter()
                    .map(|response| root_from_handlevalue::<Response>(cx, response))
                    .collect();
                let Ok(responses) = responses else {
                    return success_promise
                        .reject_error(cx, Error::Type(c"Expected a Response".to_owned()));
                };
                let operations = request_list.clone().into_iter().zip(responses).collect();

                // Step 7.4. Let realm be this’s relevant realm.
                // Step 7.5. Let cacheJobPromise be a new promise.
                // Step 7.6. Run the following substeps in parallel:
                // Step 7.6.1. Let errorData be null.
                // Step 7.6.2. Invoke Batch Cache Operations with operations. If this throws an
                // exception, set errorData to the exception.
                // Step 7.7. Return cacheJobPromise.
                this.root().put_all(cx, operations, success_promise.clone());
            }),
            Rc::new(move |cx, reason| failure_promise.reject(cx, reason)),
        );

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-put>
    fn Put(&self, cx: &mut JSContext, request: RequestInfo, response: &Response) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1. Let innerRequest be null.
        // Step 2. If request is a Request object, then set innerRequest to request’s request.
        // Step 3. Else:
        // Step 3.1. Let requestObj be the result of invoking Request’s constructor with request
        // as its argument. If this throws an exception, return a promise rejected with exception.
        // Step 3.2. Set innerRequest to requestObj’s request.
        let inner_request = match request {
            RequestInfo::Request(request) => cache_request(cx, &request),
            request @ RequestInfo::USVString(_) => match construct_request(cx, &global, request) {
                Ok(request) => cache_request(cx, &request),
                Err(error) => {
                    promise.reject_error(cx, error);
                    return promise;
                },
            },
        };

        // Step 4. If innerRequest’s url’s scheme is not one of "http" and "https", or
        // innerRequest’s method is not `GET`, return a promise rejected with a TypeError.
        if !is_http_scheme(&inner_request) || inner_request.method != Method::GET {
            promise.reject_error(cx, Error::Type(c"Request is not cacheable".to_owned()));
            return promise;
        }

        // Step 5. Let innerResponse be response’s response.
        // Step 6. If innerResponse’s status is 206, return a promise rejected with a TypeError.
        if response.Status() == 206 {
            promise.reject_error(cx, Error::Type(c"Response status is 206".to_owned()));
            return promise;
        }

        // Step 7. If innerResponse’s header list contains a header named `Vary`, then:
        // Step 7.1. Let fieldValues be the list containing the items corresponding to the Vary
        // header’s field-values.
        // Step 7.2. For each fieldValue in fieldValues:
        // Step 7.2.1. If fieldValue matches "*", return a promise rejected with a TypeError.
        if vary_field_values(&response.Headers(cx).get_headers_list()).any(|value| value == "*") {
            promise.reject_error(cx, Error::Type(c"Response has a Vary: * header".to_owned()));
            return promise;
        }

        // Step 8. If innerResponse’s body is disturbed or locked, return a promise rejected
        // with a TypeError.
        if response.is_disturbed() || response.is_locked() {
            promise.reject_error(cx, Error::Type(c"Response body is unusable".to_owned()));
            return promise;
        }

        // Step 9. Let clonedResponse be a clone of innerResponse.
        // Step 10. Let bodyReadPromise be a promise resolved with undefined.
        // Step 11. If innerResponse’s body is non-null, run these substeps:
        // Step 11.1. Let stream be innerResponse’s body’s stream.
        // Step 11.2. Let reader be the result of getting a reader for stream.
        // Step 11.3. Set bodyReadPromise to the result of reading all bytes from reader.
        // Step 12. Let operations be an empty list.
        // Step 13. Let operation be a cache batch operation.
        // Step 14. Set operation’s type to "put".
        // Step 15. Set operation’s request to innerRequest.
        // Step 16. Set operation’s response to clonedResponse.
        // Step 17. Append operation to operations.
        // Step 18. Let realm be this’s relevant realm.
        // Step 19. Return the result of the fulfillment of bodyReadPromise:
        // Step 19.1. Let cacheJobPromise be a new promise.
        // Step 19.2. Return cacheJobPromise and run these steps in parallel:
        // Step 19.2.1. Let errorData be null.
        // Step 19.2.2. Invoke Batch Cache Operations with operations. If this throws an
        // exception, set errorData to the exception.
        self.put_all(
            cx,
            vec![(inner_request, DomRoot::from_ref(response))],
            promise.clone(),
        );
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    fn Delete(
        &self,
        cx: &mut JSContext,
        request: RequestInfo,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 10. Let realm be this’s relevant realm.
        let global = self.global();

        // Step 11. Let cacheJobPromise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 1. Let r be null.
        // Step 2. If request is a Request object, then:
        // Step 2.1. Set r to request’s request.
        // Step 2.2. If r’s method is not `GET` and options.ignoreMethod is false, return a
        // promise resolved with false.
        // Step 3. Else if request is a string, then:
        // Step 3.1. Set r to the associated request of the result of invoking the initial value
        // of Request as constructor with request as its argument. If this throws an exception,
        // return a promise rejected with that exception.
        let options = options.convert();
        let r = match query_request(cx, &global, request, options) {
            Ok(Some(r)) => r,
            Ok(None) => {
                promise.resolve_native(cx, &false);
                return promise;
            },
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 4. Let operations be an empty list.
        // Step 5. Let operation be a cache batch operation.
        // Step 6. Set operation’s type to "delete".
        // Step 7. Set operation’s request to r.
        // Step 8. Set operation’s options to options.
        // Step 9. Append operation to operations.
        // Step 12. Run the following substeps in parallel:
        let origin = global.origin().immutable().clone();
        self.run_in_parallel(cx, &promise, |cache_name, callback| {
            CacheStorageThreadMessage::Delete {
                cache_name,
                request: r,
                options,
                callback,
                origin,
            }
        });

        // Step 13. Return cacheJobPromise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    fn Keys(
        &self,
        cx: &mut JSContext,
        request: Option<RequestInfo>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 3. Let realm be this’s relevant realm.
        let global = self.global();

        // Step 4. Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 1. Let r be null.
        // Step 2. If the optional argument request is not omitted, then:
        let options = options.convert();
        let r = match request.map(|request| query_request(cx, &global, request, options)) {
            None => None,
            Some(Ok(Some(r))) => Some(r),
            Some(Ok(None)) => {
                promise.resolve_native(cx, &Vec::<DomRoot<Request>>::new());
                return promise;
            },
            Some(Err(error)) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 5. Run these substeps in parallel:
        let origin = global.origin().immutable().clone();
        self.run_in_parallel(cx, &promise, |cache_name, callback| {
            CacheStorageThreadMessage::Keys {
                cache_name,
                request: r,
                options,
                callback,
                origin,
            }
        });

        // Step 6. Return promise.
        promise
    }
}

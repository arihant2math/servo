/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;

use dom_struct::dom_struct;
use http::Method;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSend};
use storage_traits::cache_storage::{
    CacheRequest, CacheStorageThreadMessage, CacheStorageThreadResponse, QueryOptions,
};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::{
    RequestInfo, RequestInit, RequestMethods,
};
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::CacheQueryOptions;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::fetch::request::Request;
use crate::dom::globalscope::GlobalScope;
use crate::dom::{Promise, RootedPromise, TracedPromise};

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

/// The associated request of the result of invoking the initial value of Request as
/// constructor with `request` as its argument.
fn construct_request(
    cx: &mut JSContext,
    global: &GlobalScope,
    request: RequestInfo,
) -> Fallible<DomRoot<Request>> {
    Request::Constructor(cx, global, None, request, &RequestInit::empty())
}

/// Step 2 of <https://w3c.github.io/ServiceWorker/#dom-cache-keys>.
/// Returns `None` if r’s method is not `GET` and options.ignoreMethod is false.
fn query_request(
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

impl CacheMethods<crate::DomTypeHolder> for Cache {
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

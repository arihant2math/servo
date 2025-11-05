/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! <https://w3c.github.io/media-source/>

use servo_media::player::mse::{MseCallback, MseError};
use stylo_atoms::Atom;

use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::eventtarget::EventTarget;

pub(crate) mod mediasource;
pub(crate) mod sourcebuffer;
pub(crate) mod sourcebufferlist;

fn dom_error(error: MseError) -> Error {
    match error {
        MseError::InvalidState => {
            Error::InvalidState(Some("Media source is in an invalid state".to_owned()))
        },
        MseError::Type => Error::Type(c"Invalid Media Source Extensions argument".to_owned()),
        MseError::NotSupported => {
            Error::NotSupported(Some("Media type is not supported".to_owned()))
        },
        MseError::NotFound => Error::NotFound(Some("Source buffer not found".to_owned())),
        MseError::QuotaExceeded => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
    }
}

/// Returns a backend callback that queues a task to fire an event named `name` at `target`.
fn queue_event_callback(target: &EventTarget, name: &'static str) -> MseCallback {
    let task_source = target
        .global()
        .task_manager()
        .media_element_task_source()
        .to_sendable();
    let target = Trusted::new(target);
    Box::new(move || {
        let target = target.clone();
        task_source.queue(task!(fire_mse_event: move |cx| {
            target.root().fire_event(cx, Atom::from(name));
        }));
    })
}

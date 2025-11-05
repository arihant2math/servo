/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::ServoMedia;
use servo_media::player::mse;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mse::sourcebuffer::SourceBuffer;
use crate::dom::mse::sourcebufferlist::SourceBufferList;
use crate::dom::mse::{dom_error, queue_event_callback};
use crate::dom::window::Window;

/// <https://w3c.github.io/media-source/#mediasource>
#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    #[no_trace]
    backend: Box<dyn mse::MediaSource>,
    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    source_buffers: Dom<SourceBufferList>,
    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    active_source_buffers: Dom<SourceBufferList>,
}

impl MediaSource {
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        backend: Box<dyn mse::MediaSource>,
    ) -> DomRoot<MediaSource> {
        let source_buffers = SourceBufferList::new(cx, window);
        let active_source_buffers = SourceBufferList::new(cx, window);
        let source = reflect_dom_object_with_proto(
            cx,
            Box::new(MediaSource {
                eventtarget: EventTarget::new_inherited(),
                backend,
                source_buffers: Dom::from_ref(&source_buffers),
                active_source_buffers: Dom::from_ref(&active_source_buffers),
            }),
            window,
            proto,
        );

        let target = source.upcast();
        let backend = &source.backend;
        backend.on_source_open(queue_event_callback(target, "sourceopen"));
        backend.on_source_ended(queue_event_callback(target, "sourceended"));
        backend.on_source_close(queue_event_callback(target, "sourceclose"));

        source
    }

    pub(crate) fn backend(&self) -> &dyn mse::MediaSource {
        &*self.backend
    }

    fn check_not_updating(&self) -> ErrorResult {
        if self.source_buffers.is_any_updating() {
            return Err(Error::InvalidState(Some(
                "A source buffer is updating".to_owned(),
            )));
        }
        Ok(())
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<MediaSource>> {
        let backend = ServoMedia::get()
            .create_media_source()
            .ok_or(Error::NotSupported(Some(
                "Media Source Extensions are not supported by the media backend".to_owned(),
            )))?;
        Ok(MediaSource::new_with_proto(cx, window, proto, backend))
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&self.source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&self.active_source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        match self.backend.ready_state() {
            mse::ReadyState::Closed => ReadyState::Closed,
            mse::ReadyState::Open => ReadyState::Open,
            mse::ReadyState::Ended => ReadyState::Ended,
        }
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        self.backend.duration()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, duration: f64) -> ErrorResult {
        // Step 1. If the value being set is negative or NaN then throw a TypeError exception
        // and abort these steps.
        if duration.is_nan() || duration < 0. {
            return Err(Error::Type(c"Duration is negative or NaN".to_owned()));
        }
        // Step 3. If the updating attribute equals true on any SourceBuffer in sourceBuffers,
        // then throw an InvalidStateError exception and abort these steps.
        self.check_not_updating()?;
        self.backend.set_duration(duration).map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-canconstructindedicatedworker>
    fn CanConstructInDedicatedWorker(_window: &Window) -> bool {
        false
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        // Step 1. If type is an empty string then throw a TypeError exception and abort these
        // steps.
        if type_.is_empty() {
            return Err(Error::Type(c"Type is empty".to_owned()));
        }
        // Step 2. If type contains a MIME type that is not supported or contains a MIME type
        // that is not supported with the types specified for the other SourceBuffer objects in
        // sourceBuffers, then throw a NotSupportedError exception and abort these steps.
        if !ServoMedia::get().is_media_source_type_supported(&type_.str()) {
            return Err(Error::NotSupported(Some(
                "Media type is not supported".to_owned(),
            )));
        }
        let backend = self
            .backend
            .add_source_buffer(&type_.str())
            .map_err(dom_error)?;
        let buffer = SourceBuffer::new(cx, self.global().as_window(), self, backend);
        self.source_buffers.push(&buffer);
        Ok(buffer)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, buffer: &SourceBuffer) -> ErrorResult {
        // Step 1. If sourceBuffer specifies an object that is not in sourceBuffers then throw a
        // NotFoundError exception and abort these steps.
        if !self.source_buffers.contains(buffer) {
            return Err(Error::NotFound(Some(
                "Source buffer is not in sourceBuffers".to_owned(),
            )));
        }
        self.backend
            .remove_source_buffer(buffer.backend())
            .map_err(dom_error)?;
        buffer.detach();
        self.active_source_buffers.remove(buffer);
        self.source_buffers.remove(buffer);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(&self, error: Option<EndOfStreamError>) -> ErrorResult {
        // Step 2. If the updating attribute equals true on any SourceBuffer in sourceBuffers,
        // then throw an InvalidStateError exception and abort these steps.
        self.check_not_updating()?;
        let error = error.map(|error| match error {
            EndOfStreamError::Network => mse::EndOfStreamError::Network,
            EndOfStreamError::Decode => mse::EndOfStreamError::Decode,
        });
        self.backend.end_of_stream(error).map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-setliveseekablerange>
    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> ErrorResult {
        let (start, end) = (*start, *end);
        // Step 2. If start is negative or greater than end, then throw a TypeError exception and
        // abort these steps.
        if start < 0. || start > end {
            return Err(Error::Type(c"Invalid live seekable range".to_owned()));
        }
        self.backend
            .set_live_seekable_range(start, end)
            .map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-clearliveseekablerange>
    fn ClearLiveSeekableRange(&self) -> ErrorResult {
        self.backend.clear_live_seekable_range().map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_window: &Window, type_: DOMString) -> bool {
        // Step 1. If type is an empty string, then return false.
        !type_.is_empty() && ServoMedia::get().is_media_source_type_supported(&type_.str())
    }

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceopen
    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceended
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceclose
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}

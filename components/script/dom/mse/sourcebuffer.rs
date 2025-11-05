/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;
use servo_media::player::mse;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::get_buffer_source_copy;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{MediaSourceMethods, ReadyState};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mse::dom_error;
use crate::dom::mse::mediasource::MediaSource;
use crate::dom::window::Window;

#[derive(Clone, Copy, JSTraceable, MallocSizeOf, PartialEq)]
enum Update {
    /// <https://w3c.github.io/media-source/#dfn-buffer-append>
    Append,
    /// <https://w3c.github.io/media-source/#dfn-range-removal>
    RangeRemoval,
}

/// <https://w3c.github.io/media-source/#sourcebuffer>
#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    #[no_trace]
    backend: Box<dyn mse::SourceBuffer>,
    /// The parent media source, until this buffer is removed from its `sourceBuffers`.
    parent: MutNullableDom<MediaSource>,
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    updating: Cell<Option<Update>>,
}

impl SourceBuffer {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        parent: &MediaSource,
        backend: Box<dyn mse::SourceBuffer>,
    ) -> DomRoot<SourceBuffer> {
        let buffer = reflect_dom_object(
            cx,
            Box::new(SourceBuffer {
                eventtarget: EventTarget::new_inherited(),
                backend,
                parent: MutNullableDom::new(Some(parent)),
                updating: Cell::new(None),
            }),
            window,
        );

        let task_source = window
            .as_global_scope()
            .task_manager()
            .media_element_task_source()
            .to_sendable();
        let this = Trusted::new(&*buffer);
        buffer.backend.on_append_end(Box::new(move |succeeded| {
            let this = this.clone();
            task_source.queue(task!(source_buffer_append_end: move |cx| {
                this.root().finish_update(cx, Update::Append, succeeded);
            }));
        }));

        buffer
    }

    pub(crate) fn backend(&self) -> &dyn mse::SourceBuffer {
        &*self.backend
    }

    /// Called when this buffer is removed from the `sourceBuffers` of its parent.
    ///
    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    pub(crate) fn detach(&self) {
        // Step 3. If the sourceBuffer.updating attribute equals true, then run the following steps:
        if self.updating.take().is_some() {
            // Step 3.3. Queue a task to fire an event named abort at sourceBuffer.
            self.queue_event("abort");
            // Step 3.4. Queue a task to fire an event named updateend at sourceBuffer.
            self.queue_event("updateend");
        }
        self.parent.set(None);
    }

    /// Returns the parent media source, throwing an InvalidStateError if this buffer has been
    /// removed from it or is updating, as required before modifying its state.
    fn parent_if_modifiable(&self) -> Fallible<DomRoot<MediaSource>> {
        let parent = self.parent.get().ok_or(Error::InvalidState(Some(
            "Source buffer has been removed from its media source".to_owned(),
        )))?;
        if self.updating.get().is_some() {
            return Err(Error::InvalidState(Some(
                "Source buffer is updating".to_owned(),
            )));
        }
        Ok(parent)
    }

    fn start_update(&self, update: Update) {
        self.updating.set(Some(update));
        self.queue_event("updatestart");
    }

    fn finish_update(&self, cx: &mut JSContext, update: Update, succeeded: bool) {
        // The update may have been aborted in the meantime.
        if self.updating.get() != Some(update) {
            return;
        }
        self.updating.set(None);
        let target = self.upcast::<EventTarget>();
        target.fire_event(cx, Atom::from(if succeeded { "update" } else { "error" }));
        target.fire_event(cx, Atom::from("updateend"));
    }

    fn queue_event(&self, name: &'static str) {
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue_simple_event(self.upcast(), Atom::from(name));
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        match self.backend.append_mode() {
            mse::AppendMode::Segments => AppendMode::Segments,
            mse::AppendMode::Sequence => AppendMode::Sequence,
        }
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn SetMode(&self, mode: AppendMode) -> ErrorResult {
        self.parent_if_modifiable()?;
        let mode = match mode {
            AppendMode::Segments => mse::AppendMode::Segments,
            AppendMode::Sequence => mse::AppendMode::Sequence,
        };
        self.backend.set_append_mode(mode).map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get().is_some()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.backend.timestamp_offset())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, offset: Finite<f64>) -> ErrorResult {
        self.parent_if_modifiable()?;
        self.backend
            .set_timestamp_offset(*offset)
            .map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.backend.append_window_start())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, start: Finite<f64>) -> ErrorResult {
        self.parent_if_modifiable()?;
        // Step 3. If the new value is less than 0 or greater than or equal to appendWindowEnd
        // then throw a TypeError exception and abort these steps.
        if *start < 0. || *start >= self.backend.append_window_end() {
            return Err(Error::Type(c"Invalid append window start".to_owned()));
        }
        self.backend
            .set_append_window_start(*start)
            .map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.backend.append_window_end()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, end: f64) -> ErrorResult {
        self.parent_if_modifiable()?;
        // Step 3. If the new value equals NaN, then throw a TypeError and abort these steps.
        // Step 4. If the new value is less than or equal to appendWindowStart then throw a
        // TypeError exception and abort these steps.
        if end.is_nan() || end <= self.backend.append_window_start() {
            return Err(Error::Type(c"Invalid append window end".to_owned()));
        }
        self.backend.set_append_window_end(end).map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        // Step 2. Run the prepare append algorithm.
        self.parent_if_modifiable()?;
        // Step 3. Add data to the end of the [[input buffer]].
        self.backend
            .append_buffer(get_buffer_source_copy((&data).into()))
            .map_err(dom_error)?;
        // Step 4. Set the updating attribute to true.
        // Step 5. Queue a task to fire an event named updatestart at this SourceBuffer object.
        // Step 6. Asynchronously run the buffer append algorithm.
        self.start_update(Update::Append);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the parent
        // media source then throw an InvalidStateError exception and abort these steps.
        // Step 2. If the readyState attribute of the parent media source is not in the "open"
        // state then throw an InvalidStateError exception and abort these steps.
        if self
            .parent
            .get()
            .is_none_or(|parent| parent.ReadyState() != ReadyState::Open)
        {
            return Err(Error::InvalidState(Some(
                "Media source is not open".to_owned(),
            )));
        }
        // Step 3. If the range removal algorithm is running, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() == Some(Update::RangeRemoval) {
            return Err(Error::InvalidState(Some(
                "Source buffer is removing a range".to_owned(),
            )));
        }
        // Step 4. If the sourceBuffer.updating attribute equals true, then run the following
        // steps:
        if self.updating.take().is_some() {
            self.queue_event("abort");
            self.queue_event("updateend");
        }
        // Step 5. Run the reset parser state algorithm.
        self.backend.abort().map_err(dom_error)?;
        // Step 6. Set appendWindowStart to the presentation start time.
        // Step 7. Set appendWindowEnd to positive Infinity.
        self.backend
            .set_append_window_start(0.)
            .map_err(dom_error)?;
        self.backend
            .set_append_window_end(f64::INFINITY)
            .map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, type_: DOMString) -> ErrorResult {
        // Step 1. If type is an empty string then throw a TypeError exception and abort these
        // steps.
        if type_.is_empty() {
            return Err(Error::Type(c"Type is empty".to_owned()));
        }
        self.parent_if_modifiable()?;
        self.backend.change_type(&type_.str()).map_err(dom_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        let parent = self.parent_if_modifiable()?;
        // Step 3. If duration equals NaN, then throw a TypeError exception and abort these steps.
        // Step 4. If start is negative or greater than duration, then throw a TypeError exception
        // and abort these steps.
        // Step 5. If end is less than or equal to start or end equals NaN, then throw a TypeError
        // exception and abort these steps.
        let duration = parent.Duration();
        if duration.is_nan() || *start < 0. || *start > duration || end.is_nan() || end <= *start {
            return Err(Error::Type(c"Invalid removal range".to_owned()));
        }
        // Step 7. Run the range removal algorithm with start and end as the start and end of the
        // removal range.
        self.backend.remove(*start, end).map_err(dom_error)?;
        self.start_update(Update::RangeRemoval);
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(source_buffer_range_removal_end: move |cx| {
                this.root().finish_update(cx, Update::RangeRemoval, true);
            }));
        Ok(())
    }

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdatestart
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdate
    event_handler!(update, GetOnupdate, SetOnupdate);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdateend
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onerror
    event_handler!(error, GetOnerror, SetOnerror);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onabort
    event_handler!(abort, GetOnabort, SetOnabort);
}

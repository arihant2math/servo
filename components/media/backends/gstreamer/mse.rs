/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::any::Any;
use std::sync::{Arc, Mutex};

use gstreamer::ClockTime;
use gstreamer_mse::{
    MediaSourceEOSError, MediaSourceError, MediaSourceReadyState, SourceBufferAppendMode,
};
use malloc_size_of_derive::MallocSizeOf;
use servo_media_player::mse::{
    AppendEndCallback, AppendMode, EndOfStreamError, MediaSource, MseCallback, MseError,
    ReadyState, SourceBuffer,
};

fn to_mse_error(error: glib::Error) -> MseError {
    match error.kind::<MediaSourceError>() {
        Some(MediaSourceError::Type) => MseError::Type,
        Some(MediaSourceError::NotSupported) => MseError::NotSupported,
        Some(MediaSourceError::NotFound) => MseError::NotFound,
        Some(MediaSourceError::QuotaExceeded) => MseError::QuotaExceeded,
        _ => MseError::InvalidState,
    }
}

/// Convert a time in seconds to a `ClockTime`, where an infinite time maps to `None`.
fn to_clock_time(seconds: f64) -> Result<Option<ClockTime>, MseError> {
    if seconds == f64::INFINITY {
        return Ok(None);
    }
    ClockTime::try_from_seconds_f64(seconds)
        .map(Some)
        .map_err(|_| MseError::Type)
}

fn to_seconds(time: Option<ClockTime>, none: f64) -> f64 {
    time.map_or(none, ClockTime::seconds_f64)
}

#[derive(MallocSizeOf)]
pub struct GStreamerMediaSource(
    #[ignore_malloc_size_of = "External Type"] gstreamer_mse::MediaSource,
);

impl GStreamerMediaSource {
    pub fn new() -> Self {
        Self(gstreamer_mse::MediaSource::new())
    }

    pub fn is_type_supported(mime: &str) -> bool {
        gstreamer_mse::MediaSource::is_type_supported(mime)
    }

    pub(crate) fn attach(&self, src: &gstreamer_mse::MseSrc) {
        self.0.attach(src);
    }
}

impl MediaSource for GStreamerMediaSource {
    fn add_source_buffer(&self, mime: &str) -> Result<Box<dyn SourceBuffer>, MseError> {
        let buffer = self.0.add_source_buffer(mime).map_err(to_mse_error)?;
        Ok(Box::new(GStreamerSourceBuffer(buffer)))
    }

    fn remove_source_buffer(&self, buffer: &dyn SourceBuffer) -> Result<(), MseError> {
        let buffer = buffer
            .as_any()
            .downcast_ref::<GStreamerSourceBuffer>()
            .ok_or(MseError::NotFound)?;
        self.0.remove_source_buffer(&buffer.0).map_err(to_mse_error)
    }

    fn set_live_seekable_range(&self, start: f64, end: f64) -> Result<(), MseError> {
        self.0
            .set_live_seekable_range(to_clock_time(start)?, to_clock_time(end)?)
            .map_err(to_mse_error)
    }

    fn clear_live_seekable_range(&self) -> Result<(), MseError> {
        self.0.clear_live_seekable_range().map_err(to_mse_error)
    }

    fn duration(&self) -> f64 {
        to_seconds(self.0.duration(), f64::NAN)
    }

    fn set_duration(&self, duration: f64) -> Result<(), MseError> {
        self.0
            .set_duration(to_clock_time(duration)?)
            .map_err(to_mse_error)
    }

    fn end_of_stream(&self, error: Option<EndOfStreamError>) -> Result<(), MseError> {
        let error = match error {
            None => MediaSourceEOSError::None,
            Some(EndOfStreamError::Network) => MediaSourceEOSError::Network,
            Some(EndOfStreamError::Decode) => MediaSourceEOSError::Decode,
        };
        self.0.end_of_stream(error).map_err(to_mse_error)
    }

    fn ready_state(&self) -> ReadyState {
        match self.0.ready_state() {
            MediaSourceReadyState::Open => ReadyState::Open,
            MediaSourceReadyState::Ended => ReadyState::Ended,
            _ => ReadyState::Closed,
        }
    }

    fn on_source_open(&self, callback: MseCallback) {
        let callback = Mutex::new(callback);
        self.0
            .connect_on_source_open(move |_| callback.lock().unwrap()());
    }

    fn on_source_ended(&self, callback: MseCallback) {
        let callback = Mutex::new(callback);
        self.0
            .connect_on_source_ended(move |_| callback.lock().unwrap()());
    }

    fn on_source_close(&self, callback: MseCallback) {
        let callback = Mutex::new(callback);
        self.0
            .connect_on_source_close(move |_| callback.lock().unwrap()());
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(MallocSizeOf)]
pub struct GStreamerSourceBuffer(
    #[ignore_malloc_size_of = "External Type"] gstreamer_mse::SourceBuffer,
);

impl SourceBuffer for GStreamerSourceBuffer {
    fn append_mode(&self) -> AppendMode {
        match self.0.append_mode() {
            SourceBufferAppendMode::Sequence => AppendMode::Sequence,
            _ => AppendMode::Segments,
        }
    }

    fn set_append_mode(&self, mode: AppendMode) -> Result<(), MseError> {
        let mode = match mode {
            AppendMode::Segments => SourceBufferAppendMode::Segments,
            AppendMode::Sequence => SourceBufferAppendMode::Sequence,
        };
        self.0.set_append_mode(mode).map_err(to_mse_error)
    }

    fn timestamp_offset(&self) -> f64 {
        to_seconds(self.0.timestamp_offset(), 0.)
    }

    fn set_timestamp_offset(&self, offset: f64) -> Result<(), MseError> {
        self.0
            .set_timestamp_offset(to_clock_time(offset)?)
            .map_err(to_mse_error)
    }

    fn append_window_start(&self) -> f64 {
        to_seconds(self.0.append_window_start(), 0.)
    }

    fn set_append_window_start(&self, start: f64) -> Result<(), MseError> {
        // GstSourceBuffer rejects any start that is not after the append window end, so
        // avoid the call when nothing changes, e.g. when resetting the window on abort.
        if start == self.append_window_start() {
            return Ok(());
        }
        self.0
            .set_append_window_start(to_clock_time(start)?)
            .map_err(to_mse_error)
    }

    fn append_window_end(&self) -> f64 {
        to_seconds(self.0.append_window_end(), f64::INFINITY)
    }

    fn set_append_window_end(&self, end: f64) -> Result<(), MseError> {
        self.0
            .set_append_window_end(to_clock_time(end)?)
            .map_err(to_mse_error)
    }

    fn append_buffer(&self, data: Vec<u8>) -> Result<(), MseError> {
        self.0
            .append_buffer(gstreamer::Buffer::from_mut_slice(data))
            .map_err(to_mse_error)
    }

    fn abort(&self) -> Result<(), MseError> {
        // `gst_source_buffer_abort` sends EOS to the parser, which ends the tracks instead
        // of resetting the parser state, and there is no API to cancel a pending append.
        Ok(())
    }

    fn change_type(&self, mime: &str) -> Result<(), MseError> {
        self.0.change_content_type(mime).map_err(to_mse_error)
    }

    fn remove(&self, start: f64, end: f64) -> Result<(), MseError> {
        self.0
            .remove(to_clock_time(start)?, to_clock_time(end)?)
            .map_err(to_mse_error)
    }

    fn on_append_end(&self, callback: AppendEndCallback) {
        // The append task of GstSourceBuffer also emits `on-update` and `on-update-end` each
        // time it wakes up without pending data, so only report the end of an append once its
        // `on-update-start` has been seen. Signals are emitted in order from a single task.
        let state = Arc::new(Mutex::new((false, callback)));
        let started = state.clone();
        self.0.connect_on_update_start(move |_| {
            started.lock().unwrap().0 = true;
        });
        let errored = state.clone();
        self.0.connect_on_error(move |_| {
            let (appending, callback) = &mut *errored.lock().unwrap();
            if std::mem::take(appending) {
                callback(false);
            }
        });
        self.0.connect_on_update_end(move |_| {
            let (appending, callback) = &mut *state.lock().unwrap();
            if std::mem::take(appending) {
                callback(true);
            }
        });
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

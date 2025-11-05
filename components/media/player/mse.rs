/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Backend abstraction for Media Source Extensions.
//!
//! <https://w3c.github.io/media-source/>

use std::any::Any;

use malloc_size_of::MallocSizeOf;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AppendMode {
    Segments,
    Sequence,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EndOfStreamError {
    Network,
    Decode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReadyState {
    Closed,
    Open,
    Ended,
}

/// Errors reported by the backend, mirroring the exceptions the specification
/// asks to be thrown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MseError {
    InvalidState,
    Type,
    NotSupported,
    NotFound,
    QuotaExceeded,
}

pub type MseCallback = Box<dyn Fn() + Send>;

/// Called with whether the append succeeded, once a buffer passed to
/// [`SourceBuffer::append_buffer`] has been processed.
pub type AppendEndCallback = Box<dyn Fn(bool) + Send>;

pub trait SourceBuffer: Send + MallocSizeOf {
    fn append_mode(&self) -> AppendMode;
    fn set_append_mode(&self, mode: AppendMode) -> Result<(), MseError>;
    fn timestamp_offset(&self) -> f64;
    fn set_timestamp_offset(&self, offset: f64) -> Result<(), MseError>;
    fn append_window_start(&self) -> f64;
    fn set_append_window_start(&self, start: f64) -> Result<(), MseError>;
    fn append_window_end(&self) -> f64;
    fn set_append_window_end(&self, end: f64) -> Result<(), MseError>;
    fn append_buffer(&self, data: Vec<u8>) -> Result<(), MseError>;
    fn abort(&self) -> Result<(), MseError>;
    fn change_type(&self, mime: &str) -> Result<(), MseError>;
    fn remove(&self, start: f64, end: f64) -> Result<(), MseError>;

    fn on_append_end(&self, callback: AppendEndCallback);

    fn as_any(&self) -> &dyn Any;
}

pub trait MediaSource: Send + MallocSizeOf {
    fn add_source_buffer(&self, mime: &str) -> Result<Box<dyn SourceBuffer>, MseError>;
    fn remove_source_buffer(&self, buffer: &dyn SourceBuffer) -> Result<(), MseError>;
    fn set_live_seekable_range(&self, start: f64, end: f64) -> Result<(), MseError>;
    fn clear_live_seekable_range(&self) -> Result<(), MseError>;
    fn duration(&self) -> f64;
    fn set_duration(&self, duration: f64) -> Result<(), MseError>;
    fn end_of_stream(&self, error: Option<EndOfStreamError>) -> Result<(), MseError>;
    fn ready_state(&self) -> ReadyState;

    fn on_source_open(&self, callback: MseCallback);
    fn on_source_ended(&self, callback: MseCallback);
    fn on_source_close(&self, callback: MseCallback);

    fn as_any(&self) -> &dyn Any;
}

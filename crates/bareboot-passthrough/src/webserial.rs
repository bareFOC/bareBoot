//! Async WebSerial adapter for `wasm32` hosts.
//!
//! The synchronous framing rules live in [`crate::PassthroughFramer`]; this
//! module only bridges browser serial streams into that state machine. The
//! port is passed as a `JsValue` (a `SerialPort` obtained from
//! `navigator.serial.requestPort()`), so no `web_sys_unstable_apis` cfg is
//! required. Noise and CRC handling are identical to native transports.

use std::vec::Vec;

use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    ReadableStream, ReadableStreamDefaultReader, WritableStream, WritableStreamDefaultWriter,
};

use crate::framer::PassthroughFramer;

/// WebSerial adapter reusing the synchronous passthrough framer.
pub struct WebSerial {
    port: JsValue,
    reader: Option<ReadableStreamDefaultReader>,
    writer: Option<WritableStreamDefaultWriter>,
    framer: PassthroughFramer,
}

impl WebSerial {
    /// Wrap a browser `SerialPort` JavaScript object (any `Into<JsValue>`,
    /// including `JsValue` itself and generated `web_sys` types).
    pub fn new(port: impl Into<JsValue>) -> Self {
        Self {
            port: port.into(),
            reader: None,
            writer: None,
            framer: PassthroughFramer::new(),
        }
    }

    /// Borrow the underlying JavaScript port.
    pub const fn port(&self) -> &JsValue {
        &self.port
    }

    /// Acquire the stream reader/writer locks from `port.readable` /
    /// `port.writable`.
    pub async fn open(&mut self) -> Result<(), JsValue> {
        let readable = Reflect::get(&self.port, &JsValue::from_str("readable"))?
            .unchecked_into::<ReadableStream>();
        let writable = Reflect::get(&self.port, &JsValue::from_str("writable"))?
            .unchecked_into::<WritableStream>();
        let reader = readable.get_reader().unchecked_into::<ReadableStreamDefaultReader>();
        let writer = writable
            .get_writer()?
            .unchecked_into::<WritableStreamDefaultWriter>();
        self.reader = Some(reader);
        self.writer = Some(writer);
        self.framer.reset();
        Ok(())
    }

    /// Write raw bytes to the serial stream.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| JsValue::from_str("WebSerial writer is not open"))?;
        let chunk = JsValue::from(Uint8Array::from(bytes));
        JsFuture::from(writer.write_with_chunk(&chunk)).await?;
        Ok(())
    }

    /// Read until one complete, CRC-valid frame is available.
    ///
    /// Returns `None` when the stream closes. Noise and malformed frames are
    /// dropped by the shared framer.
    pub async fn read_frame(&mut self) -> Result<Option<Vec<u8>>, JsValue> {
        loop {
            let reader = self
                .reader
                .as_ref()
                .ok_or_else(|| JsValue::from_str("WebSerial reader is not open"))?;
            let result = JsFuture::from(reader.read()).await?;
            let done = Reflect::get(&result, &JsValue::from_str("done"))
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if done {
                return Ok(None);
            }
            let value = Reflect::get(&result, &JsValue::from_str("value"))?;
            let bytes = Uint8Array::new(&value).to_vec();
            let mut found: Option<Vec<u8>> = None;
            self.framer.push_bytes(&bytes, |frame| {
                if found.is_none() {
                    found = Some(frame.to_vec());
                }
            });
            if let Some(frame) = found {
                return Ok(Some(frame));
            }
        }
    }

    /// Write a request frame and await a reply frame. Opcode matching is the
    /// caller's responsibility (the framer validates CRC/resync).
    pub async fn exchange(&mut self, request: &[u8]) -> Result<Option<Vec<u8>>, JsValue> {
        self.write(request).await?;
        self.read_frame().await
    }

    /// Release the stream locks.
    pub fn close(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.release_lock();
        }
        if let Some(writer) = self.writer.take() {
            writer.release_lock();
        }
        self.framer.reset();
    }
}

impl Drop for WebSerial {
    fn drop(&mut self) {
        self.close();
    }
}

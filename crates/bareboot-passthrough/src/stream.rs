//! Type-erased byte streams for host transports.
//!
//! Both [`crate::serial::SerialStream`] and [`crate::udp::UdpStream`] implement
//! `Read + Write`, but a session must hold whichever one the caller selected
//! without a generic parameter. [`DynStream`] provides that erasure while
//! itself implementing the two `std::io` traits.
//!
//! [`DynStream`] also carries the reconnect surface used to survive a bridge
//! USB drop mid-exchange: a serial inner reconnects by USB identity
//! (VID/PID/serial/interface, see [`crate::serial::SerialStream::reconnect_within`]),
//! while every other inner (UDP, in-memory mocks, …) is a documented no-op —
//! there is no USB identity to re-find, so recovery there is solely the
//! caller's session re-enter + retry. USB behaviour of the non-serial
//! transports is therefore unchanged.

use std::boxed::Box;
use std::io::{Read, Write};
use std::time::Duration;

use crate::session::SessionError;

/// Marker trait for byte streams usable by a passthrough session.
pub trait Stream: Read + Write {}

impl<T: Read + Write> Stream for T {}

/// Inner transport held by a [`DynStream`].
enum DynInner {
    /// Real USB serial stream: reconnectable by USB identity.
    #[cfg(feature = "serial")]
    Serial(crate::serial::SerialStream),
    /// Any other stream (UDP, mocks): no USB identity, reconnect is a no-op.
    Generic(Box<dyn Stream>),
}

/// A type-erased `Read + Write` stream.
pub struct DynStream {
    inner: DynInner,
}

impl DynStream {
    /// Erase the concrete stream type.
    ///
    /// Note: a `SerialStream` erased through this constructor loses its
    /// identity reconnect (it lands in the generic arm); use
    /// [`Self::new_serial`] for serial transports that must survive a USB
    /// re-enumeration.
    pub fn new(io: impl Stream + 'static) -> Self {
        Self {
            inner: DynInner::Generic(Box::new(io)),
        }
    }

    /// Erase a [`crate::serial::SerialStream`], preserving its USB-identity
    /// reconnect for [`Self::reconnect_within`].
    #[cfg(feature = "serial")]
    pub fn new_serial(io: crate::serial::SerialStream) -> Self {
        Self {
            inner: DynInner::Serial(io),
        }
    }

    /// Recover the boxed stream.
    pub fn into_inner(self) -> Box<dyn Stream> {
        match self.inner {
            DynInner::Generic(inner) => inner,
            #[cfg(feature = "serial")]
            DynInner::Serial(stream) => Box::new(stream),
        }
    }

    /// Reconnect the underlying transport after a USB drop, bounded by
    /// `timeout`.
    ///
    /// Serial inners re-open the bridge by USB identity (see
    /// [`crate::serial::SerialStream::reconnect_within`]). All other inners
    /// (UDP, mocks) have no identity to re-find and return `Ok(())`
    /// immediately — a documented no-op, leaving recovery to the caller's
    /// session re-enter + retry, exactly as before this surface existed.
    #[cfg_attr(not(feature = "serial"), allow(unused_variables))]
    pub fn reconnect_within(&mut self, timeout: Duration) -> Result<(), SessionError> {
        match &mut self.inner {
            #[cfg(feature = "serial")]
            DynInner::Serial(stream) => stream.reconnect_within(timeout),
            DynInner::Generic(_) => Ok(()),
        }
    }
}

impl Read for DynStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            #[cfg(feature = "serial")]
            DynInner::Serial(stream) => stream.read(buf),
            DynInner::Generic(inner) => inner.read(buf),
        }
    }
}

impl Write for DynStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            #[cfg(feature = "serial")]
            DynInner::Serial(stream) => stream.write(buf),
            DynInner::Generic(inner) => inner.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.inner {
            #[cfg(feature = "serial")]
            DynInner::Serial(stream) => stream.flush(),
            DynInner::Generic(inner) => inner.flush(),
        }
    }
}

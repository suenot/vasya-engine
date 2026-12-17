//! grammers-mtsender 0.8.1 turned a `ReadError` into an `InvocationError`
//! through two `From` impls that called each other, so the first network
//! error with a request in flight overflowed the stack and aborted the
//! server. The vendored copy maps each variant directly.

use grammers_mtsender::{InvocationError, ReadError};
use std::io;

#[test]
fn io_read_error_becomes_io_invocation_error() {
    let read = ReadError::Io(io::Error::from_raw_os_error(60));
    match InvocationError::from(read) {
        InvocationError::Io(e) => assert_eq!(e.raw_os_error(), Some(60)),
        other => panic!("expected Io, got {other}"),
    }
}

#[test]
fn io_error_becomes_io_invocation_error() {
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    assert!(matches!(InvocationError::from(err), InvocationError::Io(_)));
}

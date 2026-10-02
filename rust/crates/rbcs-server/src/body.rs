//! Helpers to convert between hyper bodies and RBCS byte streams.

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{BodyExt, BodyStream, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};

use rbcs_api::ByteStream;

/// The response body type used by the RBCS HTTP layer.
pub type ResponseBody = UnsyncBoxBody<Bytes, std::io::Error>;

/// Converts a [`ByteStream`] into a response body.
pub fn stream_body(stream: ByteStream) -> ResponseBody {
    BodyExt::boxed_unsync(StreamBody::new(stream.map_ok(Frame::data)))
}

/// Builds a full response body from a byte buffer.
pub fn full_body(bytes: impl Into<Bytes>) -> ResponseBody {
    BodyExt::boxed_unsync(Full::new(bytes.into()).map_err(|never| match never {}))
}

/// Converts a hyper request body into a [`ByteStream`].
///
/// Frames that are not data (trailers) are skipped.
pub fn incoming_body(body: Incoming) -> ByteStream {
    Box::pin(BodyStream::new(body).filter_map(|frame| async move {
        match frame {
            Ok(frame) => frame.into_data().ok().map(Ok),
            Err(error) => Some(Err(std::io::Error::other(error))),
        }
    }))
}

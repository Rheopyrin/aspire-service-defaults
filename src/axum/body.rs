use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes, HttpBody};
use axum::http::header::CONTENT_LENGTH;
use axum::http::{Response, StatusCode};
use http_body::{Frame, SizeHint};

use super::Active;
use crate::telemetry::http::Exchange;

/// A request being answered. Dropping it records that it was given up.
pub(super) struct Ongoing {
    pub(super) exchange: Exchange,
    pub(super) _active: Active,
}

/// Keeps the request open until its response is complete.
struct ResponseBody {
    inner: Body,
    /// Nothing once the request has ended.
    ongoing: Option<Ongoing>,
    /// How much of the announced `Content-Length` is still to come.
    left: Option<u64>,
}

/// Ends the request with the last of the response body, or now when none will be sent.
pub(super) fn end_with_body(
    response: Response<Body>,
    ongoing: Ongoing,
    is_head: bool,
) -> Response<Body> {
    let (parts, inner) = response.into_parts();
    let length = parts.headers.get(CONTENT_LENGTH);
    let left = length.and_then(|length| length.to_str().ok()?.parse().ok());
    // These have no body, and the server drops one without a look at it. Only over HTTP/2 it sends
    // what a handler wrongly gives a 204, and the request has ended before that.
    let bodiless = is_head
        || parts.status.is_informational()
        || matches!(
            parts.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        );
    if bodiless || left == Some(0) || inner.is_end_stream() {
        ongoing.exchange.end();
        return Response::from_parts(parts, inner);
    }
    let body = ResponseBody {
        inner,
        ongoing: Some(ongoing),
        left,
    };
    Response::from_parts(parts, Body::new(body))
}

impl ResponseBody {
    /// Whether this was the last frame. The server may drop the body then without asking for more.
    fn is_last(&mut self, frame: &Frame<Bytes>) -> bool {
        if let (Some(left), Some(data)) = (&mut self.left, frame.data_ref()) {
            *left = left.saturating_sub(data.len() as u64);
        }
        frame.is_trailers() || self.left == Some(0) || self.inner.is_end_stream()
    }
}

impl HttpBody for ResponseBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        // Taken out, so that a panic drops it on the way and is recorded.
        let Some(ongoing) = self.ongoing.take() else {
            return Pin::new(&mut self.inner).poll_frame(context);
        };
        let span = &ongoing.exchange.span;
        let polled = span.in_scope(|| Pin::new(&mut self.inner).poll_frame(context));
        match &polled {
            Poll::Ready(None) => ongoing.exchange.end(),
            Poll::Ready(Some(Err(error))) => ongoing.exchange.fail("body", error.to_string()),
            Poll::Ready(Some(Ok(frame))) if self.is_last(frame) => ongoing.exchange.end(),
            Poll::Ready(Some(Ok(_))) | Poll::Pending => self.ongoing = Some(ongoing),
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

//! A scripted HTTP transport for tests.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::http::{HttpError, HttpRequest, HttpResponse, HttpTransport};

/// Marks a queued reply as a server that never answers.
const STALL: &str = "\u{0}stall";

type Responder = Box<dyn Fn(&HttpRequest) -> Option<Result<HttpResponse, HttpError>> + Send + Sync>;

/// Answers requests from a queue (or a responder function) and records every request sent.
///
/// A request with nothing left to answer it fails with a network error, so an unexpected call
/// shows up as a test failure instead of hanging.
#[derive(Default)]
pub struct FakeHttp {
    replies: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
    requests: Mutex<Vec<HttpRequest>>,
    responder: Mutex<Option<Responder>>,
}

impl FakeHttp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues the answer to the next unanswered request.
    pub fn reply(&self, response: HttpResponse) -> &Self {
        self.replies.lock().unwrap().push_back(Ok(response));
        self
    }

    pub fn reply_json(&self, status: u16, value: serde_json::Value) -> &Self {
        self.reply(HttpResponse::new(status).with_json(&value))
    }

    pub fn fail(&self, error: HttpError) -> &Self {
        self.replies.lock().unwrap().push_back(Err(error));
        self
    }

    /// Queues a server that never answers: the next unanswered request waits until its own
    /// deadline passes or it is cancelled, and fails accordingly. The wait uses `tokio::time`, so
    /// a test with paused time can advance past the deadline.
    pub fn stall(&self) -> &Self {
        self.replies
            .lock()
            .unwrap()
            .push_back(Err(HttpError::Network(STALL.to_owned())));
        self
    }

    /// Answers by inspecting the request, like a mocked `fetch`. Returning `None` falls back to
    /// the queue.
    pub fn respond_with(
        &self,
        responder: impl Fn(&HttpRequest) -> Option<Result<HttpResponse, HttpError>> + Send + Sync + 'static,
    ) -> &Self {
        *self.responder.lock().unwrap() = Some(Box::new(responder));
        self
    }

    /// Every request sent so far, oldest first.
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait]
impl HttpTransport for FakeHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        if request.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
            return Err(HttpError::Cancelled);
        }
        self.requests.lock().unwrap().push(request.clone());
        if let Some(responder) = self.responder.lock().unwrap().as_ref() {
            if let Some(answer) = responder(&request) {
                return answer;
            }
        }
        let reply = self.replies.lock().unwrap().pop_front();
        if matches!(&reply, Some(Err(HttpError::Network(marker))) if marker == STALL) {
            let cancel = request.cancel.clone().unwrap_or_default();
            return tokio::select! {
                biased;
                () = cancel.cancelled() => Err(HttpError::Cancelled),
                () = tokio::time::sleep(request.timeout) => Err(HttpError::Timeout),
            };
        }
        match reply {
            Some(Ok(response)) if response.ok() && response.body.len() > request.max_body_bytes => {
                Err(HttpError::BodyTooLarge)
            }
            Some(answer) => answer,
            None => Err(HttpError::Network(format!("No scripted response for {}", request.url))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_stalled_server_ends_at_the_deadline_or_on_cancellation() {
        let http = FakeHttp::new();
        http.stall().stall().reply(HttpResponse::new(204));
        let timed_out = http
            .send(HttpRequest::get("https://example.test/a").timeout(Duration::from_secs(10)))
            .await;
        assert_eq!(timed_out.unwrap_err(), HttpError::Timeout);

        let cancel = CancellationToken::new();
        let pending = http.send(HttpRequest::get("https://example.test/b").cancel(Some(cancel.clone())));
        let stop = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        };
        let (outcome, ()) = tokio::join!(pending, stop);
        assert_eq!(outcome.unwrap_err(), HttpError::Cancelled);

        assert_eq!(
            http.send(HttpRequest::get("https://example.test/c"))
                .await
                .unwrap()
                .status,
            204
        );
        assert_eq!(http.request_count(), 3);
    }
}

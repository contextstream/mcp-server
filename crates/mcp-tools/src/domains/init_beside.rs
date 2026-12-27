//! What `init` asks for beside its session.
//!
//! The state of the index, the session before a compaction and the messages
//! that wait depend on the answer to `POST /session/init` only through the
//! scope it resolves, and that is nearly always the scope it was sent. Asked
//! for after it, and after one another, each held up the answer for a round
//! trip of its own. So each is sent as soon as its request is known: beside
//! the session when the scope was settled before it, else right behind it.
//!
//! Where `init` uses an answer it makes the request again, of what it knows by
//! then. The answer to any other request (for another project, checkout,
//! session or agent) is not used, and that request is sent there, as it always
//! was. So it is when the answer can be out of date once the session has
//! started: one that says there is nothing, or not yet, is asked for again.

use crate::domains::scope::is_scope_access_error;
use mcp_client::{ApiCallStats, CoordinationInboxParams, SessionRestoreContextParams};
use mcp_types::Result;
use serde_json::Value;
use std::future::Future;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// A project, and the folder that its index is looked up for.
pub(super) type IndexStatusRequest = (Uuid, Option<String>);

/// A request sent in a task of its own. Dropped, it goes on and nobody hears
/// of it.
pub(super) struct Aside(JoinHandle<(Result<Value>, ApiCallStats)>);

impl Aside {
    pub(super) fn send(answer: impl Future<Output = Result<Value>> + Send + 'static) -> Self {
        let answer = mcp_client::run_counting_api_calls(answer);
        Self(mcp_client::spawn_with_task_context(answer))
    }

    /// The answer, whose request is counted as one of the call that waits for
    /// it; `None` when the task ended without one.
    pub(super) async fn answer(self) -> Option<Result<Value>> {
        let (answer, made) = self.0.await.ok()?;
        mcp_client::count_api_calls(made);
        Some(answer)
    }
}

/// A request that is on its way, and the answer to come.
pub(super) struct Asked<Q> {
    request: Q,
    answer: Aside,
}

impl<Q: PartialEq> Asked<Q> {
    pub(super) fn is(&self, request: &Q) -> bool {
        self.request == *request
    }
}

/// What one `init` asked for so far.
#[derive(Default)]
pub(super) struct AskedBeside {
    pub(super) index_status: Option<Asked<IndexStatusRequest>>,
    pub(super) restore: Option<Asked<SessionRestoreContextParams>>,
    pub(super) inbox: Option<Asked<CoordinationInboxParams>>,
}

/// Send `request`, unless it is the one on its way.
pub(super) fn ask<Q, F>(asked: &mut Option<Asked<Q>>, request: Q, send: impl FnOnce(Q) -> F)
where
    Q: Clone + PartialEq,
    F: Future<Output = Result<Value>> + Send + 'static,
{
    if asked.as_ref().is_some_and(|asked| asked.is(&request)) {
        return;
    }
    let answer = mcp_client::run_beside_session_start(send(request.clone()));
    *asked = Some(Asked {
        request,
        answer: Aside::send(answer),
    });
}

/// Once the session has started: get the [`answer`] to `request` beside what
/// `init` does meanwhile.
pub(super) fn settle<Q, F>(
    asked: &mut Option<Asked<Q>>,
    request: Q,
    holds: fn(&Result<Value>) -> bool,
    send: impl FnOnce(Q) -> F + Send + 'static,
) where
    Q: Clone + PartialEq + Send + 'static,
    F: Future<Output = Result<Value>> + Send + 'static,
{
    let answer = answer(asked.take(), request.clone(), holds, send);
    *asked = Some(Asked {
        request,
        answer: Aside::send(answer),
    });
}

/// The answer to `request`: the one that is on its way to it, if that one
/// `holds` after the start too, else the one to the request sent now.
pub(super) async fn answer<Q, F>(
    asked: Option<Asked<Q>>,
    request: Q,
    holds: fn(&Result<Value>) -> bool,
    send: impl FnOnce(Q) -> F,
) -> Result<Value>
where
    Q: PartialEq,
    F: Future<Output = Result<Value>>,
{
    if let Some(asked) = asked.filter(|asked| asked.is(&request)) {
        match asked.answer.answer().await {
            // A refusal can be the session's that this start replaced, and
            // only a request sent now may start it again.
            Some(Err(error)) if is_scope_access_error(&error) => {}
            Some(answer) if holds(&answer) => return answer,
            _ => {}
        }
    }
    send(request).await
}

/// For an answer that is the last word, whatever it says.
pub(super) fn always(_: &Result<Value>) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_types::error::ErrorCode;
    use mcp_types::Error;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// Counts what is sent, and answers with the request and its number.
    #[derive(Clone, Default)]
    struct Sent(Arc<AtomicU32>);

    impl Sent {
        async fn send(self, request: u32) -> Result<Value> {
            let nth = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(json!({"to": request, "nth": nth}))
        }

        fn count(&self) -> u32 {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn refused(status: u16) -> Error {
        Error::Http {
            status,
            message: "no".to_string(),
            code: ErrorCode::from_status(status),
            source: None,
        }
    }

    #[tokio::test]
    async fn the_answer_on_its_way_is_used_for_its_own_request_alone() {
        let sent = Sent::default();
        let mut asked = None;
        ask(&mut asked, 1, |request| sent.clone().send(request));
        ask(&mut asked, 1, |request| sent.clone().send(request));
        let got = answer(asked.take(), 1, always, |request| {
            sent.clone().send(request)
        });
        assert_eq!(got.await.unwrap(), json!({"to": 1, "nth": 1}));
        assert_eq!(sent.count(), 1);

        // Made for another scope by then: asked for again.
        ask(&mut asked, 1, |request| sent.clone().send(request));
        ask(&mut asked, 2, |request| sent.clone().send(request));
        let got = answer(asked.take(), 3, always, |request| {
            sent.clone().send(request)
        });
        assert_eq!(got.await.unwrap()["to"], 3);

        // Nothing was asked for.
        let got = answer(None, 4, always, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap()["to"], 4);
    }

    #[tokio::test]
    async fn an_answer_that_can_be_out_of_date_is_asked_for_again() {
        let second: fn(&Result<Value>) -> bool =
            |answer| answer.as_ref().is_ok_and(|answer| answer["nth"] == 2);
        let sent = Sent::default();
        let mut asked = None;
        ask(&mut asked, 1, |request| sent.clone().send(request));
        let got = answer(asked, 1, second, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap(), json!({"to": 1, "nth": 2}));

        // The one that is sent now is the answer, whatever it says.
        let got = answer(None, 1, second, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap(), json!({"to": 1, "nth": 3}));

        // Nor does an error hold that the caller does not take for an answer.
        let mut asked = None;
        ask(&mut asked, 1, |_| async { Err(refused(404)) });
        let got = answer(asked, 1, second, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap()["nth"], 4);
    }

    #[tokio::test]
    async fn what_is_settled_behind_the_start_waits_for_nobody() {
        let sent = Sent::default();
        let mut asked = None;
        ask(&mut asked, 1, |request| sent.clone().send(request));
        let first: fn(&Result<Value>) -> bool =
            |answer| answer.as_ref().is_ok_and(|answer| answer["nth"] == 1);
        let again = sent.clone();
        settle(&mut asked, 1, first, |request| again.send(request));
        let got = answer(asked.take(), 1, always, |request| {
            sent.clone().send(request)
        });
        assert_eq!(got.await.unwrap(), json!({"to": 1, "nth": 1}));
        assert_eq!(sent.count(), 1);

        // Asked for again, and nobody has to wait for it to be sent.
        let mut asked = None;
        ask(&mut asked, 1, |request| sent.clone().send(request));
        let again = sent.clone();
        settle(&mut asked, 1, first, |request| again.send(request));
        while sent.count() < 3 {
            tokio::task::yield_now().await;
        }
        let got = answer(asked, 1, always, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap(), json!({"to": 1, "nth": 3}));
        assert_eq!(sent.count(), 3);
    }

    #[tokio::test]
    async fn a_refusal_is_asked_for_again_and_another_error_is_the_answer() {
        for (status, asks_again) in [(403, true), (401, true), (404, false), (500, false)] {
            let sent = Sent::default();
            let mut asked = None;
            ask(&mut asked, 1, |_| async move { Err(refused(status)) });
            let got = answer(asked, 1, always, |request| sent.clone().send(request)).await;
            assert_eq!(got.is_ok(), asks_again, "{status}: {got:?}");
            assert_eq!(sent.count(), u32::from(asks_again), "{status}");
        }
    }

    #[tokio::test]
    async fn the_requests_of_an_answer_that_is_used_count_as_the_calls() {
        async fn sends_two() -> Result<Value> {
            mcp_client::count_api_calls(ApiCallStats {
                calls: 2,
                elapsed_ms_sum: 7,
            });
            Ok(json!(null))
        }
        for (request, counted) in [(1, 2), (2, 0)] {
            let call = async {
                let mut asked = None;
                ask(&mut asked, 1, |_| sends_two());
                answer(asked, request, always, |_| async { Ok(json!(null)) }).await
            };
            let (_, made) = mcp_client::run_counting_api_calls(call).await;
            assert_eq!(made.calls, counted, "asked for {request}");
        }
    }

    #[tokio::test]
    async fn a_request_that_ended_without_an_answer_is_sent_again() {
        let sent = Sent::default();
        let mut asked = None;
        ask(&mut asked, 1, |_| async { panic!("made to fail") });
        let got = answer(asked, 1, always, |request| sent.clone().send(request));
        assert_eq!(got.await.unwrap()["nth"], 1);
    }
}

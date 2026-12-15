use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn grant(token: &str, left_s: u64) -> Grant {
    Grant {
        token: format!("{TOKEN_PREFIX}{token}"),
        exp: unix_now() + left_s,
        url: "wss://service.example/v2/session".to_string(),
    }
}

/// A source of grants that counts how often it is asked, and gives `answers` in order (the last
/// one again after that).
fn source(answers: Vec<Result<Grant, NoGrant>>) -> (Fetch, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let fetch: Fetch = Arc::new(move || {
        let at = count.fetch_add(1, Ordering::SeqCst);
        let answer = answers[at.min(answers.len() - 1)].clone();
        Box::pin(async move { answer })
    });
    (fetch, asked)
}

#[test]
fn the_switch_reads_as_the_other_switches_do() {
    assert!(off_by(Some("off")));
    assert!(off_by(Some(" OFF ")));
    assert!(!off_by(Some("on")));
    assert!(!off_by(None));
}

#[test]
fn only_a_grant_this_client_can_use_is_taken_from_an_answer() {
    let answer = |token: &str, url: &str| serde_json::json!({"grant": token, "exp": 1797360300u64, "url": url});
    let taken = grant_of(&answer(
        "mcg1.payload.signature",
        "wss://service.example/v2/session",
    ));
    assert_eq!(
        taken,
        Some(Grant {
            token: "mcg1.payload.signature".to_string(),
            exp: 1797360300,
            url: "wss://service.example/v2/session".to_string(),
        })
    );
    // A call's token is no grant, a grant has a size, and it goes to no address a call may not.
    assert_eq!(
        grant_of(&answer("mct_abc", "wss://service.example/v2/session")),
        None
    );
    let long = format!("mcg1.{}", "a".repeat(TOKEN_MAX));
    assert_eq!(
        grant_of(&answer(&long, "wss://service.example/v2/session")),
        None
    );
    assert_eq!(
        grant_of(&answer(
            "mcg1.payload.signature",
            "ws://service.example/v2/session"
        )),
        None
    );
    assert_eq!(
        grant_of(
            &serde_json::json!({"grant": "mcg1.p.s", "url": "wss://service.example/v2/session"})
        ),
        None
    );
}

#[tokio::test]
async fn a_grant_is_fetched_once_and_used_while_it_lasts() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Ok(grant("first", 300))]);
    let first = grants.get("workspace", fetch.clone()).await.unwrap();
    let again = grants.get("workspace", fetch.clone()).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // Another workspace has a grant of its own.
    grants.get("another", fetch).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_grant_with_under_a_minute_left_is_used_and_replaced_behind_the_call() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Ok(grant("first", 30)), Ok(grant("second", 300))]);
    let first = grants.get("workspace", fetch.clone()).await.unwrap();
    assert_eq!(first.token, "mcg1.first");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // The one held is still good for this call, which does not wait for the new one.
    let used = grants.get("workspace", fetch.clone()).await.unwrap();
    assert_eq!(used.token, "mcg1.first");
    for _ in 0..200 {
        if asked.load(Ordering::SeqCst) == 2 && !grants.held()["workspace"].refreshing {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    let next = grants.get("workspace", fetch).await.unwrap();
    assert_eq!(next.token, "mcg1.second");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_grant_about_to_end_is_not_used() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Ok(grant("first", 2)), Ok(grant("second", 300))]);
    grants.get("workspace", fetch.clone()).await.unwrap();
    let used = grants.get("workspace", fetch).await.unwrap();
    assert_eq!(used.token, "mcg1.second");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_caller_told_it_has_no_grant_is_not_asked_for_again_and_a_refusal_for_now_is() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Err(NoGrant::Off)]);
    assert_eq!(
        grants.get("workspace", fetch.clone()).await,
        Err(NoGrant::Off)
    );
    assert_eq!(grants.get("workspace", fetch).await, Err(NoGrant::Off));
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    let (fetch, asked) = source(vec![Err(NoGrant::NotNow), Ok(grant("first", 300))]);
    assert_eq!(
        grants.get("other", fetch.clone()).await,
        Err(NoGrant::NotNow)
    );
    assert_eq!(
        grants.get("other", fetch).await.unwrap().token,
        "mcg1.first"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_grant_that_is_over_is_fetched_again_and_one_that_failed_is_left_alone() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Ok(grant("first", 300)), Ok(grant("second", 300))]);
    let first = grants.get("workspace", fetch.clone()).await.unwrap();
    grants.over(&first.token);
    let second = grants.get("workspace", fetch.clone()).await.unwrap();
    assert_eq!(second.token, "mcg1.second");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    grants.failed(&second.token);
    assert_eq!(grants.get("workspace", fetch).await, Err(NoGrant::Off));
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

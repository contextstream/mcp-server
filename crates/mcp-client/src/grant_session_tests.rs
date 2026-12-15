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

#[test]
fn a_grant_that_lasts_longer_than_the_api_issues_one_for_is_none() {
    let answer = |left_s: u64| {
        serde_json::json!({"grant": "mcg1.payload.signature", "exp": unix_now() + left_s,
            "url": "wss://service.example/v2/session"})
    };
    assert!(grant_of(&answer(300)).is_some());
    assert!(grant_of(&answer(LIFE_MAX_S - 5)).is_some());
    assert_eq!(grant_of(&answer(LIFE_MAX_S + 60)), None);
    assert_eq!(
        grant_of(&serde_json::json!({"grant": "mcg1.p.s", "exp": u64::MAX,
            "url": "wss://service.example/v2/session"})),
        None
    );
}

#[test]
fn a_grant_is_for_the_service_its_calls_go_to_and_no_other() {
    let at = |url: &str| Grant {
        url: url.to_string(),
        ..grant("first", 300)
    };
    let session = at("wss://service.example/v2/session");
    assert!(session.at_the_service_of("wss://service.example/v1/run"));
    assert!(session.at_the_service_of("wss://SERVICE.example:443/v1/run"));
    assert!(!session.at_the_service_of("wss://other.example/v1/run"));
    assert!(!session.at_the_service_of("wss://service.example.other.example/v1/run"));
    assert!(!session.at_the_service_of("wss://service.example:8443/v1/run"));
    assert!(!session.at_the_service_of("ws://service.example/v1/run"));
    assert!(!session.at_the_service_of("not an address"));
    let local = at("ws://127.0.0.1:4000/v2/session");
    assert!(local.at_the_service_of("ws://127.0.0.1:4000/v1/run"));
    assert!(!local.at_the_service_of("ws://127.0.0.1:4001/v1/run"));
}

#[test]
fn a_grant_is_never_shown_with_its_token() {
    let secret = grant("secret-part", 300);
    for shown in [
        format!("{secret:?}"),
        format!("{:?}", Holding::Grant(secret.clone())),
        format!("{:?}", grant_store::Kept::Grant(secret.clone())),
        format!("{:?}", Ok::<Grant, NoGrant>(secret.clone())),
    ] {
        assert!(!shown.contains("secret-part"), "{shown}");
        assert!(shown.contains("service.example"), "{shown}");
    }
}

#[tokio::test]
async fn a_grant_asked_for_is_on_hand_while_it_lasts_and_for_its_workspace_only() {
    let grants = Arc::new(Grants::default());
    assert_eq!(grants.holding("workspace", 5), Holding::Nothing);
    let (fetch, asked) = source(vec![Ok(grant("first", 300))]);
    let first = grants.ask("workspace", fetch).await.unwrap();
    assert_eq!(
        grants.holding("workspace", 5),
        Holding::Grant(first.clone())
    );
    assert_eq!(grants.holding("workspace", 60), Holding::Grant(first));
    // With less left than is asked for, it is not on hand.
    assert_eq!(grants.holding("workspace", 301), Holding::Nothing);
    assert_eq!(grants.holding("another", 5), Holding::Nothing);
    // Looking at what is on hand asks nobody.
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_ask_behind_a_call_is_one_at_a_time_and_its_answer_is_kept() {
    let grants = Arc::new(Grants::default());
    let (fetch, asked) = source(vec![Ok(grant("first", 300)), Ok(grant("second", 300))]);
    grants.ask_behind("workspace", fetch.clone());
    grants.ask_behind("workspace", fetch.clone());
    assert_eq!(grants.asking(), 1);
    for _ in 0..400 {
        if grants.asking() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(
        matches!(grants.holding("workspace", 5), Holding::Grant(held) if held.token == "mcg1.first")
    );
    // The one before has its answer: another may be asked for.
    grants.ask_behind("workspace", fetch);
    for _ in 0..400 {
        if grants.asking() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_caller_told_it_has_no_grant_is_held_off_and_so_is_one_refused_for_now() {
    let grants = Arc::new(Grants::default());
    let (fetch, _) = source(vec![Err(NoGrant::Off)]);
    assert_eq!(grants.ask("workspace", fetch).await, Err(NoGrant::Off));
    assert_eq!(grants.holding("workspace", 5), Holding::Off);

    // A refusal for now holds the workspace off too, for a minute, and takes no grant away.
    let (fetch, _) = source(vec![Err(NoGrant::NotNow), Ok(grant("first", 300))]);
    assert_eq!(
        grants.ask("other", fetch.clone()).await,
        Err(NoGrant::NotNow)
    );
    assert_eq!(grants.holding("other", 5), Holding::Off);
    assert_eq!(grants.holding("third", 5), Holding::Nothing);
    assert_eq!(
        grants.ask("other", fetch).await.unwrap().token,
        "mcg1.first"
    );
    assert!(matches!(grants.holding("other", 5), Holding::Grant(_)));
    let (fetch, _) = source(vec![Err(NoGrant::NotNow)]);
    assert_eq!(grants.ask("other", fetch).await, Err(NoGrant::NotNow));
    assert!(matches!(grants.holding("other", 5), Holding::Grant(_)));
}

#[tokio::test]
async fn a_grant_that_is_over_is_dropped_and_one_that_failed_holds_its_workspace_off() {
    let grants = Arc::new(Grants::default());
    let (fetch, _) = source(vec![Ok(grant("first", 300)), Ok(grant("second", 300))]);
    let first = grants.ask("workspace", fetch.clone()).await.unwrap();
    grants.over(&first.token);
    assert_eq!(grants.holding("workspace", 5), Holding::Nothing);
    let second = grants.ask("workspace", fetch).await.unwrap();
    assert_eq!(second.token, "mcg1.second");
    grants.failed(&second.token);
    assert_eq!(grants.holding("workspace", 5), Holding::Off);
}

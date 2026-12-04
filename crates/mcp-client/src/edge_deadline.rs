//! The deadline this gateway gives an API call, stated to the API.
//!
//! A gateway that runs beside the API calls it directly (loopback), not
//! through the edge router. It gives up on an attempt at that attempt's
//! timeout (10 s for an agent write, 30 s by default), and the whole tool call
//! ends when the edge router in front of the gateway gives up on it. From
//! inside the API both look like a caller that went away, and the API bills a
//! caller's cancel differently from a cut of our own.
//!
//! The edge router already tells the API when it gives up on an attempt, in
//! one header the API verifies:
//!
//! ```text
//! x-contextstream-edge-deadline: <deadline, unix ms>.<0 first | 1 replay>.<hex HMAC-SHA256>
//! ```
//!
//! keyed with the forwarder secret, over the deadline, the replay flag, the
//! method and the path. A gateway that presents that secret itself
//! (`CONTEXTSTREAM_API_FORWARDER_SECRET`) states its own deadline the same
//! way, on every attempt: the earlier of the attempt's timeout and the
//! deadline the edge router gave this gateway for the request being served.
//! No new secret, and the API verifies it as it verifies the router's.
//!
//! A gateway without the secret (one that reaches the API through the edge
//! router, or a local one) sends nothing: the router states its own deadline.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// Sent to the API on every attempt this gateway enforces a deadline on, and
/// read from the edge router on a request it enforces one on.
pub const EDGE_DEADLINE_HEADER: &str = "x-contextstream-edge-deadline";

/// The longest deadline the edge enforces is 900 s; one further ahead than
/// this on arrival is not one the edge made (the API applies the same bound).
const MAX_AHEAD: Duration = Duration::from_secs(960);

/// How far ahead a deadline is stated once the caller's own has passed.
///
/// The edge router has then given up on the request already, and no client is
/// left to cancel it: whenever the connection goes, it is our cut. The API
/// counts a drop as our cut from 2 s before the stated deadline, so a deadline
/// this near covers the attempt from its arrival, and it is still ahead when
/// the request arrives (one in the past is ignored).
const PAST_CALLER_DEADLINE: Duration = Duration::from_secs(1);

const BLOCK: usize = 64;

/// HMAC-SHA256 (RFC 2104), with the hash this crate already depends on.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The header value for an attempt of `method` `path` that ends at
/// `deadline_unix_ms`. The API and the edge router build the same value; the
/// fixed vector in each test suite keeps the three in step.
pub fn edge_deadline_header(
    key: &[u8],
    deadline_unix_ms: u64,
    replay: bool,
    method: &str,
    path: &str,
) -> String {
    let flag = u8::from(replay);
    let message =
        format!("contextstream/edge-deadline/v1\n{deadline_unix_ms}\n{flag}\n{method}\n{path}");
    let mac = hmac_sha256(key, message.as_bytes());
    format!("{deadline_unix_ms}.{flag}.{}", hex::encode(mac))
}

fn same_bytes(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

/// The deadline a caller's header states, if it verifies with `key` for this
/// request (its method and path), is still ahead and is one the edge could
/// have made. Anything else is no deadline: an unauthenticated value is a
/// client's, never our edge's.
pub fn verified_edge_deadline(
    value: &str,
    key: &[u8],
    method: &str,
    path: &str,
    now: SystemTime,
) -> Option<SystemTime> {
    let mut parts = value.split('.');
    let (deadline, replay, _mac) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let deadline_unix_ms: u64 = deadline.parse().ok()?;
    let replay = match replay {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let expected = edge_deadline_header(key, deadline_unix_ms, replay, method, path);
    if !same_bytes(expected.as_bytes(), value.as_bytes()) {
        return None;
    }
    let deadline = UNIX_EPOCH.checked_add(Duration::from_millis(deadline_unix_ms))?;
    let remaining = deadline.duration_since(now).ok()?;
    (!remaining.is_zero() && remaining <= MAX_AHEAD).then_some(deadline)
}

tokio::task_local! {
    /// When the edge router gives up on the request being served, set by the
    /// HTTP transport from the router's verified header. Carried into work
    /// spawned with `spawn_with_task_context`, which may be cut with the
    /// request; a bare `tokio::spawn` is outside it and states its own timeout.
    static TASK_CALLER_DEADLINE: SystemTime;
}

/// Run a future scoped to the deadline the edge router gave this request.
pub async fn run_with_caller_deadline<F, Fut>(deadline: SystemTime, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_CALLER_DEADLINE.scope(deadline, f()).await
}

/// The deadline the edge router gave the request this task serves, if any.
pub fn task_caller_deadline() -> Option<SystemTime> {
    TASK_CALLER_DEADLINE.try_with(|deadline| *deadline).ok()
}

/// When an attempt sent at `now` with `timeout` ends: at its timeout, or
/// earlier when the caller's deadline comes first.
fn attempt_deadline(
    now: SystemTime,
    timeout: Duration,
    caller_deadline: Option<SystemTime>,
) -> Option<SystemTime> {
    let own = now.checked_add(timeout)?;
    Some(match caller_deadline {
        Some(caller) => own.min(caller.max(now.checked_add(PAST_CALLER_DEADLINE)?)),
        None => own,
    })
}

/// The header for an attempt of `method` `path` sent now with `timeout`, by a
/// gateway that presents the forwarder secret `key`. `replay` says this
/// request was already sent once. None only when the clock cannot express the
/// deadline; the attempt is then sent without the header, which the API treats
/// as it did before the header existed.
pub fn attempt_header(
    key: &[u8],
    timeout: Duration,
    replay: bool,
    method: &str,
    path: &str,
) -> Option<String> {
    let deadline = attempt_deadline(SystemTime::now(), timeout, task_caller_deadline())?;
    let deadline_unix_ms =
        u64::try_from(deadline.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?;
    Some(edge_deadline_header(
        key,
        deadline_unix_ms,
        replay,
        method,
        path,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"synthetic-edge-forwarder-shared-value-0001";
    const PATH: &str = "/api/v1/context/smart";

    fn at(unix_ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(unix_ms)
    }

    /// The vector the API (middleware/edge_deadline.rs) and the edge router
    /// (edge-deadline.test.mjs) assert: one header, three implementations.
    #[test]
    fn the_header_matches_the_fixed_vector_the_api_verifies() {
        assert_eq!(
            edge_deadline_header(KEY, 1_800_000_015_000, false, "POST", PATH),
            "1800000015000.0.8bf69384fa04701e27f0d7f714d469b6d86448d665661a16b05e8edfcba7bb14"
        );
    }

    /// RFC 4231 test cases 1 and 6 (a key longer than the block).
    #[test]
    fn hmac_sha256_matches_the_rfc_vectors() {
        assert_eq!(
            hex::encode(hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex::encode(hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn a_signed_deadline_still_ahead_is_verified() {
        for replay in [false, true] {
            let value = edge_deadline_header(KEY, 1_800_000_060_000, replay, "POST", "/mcp");
            assert_eq!(
                verified_edge_deadline(&value, KEY, "POST", "/mcp", at(1_800_000_000_250)),
                Some(at(1_800_000_060_000))
            );
        }
    }

    #[test]
    fn anything_else_is_no_deadline() {
        let now = at(1_800_000_000_000);
        let good = edge_deadline_header(KEY, 1_800_000_060_000, false, "POST", "/mcp");
        assert!(verified_edge_deadline(&good, KEY, "POST", "/mcp", now).is_some());
        let other_key = edge_deadline_header(
            b"another-synthetic-shared-value-000000002",
            1_800_000_060_000,
            false,
            "POST",
            "/mcp",
        );
        let too_far = edge_deadline_header(KEY, 1_800_000_961_000, false, "POST", "/mcp");
        let cases = [
            ("unsigned", "1800000060000".to_string(), "POST", "/mcp", now),
            (
                "no MAC",
                "1800000060000.0.".to_string(),
                "POST",
                "/mcp",
                now,
            ),
            ("another key", other_key, "POST", "/mcp", now),
            ("another method", good.clone(), "GET", "/mcp", now),
            ("another path", good.clone(), "POST", "/client", now),
            (
                "replay flag changed",
                good.replacen(".0.", ".1.", 1),
                "POST",
                "/mcp",
                now,
            ),
            (
                "deadline changed",
                good.replacen("1800000060000", "1800000090000", 1),
                "POST",
                "/mcp",
                now,
            ),
            ("upper-case MAC", good.to_uppercase(), "POST", "/mcp", now),
            ("a fourth part", format!("{good}.0"), "POST", "/mcp", now),
            (
                "expired",
                good.clone(),
                "POST",
                "/mcp",
                at(1_800_000_060_000),
            ),
            (
                "further ahead than any edge deadline",
                too_far,
                "POST",
                "/mcp",
                now,
            ),
        ];
        for (name, value, method, path, now) in cases {
            assert_eq!(
                verified_edge_deadline(&value, KEY, method, path, now),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn an_attempt_ends_at_its_timeout_or_at_the_callers_deadline_if_earlier() {
        let now = at(1_800_000_000_000);
        let ten = Duration::from_secs(10);
        // No caller deadline: the attempt's own timeout.
        assert_eq!(
            attempt_deadline(now, ten, None),
            Some(at(1_800_000_010_000))
        );
        // The caller gives up later: still the attempt's own timeout.
        assert_eq!(
            attempt_deadline(now, ten, Some(at(1_800_000_060_000))),
            Some(at(1_800_000_010_000))
        );
        // The caller gives up first: the caller's deadline.
        assert_eq!(
            attempt_deadline(now, ten, Some(at(1_800_000_004_000))),
            Some(at(1_800_000_004_000))
        );
        // The caller has given up already: any drop from now on is our cut.
        assert_eq!(
            attempt_deadline(now, ten, Some(at(1_799_999_990_000))),
            Some(at(1_800_000_001_000))
        );
        // Never later than the attempt's own timeout.
        assert_eq!(
            attempt_deadline(now, Duration::from_millis(300), Some(at(1_799_999_990_000))),
            Some(at(1_800_000_000_300))
        );
    }

    #[tokio::test]
    async fn the_attempt_header_states_the_callers_deadline_only_inside_its_scope() {
        let thirty = Duration::from_secs(30);
        let deadline_of = |value: String| -> SystemTime {
            let now = SystemTime::now() - Duration::from_secs(1);
            verified_edge_deadline(&value, KEY, "POST", PATH, now).expect("verifies")
        };
        let before = SystemTime::now();
        let own = deadline_of(attempt_header(KEY, thirty, false, "POST", PATH).unwrap());
        assert!(own >= before + thirty - Duration::from_millis(1));

        // Earlier than the attempt's own timeout, and still more than a second
        // ahead of it (see `attempt_deadline`) however long a busy host takes
        // to get there.
        let caller = SystemTime::now() + Duration::from_secs(25);
        let stated = run_with_caller_deadline(caller, || async {
            deadline_of(attempt_header(KEY, thirty, true, "POST", PATH).unwrap())
        })
        .await;
        // Unix milliseconds: the stated deadline is the caller's, rounded down.
        let difference = caller
            .duration_since(stated)
            .expect("not later than the caller's");
        assert!(difference < Duration::from_millis(1));

        // A bare spawn is outside the scope: its own timeout again.
        let detached = run_with_caller_deadline(caller, || async {
            tokio::spawn(async move { attempt_header(KEY, thirty, false, "POST", PATH).unwrap() })
                .await
                .unwrap()
        })
        .await;
        assert!(deadline_of(detached) >= before + thirty - Duration::from_millis(1));
    }
}

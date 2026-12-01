//! Visibility for requests that fail authentication.
//!
//! These requests have no trustworthy tenant or subject, so they cannot go
//! into the tenant-facing `audit_events` table. Instead every failure
//! increments `nissefhir_auth_failures_total` (labelled only by the bounded
//! reason code and the route template) and emits a structured `warn` event
//! with the correlation ID, reason, route template and client IP, rate-limited
//! so a flood of bad tokens cannot flood the logs. The token, its claims and
//! any claimed identity are never recorded; neither is the raw path, which can
//! contain resource ids.

use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use axum::{extract::ConnectInfo, http::HeaderMap, http::Request};

use crate::auth::AuthFailure;

/// Sustained log events per second, and the burst allowed above that.
const LOG_EVENTS_PER_SECOND: f64 = 10.0;
const LOG_BURST: f64 = 50.0;

/// The client address to record for `request`.
///
/// `X-Forwarded-For` is set by whoever sends the request, so it is ignored
/// unless the operator declares how many reverse proxies sit in front of the
/// server (`TRUSTED_PROXY_HOPS`). With `hops` proxies, each appending the
/// address it received the request from, the client is the `hops`-th entry
/// from the right; entries further left are client-controlled. Without
/// trusted hops, or when the header is shorter than declared, the TCP peer
/// address is used.
pub fn client_ip<B>(request: &Request<B>, trusted_proxy_hops: usize) -> Option<IpAddr> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    if trusted_proxy_hops == 0 {
        return peer;
    }
    forwarded_client(request.headers(), trusted_proxy_hops).or(peer)
}

fn forwarded_client(headers: &HeaderMap, hops: usize) -> Option<IpAddr> {
    // Several header lines form one list, in order.
    let entries: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    let index = entries.len().checked_sub(hops)?;
    entries[index].parse().ok()
}

struct LogBudget {
    tokens: f64,
    refilled_at: Instant,
    suppressed: u64,
}

static LOG_BUDGET: LazyLock<Mutex<LogBudget>> = LazyLock::new(|| {
    Mutex::new(LogBudget {
        tokens: LOG_BURST,
        refilled_at: Instant::now(),
        suppressed: 0,
    })
});

/// Take one log token. Returns how many events were suppressed since the
/// last logged one, or `None` when this event must be suppressed too.
fn take_log_token() -> Option<u64> {
    let mut budget = LOG_BUDGET
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let elapsed = now.duration_since(budget.refilled_at).as_secs_f64();
    budget.tokens = (budget.tokens + elapsed * LOG_EVENTS_PER_SECOND).min(LOG_BURST);
    budget.refilled_at = now;
    if budget.tokens < 1.0 {
        budget.suppressed += 1;
        return None;
    }
    budget.tokens -= 1.0;
    Some(std::mem::take(&mut budget.suppressed))
}

/// Count, and log within the rate limit, one authentication failure.
pub fn record(
    failure: AuthFailure,
    route: &str,
    correlation_id: uuid::Uuid,
    client_ip: Option<IpAddr>,
) {
    ::metrics::counter!(
        "nissefhir_auth_failures_total",
        "reason" => failure.code(),
        "route" => route.to_owned(),
    )
    .increment(1);
    if let Some(suppressed) = take_log_token() {
        tracing::warn!(
            %correlation_id,
            reason = failure.code(),
            route,
            client_ip = client_ip.map(|ip| ip.to_string()).as_deref().unwrap_or("unknown"),
            suppressed_since_last = suppressed,
            "authentication failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::forwarded_client;

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn only_the_entries_added_by_trusted_proxies_are_believed() {
        // The client forged the first entry; one trusted proxy appended the
        // real peer address.
        let forged = headers(&["6.6.6.6, 203.0.113.7"]);
        assert_eq!(
            forwarded_client(&forged, 1),
            Some("203.0.113.7".parse().unwrap())
        );
        // Two trusted proxies: the client is the second entry from the right.
        let chain = headers(&["6.6.6.6", "203.0.113.7, 10.0.0.2"]);
        assert_eq!(
            forwarded_client(&chain, 2),
            Some("203.0.113.7".parse().unwrap())
        );
        // Fewer entries than declared proxies, or garbage: no forwarded client.
        assert_eq!(forwarded_client(&headers(&["10.0.0.2"]), 2), None);
        assert_eq!(forwarded_client(&headers(&["not-an-ip"]), 1), None);
        assert_eq!(forwarded_client(&HeaderMap::new(), 1), None);
    }
}

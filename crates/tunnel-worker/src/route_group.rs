//! Picks which client's Durable Object serves a request when several clients
//! registered the same route, and moves on to the next when one cannot.

use futures::future::{join_all, select, Either};
use gloo_timers::future::TimeoutFuture;
use worker::*;

use crate::session_helpers::Readiness;
use crate::store::RouteRow;

/// Marks a Durable Object response whose request never reached a target, so it
/// is safe to send elsewhere whatever its method. Internal: the object strips
/// `X-Tunnel-*` from target responses, so a target cannot forge it.
pub const UNDELIVERED_HEADER: &str = "X-Tunnel-Undelivered";

/// A Durable Object slower than this to report readiness is tried last.
const PROBE_TIMEOUT_MS: u32 = 2_000;

async fn fetch_readiness(ns: &ObjectNamespace, route: &RouteRow) -> Result<Readiness> {
    let headers = Headers::new();
    headers.set("X-Tunnel-Target", &route.target)?;
    let mut init = RequestInit::new();
    init.with_headers(headers);
    let req = Request::new_with_init("http://do/readiness", &init)?;
    ns.id_from_name(&route.client_id)?
        .get_stub()?
        .fetch_with_request(req)
        .await?
        .json::<Readiness>()
        .await
}

async fn probe(ns: &ObjectNamespace, route: &RouteRow) -> Readiness {
    let fetch = std::pin::pin!(fetch_readiness(ns, route));
    let reason = match select(fetch, TimeoutFuture::new(PROBE_TIMEOUT_MS)).await {
        Either::Left((Ok(readiness), _)) => return readiness,
        Either::Left((Err(e), _)) => e.to_string(),
        Either::Right(_) => "timeout".to_string(),
    };
    console_warn!(
        "event=probe_failed client={} error={}",
        route.client_id,
        reason
    );
    Readiness::Offline
}

/// Routes in the order to try them. Equal readiness is broken at random, so an
/// idle group still spreads its requests instead of favoring its oldest route.
async fn by_readiness(ns: &ObjectNamespace, group: Vec<RouteRow>) -> Vec<RouteRow> {
    if group.len() < 2 {
        return group;
    }
    let readiness = join_all(group.iter().map(|route| probe(ns, route))).await;
    let mut ranked: Vec<_> = readiness
        .into_iter()
        .zip(group)
        .map(|(readiness, route)| (readiness, js_sys::Math::random(), route))
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    ranked.into_iter().map(|(_, _, route)| route).collect()
}

/// Send a request to the readiest client in `group`, falling through to the next
/// only while the request has provably not reached a target. `build_request`
/// makes the internal Durable Object request for one route. When every client
/// fails, the caller gets the first failure, which came from the readiest one.
/// `group` must not be empty.
pub async fn forward(
    ns: &ObjectNamespace,
    group: Vec<RouteRow>,
    build_request: impl Fn(&RouteRow) -> Result<Request>,
) -> Result<Response> {
    let mut first_failure = None;
    for route in by_readiness(ns, group).await {
        let stub = ns.id_from_name(&route.client_id)?.get_stub()?;
        let resp = stub.fetch_with_request(build_request(&route)?).await?;
        if !resp.headers().has(UNDELIVERED_HEADER)? {
            return Ok(resp);
        }
        console_warn!(
            "event=undelivered matcher={} client={}",
            route.matcher,
            route.client_id
        );
        first_failure.get_or_insert(resp);
    }
    let mut failure =
        first_failure.ok_or_else(|| Error::RustError("empty route group".to_string()))?;
    // Rebuilt because headers of a fetched response are immutable.
    Response::error(failure.text().await?, failure.status_code())
}

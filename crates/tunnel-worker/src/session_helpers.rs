use serde::{Deserialize, Serialize};
use tunnel_protocol::HEARTBEAT_INTERVAL;

/// Extract the token from an `Authorization: Bearer <token>` header.
///
/// The scheme match is case-insensitive per RFC 7235; an empty token or any
/// other scheme yields `None`.
pub fn parse_bearer(header: &str) -> Option<&str> {
    let (scheme, rest) = header.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !rest.is_empty() {
        Some(rest)
    } else {
        None
    }
}

/// One live control socket as dispatch sees it: its connection id, the targets
/// it advertised in Hello (`None` until Hello completes, which makes the socket
/// capable of nothing), its in-flight stream count, and the socket handle.
///
/// The handle is generic so the selection logic stays free of Worker runtime
/// types and runs on the host; the Durable Object uses `worker::WebSocket`.
pub struct PoolSocket<H> {
    pub conn: u64,
    pub advertised: Option<Vec<String>>,
    pub active_streams: usize,
    /// Epoch millis of the latest heartbeat. `None` marks a binary predating
    /// heartbeats, whose silence proves nothing.
    pub last_heartbeat_ms: Option<u64>,
    pub handle: H,
}

/// Two missed heartbeats plus slack. A power loss or cut network sends no close
/// frame, so silence is the only sign that such a server is gone.
const SILENT_AFTER_MS: u64 = HEARTBEAT_INTERVAL.as_millis() as u64 * 5 / 2;

impl<H> PoolSocket<H> {
    fn is_silent(&self, now_ms: u64) -> bool {
        self.last_heartbeat_ms
            .is_some_and(|at| now_ms.saturating_sub(at) > SILENT_AFTER_MS)
    }
}

/// How well one client's pool can serve a target, best first: the derived order
/// is the order in which a route group tries its clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Readiness {
    /// Carries the in-flight stream count of the socket that would be picked.
    Ready {
        active_streams: usize,
    },
    /// Every capable socket has gone silent.
    Silent {
        active_streams: usize,
    },
    NoCapableSocket,
    Offline,
}

/// Pool sockets ordered by in-flight stream count, fewest first, with the
/// connection id as the tiebreak so the order is deterministic.
pub fn sort_by_load<H>(mut sockets: Vec<PoolSocket<H>>) -> Vec<PoolSocket<H>> {
    sockets.sort_by_key(|s| (s.active_streams, s.conn));
    sockets
}

/// The capable sockets for `target` (live sockets whose advertised targets
/// contain it), least loaded first, with silent sockets after all others. Silent
/// sockets stay in the list because a saturated uplink also delays heartbeats.
/// Empty when no socket advertised the target.
pub fn capable_by_load<H>(
    sockets: Vec<PoolSocket<H>>,
    target: &str,
    now_ms: u64,
) -> Vec<PoolSocket<H>> {
    let capable = sockets
        .into_iter()
        .filter(|s| {
            s.advertised
                .as_ref()
                .is_some_and(|names| names.iter().any(|n| n == target))
        })
        .collect();
    let mut ordered = sort_by_load(capable);
    ordered.sort_by_key(|s| s.is_silent(now_ms));
    ordered
}

pub fn readiness<H>(sockets: Vec<PoolSocket<H>>, target: &str, now_ms: u64) -> Readiness {
    if sockets.is_empty() {
        return Readiness::Offline;
    }
    match capable_by_load(sockets, target, now_ms).first() {
        None => Readiness::NoCapableSocket,
        Some(s) if s.is_silent(now_ms) => Readiness::Silent {
            active_streams: s.active_streams,
        },
        Some(s) => Readiness::Ready {
            active_streams: s.active_streams,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bearer() {
        assert_eq!(parse_bearer("Bearer tnl_abc"), Some("tnl_abc"));
        assert_eq!(parse_bearer("bearer tnl_abc"), Some("tnl_abc"));
        assert_eq!(parse_bearer("Basic xyz"), None);
        assert_eq!(parse_bearer(""), None);
    }

    const NOW_MS: u64 = 1_000_000;

    fn socket(conn: u64, advertised: Option<&[&str]>, active_streams: usize) -> PoolSocket<()> {
        PoolSocket {
            conn,
            advertised: advertised.map(|a| a.iter().map(|s| s.to_string()).collect()),
            active_streams,
            last_heartbeat_ms: None,
            handle: (),
        }
    }

    fn conns<H>(sockets: &[PoolSocket<H>]) -> Vec<u64> {
        sockets.iter().map(|s| s.conn).collect()
    }

    #[test]
    fn capable_sockets_only_least_loaded_first() {
        let pool = vec![
            socket(3, Some(&["vllm", "gradio"]), 2),
            socket(1, Some(&["gradio"]), 0),
            socket(2, Some(&["vllm"]), 0),
            socket(4, Some(&["vllm"]), 1),
        ];
        assert_eq!(conns(&capable_by_load(pool, "vllm", NOW_MS)), vec![2, 4, 3]);
    }

    #[test]
    fn equal_load_breaks_ties_by_conn() {
        let pool = vec![
            socket(9, Some(&["vllm"]), 1),
            socket(5, Some(&["vllm"]), 1),
            socket(7, Some(&["vllm"]), 1),
        ];
        assert_eq!(conns(&capable_by_load(pool, "vllm", NOW_MS)), vec![5, 7, 9]);
    }

    #[test]
    fn socket_without_attachment_is_capable_of_nothing() {
        let pool = vec![socket(1, None, 0), socket(2, Some(&[]), 0)];
        assert!(capable_by_load(pool, "vllm", NOW_MS).is_empty());
    }

    #[test]
    fn no_capable_socket_yields_empty() {
        let pool = vec![socket(1, Some(&["gradio"]), 0)];
        assert!(capable_by_load(pool, "vllm", NOW_MS).is_empty());
    }

    #[test]
    fn sort_by_load_keeps_every_socket() {
        let pool = vec![socket(2, None, 3), socket(1, Some(&["vllm"]), 0)];
        assert_eq!(conns(&sort_by_load(pool)), vec![1, 2]);
    }

    fn heard(age_ms: u64, socket: PoolSocket<()>) -> PoolSocket<()> {
        PoolSocket {
            last_heartbeat_ms: Some(NOW_MS - age_ms),
            ..socket
        }
    }

    #[test]
    fn silent_sockets_are_tried_after_busier_live_ones() {
        let vllm: Option<&[&str]> = Some(&["vllm"]);
        let pool = vec![
            heard(SILENT_AFTER_MS + 1, socket(1, vllm, 0)),
            heard(SILENT_AFTER_MS, socket(2, vllm, 5)),
            socket(3, vllm, 4),
        ];
        assert_eq!(conns(&capable_by_load(pool, "vllm", NOW_MS)), vec![3, 2, 1]);
    }

    #[test]
    fn readiness_reports_the_socket_that_would_be_picked() {
        let vllm: Option<&[&str]> = Some(&["vllm"]);
        let of = |pool| readiness(pool, "vllm", NOW_MS);
        assert_eq!(of(vec![]), Readiness::Offline);
        assert_eq!(
            of(vec![socket(1, Some(&["gradio"]), 0)]),
            Readiness::NoCapableSocket
        );
        assert_eq!(
            of(vec![socket(1, vllm, 3), socket(2, vllm, 1)]),
            Readiness::Ready { active_streams: 1 }
        );
        assert_eq!(
            of(vec![heard(SILENT_AFTER_MS + 1, socket(1, vllm, 2))]),
            Readiness::Silent { active_streams: 2 }
        );
    }

    #[test]
    fn readiness_orders_best_first() {
        let best_first = [
            Readiness::Ready { active_streams: 0 },
            Readiness::Ready { active_streams: 9 },
            Readiness::Silent { active_streams: 0 },
            Readiness::NoCapableSocket,
            Readiness::Offline,
        ];
        assert!(best_first.is_sorted());
    }
}

# Architecture

```
 public request              ┌──────────┐   route lookup   ┌────────────────────────┐
 jupyter.example.com    ───▶ │  Worker  │ ───────────────▶ │  TunnelSession (DO)    │
 or example.com/jupyter      │ router + │                  │  · pool of client WS   │
                             │  admin   │ ◀─────────────── │  · load-balances       │
                             └────┬─────┘                  │  · request log (SQLite)│
                                  │                        └────────────┬───────────┘
                              ┌───▼────┐                                │
                              │   D1   │ clients, routes,       wss (control WS)
                              │registry│ token hashes                   │
                              └────────┘                   ┌────────────▼───────────┐
                                                           │  tunnel-client (Rust)  │
                                                           │  targets: jupyter=8888 │
                                                           └────────────┬───────────┘
                                                               localhost:8888, ...
```

1. The **client binary** opens one outbound WebSocket to its Durable Object and
   authenticates with a token. The connection survives NAT because it is outbound.
2. A **public request** hits the Worker, which resolves the host/path to the clients
   serving it and forwards it to the Durable Object of one of them.
3. The **Durable Object** multiplexes the request over the WebSocket to the binary, which
   replays it against the right `localhost:PORT` and streams the response back.

Multiple binaries sharing one token form a **pool**. Each request goes to the pool socket
with the fewest in-flight streams, so a long-lived SSE or WebSocket stream weighs against
the socket carrying it. When a socket dies, only its own in-flight requests fail
(immediately, instead of timing out), and a reboot self-heals: the dead connection drops
and the fresh one joins, with no URL change.

## Heterogeneous pool

The sockets in a pool need not be interchangeable. Each control socket declares its
**advertised targets** in its Hello, and a request for a target reaches only a **capable
socket**, one whose advertised targets contain that name, least loaded first. A non-empty
pool where nothing advertises the target answers `502 no capable socket for target`, which
is distinct from the `502 tunnel offline` an empty pool returns.

- One run is narrowed to a subset of the configured targets with `--targets a,b` or
  `TUNNEL_TARGETS=a,b`; the flag wins, and the subset is taken from the config's `[targets]`
  allowlist, so an unknown name or an empty result is a startup error.
- A socket's advertised set is fixed for its lifetime: restart the binary to change it.
- The edge still learns names only. Ports live in each binary's own config.

## Route groups

Clients with **separate tokens** can serve the same path or subdomain: give each one a route
with the same matcher. Those routes form a **route group**. Each route keeps its own target
name, and disabling or deleting one client leaves the others serving.

For a group of two or more, the Worker asks every client's Durable Object how ready it is
before each request, then tries the clients in this order: least loaded first, then those
whose sockets have all gone silent, then those with no capable socket, then those offline.
Ties are broken at random, so an idle group still spreads its traffic. A matcher served by a
single client skips this extra round trip.

There is no session affinity, in a group or in a pool. Servers that share a matcher must be
interchangeable for every request: an app that keeps logins or uploads in local memory needs
shared storage behind it.

## Failover

A request moves to the next socket, and then to the next client in the group, only while it
is **undelivered**, meaning it provably reached no target:

| What happened | Result |
| --- | --- |
| Client offline, or not advertising the target | next client |
| Binary connected, but the local app refuses connections | next socket, then next client |
| Server lost power or network without closing its socket | tried last, once its heartbeat has been missing for 25 seconds |
| Socket or app dies after receiving the request | `502`, not repeated |
| No response head within 30 seconds | `504`, not repeated |

The last two are never repeated because the app may already have acted on the request, and
running a `POST` twice is worse than reporting an error. Until a vanished server's heartbeat
is overdue, requests sent to it end in that `504`. When every client fails, the caller sees
the error of the readiest one.

Heartbeats are text messages the binary sends every 10 seconds. The runtime answers them
without waking a hibernated Durable Object. Binaries that predate heartbeats still share
traffic and fail over when they disconnect, but a refused local connection or a vanished
server only triggers failover once that server's binary is updated.

A public WebSocket upgrade is answered only after the local app has accepted it, so it fails
over the same way, and an app that refuses the upgrade surfaces as a `502`.

## Wire protocol

The wire protocol lives in the `tunnel-protocol` crate (serde frames encoded with postcard)
and is shared by both the Worker and the client.

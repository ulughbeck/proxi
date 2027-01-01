# A — keep BoundServer and a custom PipeLane. B — agree on per-lane packages.

I ran one integrated Blood 0.0.29 process on macOS arm64.
The bundled static libraries are for this host. replay.log includes check, build, two passing tests and both mock suites.
Front returns Outcome.Pipe from BodyPlan.Buffer immediately. enqueue hands off to two scoped PoolTasks workers
through 128-slot job/result channels. Opus's Chat→Claude translation creates an owned request. ServerHandle.wake
returns control to the reactor. It drives nonblocking TCP, patched BoringSSL memory BIOs, Node profile with verified
localhost and ephemeral CA, pkg/http head/chunk/SSE decoders, pure Turn and transformed, indexed JSON events.
The peer checked HTTP/1.1 ALPN, POST target, model, max_tokens and translated text. No TLS bypass or remote traffic.

- 429 and 200/start/error both retried at listener B without exposing A's head or held data. A split event arrived
  while the peer was gated before its next event. Two requests reused A's TLS connection (client port 63550).
- 350 ms first-content budget after head → B success at 362.51 ms. Both stalled → 504. The 8 s head budget is separate.
- Closing during held start and during silent streaming produced upstream EOF in 1.592 and 0.544 ms respectively.
- Unread downstream stalled the sender at 208/8192 writes of 8 KiB for 250 ms. Another request succeeded.
  Reading 2 MB restored credit and the sender reached 536. Each drive reads ≤16 KiB and writes ≤4×16 KiB plaintext.

80 events/stream, 50 ms cadence in 16 staggered groups after warmup. Concurrently 32 exact 1 MiB POSTs, one per
120 ms, verified by a separate mock process. Client checked every index. All percentiles are milliseconds, p50/p99.

|Streams|Gaps|Source gap|Received gap|Send→receive|1 MiB roundtrip|Gateway CPU / steady wall|Peak RSS|Total|
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
|256|20224|50.001/52.823|50.008/55.134|0.579/4.022|10.549/21.018|0.80/4.111 s (19.5% core)|21.20 MiB|4.624 s|
|1024|80896|50.003/52.577|50.011/56.649|0.989/5.422|7.790/16.752|1.73/4.137 s (41.8% core)|31.66 MiB|4.963 s|

CPU from gateway ps time deltas, lifetime peak RSS via wait4. Earlier 256.log and 1024.log give received p99
54.396 and 51.572 ms. These short loopback observations establish feasibility only. Rust and Linux comparisons remain.

## Freeze this streaming interface (proposed package split of the working single-package spike)

~~~blood
// namespace net. Headers are ordered pairs with duplicates. Request contains resolved hops and the original authority.
@derive(Copy)
pub struct Ticket { request: u64, attempt: u64 }
pub struct Request { profile: Profile, hops: Vec<Hop>, authority: str, method: str, target: str,
                     headers: Headers, body: Vec<u8>, deadline_ns: u64 }
pub enum Event { Head(u16, Headers), Data(Vec<u8>), End, Fault(contract.Error) }
pub struct Delivery { id: Ticket, event: Event }
pub service Transport {
    fn open(mut poll: std.sys.Poller, id: Ticket, move req: Request, now_ns: u64) fails { contract.Error };
    fn step(mut poll: std.sys.Poller, ready: [std.sys.PollEvent], now_ns: u64, mut out: Vec<Delivery>) -> bool;
    fn refill(mut poll: std.sys.Poller, id: Ticket) fails { contract.Error };
    fn cancel(mut poll: std.sys.Poller, id: Ticket);
    fn next_deadline_ns() -> Option<u64>;
    fn close(mut poll: std.sys.Poller);
}
pub layer Transport.Live(cfg: Config): Transport needs { std.sys.Net, std.sys.Poll }
// namespace gateway
pub layer PipeLane.Gateway(jobs: std.sync.Channel<Job>, results: std.sync.Channel<Plan>): http.PipeLane needs { net.Transport }
pub fn Turn.step(mut t: Turn, move input: Input, now: Instant, mut out: Vec<Action>)
~~~

Live owns private Boring bindings, roots loaded at startup, linear sockets, TLS, HTTP framing and pool. One instance per
reactor. Open grants one delivery. Head/Data spend credit. End/Fault retire the ticket. step returns true for immediate
work. Refill after consuming a held head or partial SSE, then only on downstream credit once emitting. H2 must withhold
stream credit while continuing connection traffic. Ticket survives across poll batches, attempt changes on retry.
Gateway owns the actual http.PipeLane ABI (pkg/http/server/pipe.blood:75–119). Exchange returns a ClientRequest envelope
with bytes and FlightId. Keep credentials out of that envelope. Reject saturation before dispatch. Match ConnId and
request_id before removing pending work. Both cancel and finish_conn invalidate late results. release_reactor closes
transport before poll teardown. Merge Turn, worker and transport deadlines, including queued work as Some(0).

## Corrections and remaining risks

- Avoid BodyPlan.Worker for streams. A worker can enqueue after FIN and pipelined requests are discarded
  (pkg/http/server/worker.blood:84–96). Bound queued bytes as well as job count. A running translation can outlive cancellation.
- Pin the private poll convention (server/reactor.blood:588), bit 63 set, generation 1..0x7ffffffd. Guard upgrades by tests.
  Split expanded output into bounded slices before Chunk (64 KiB high water, 256 KiB queue). OpenFailed emits status alone.
  Use OpenedHead plus Chunk for error bodies. Test framing parity since the pipe emits chunked H1.1.
- The spike handles chunked H1, retries any non-200 and pools clean primary EOF only. Port exact classification and
  bootstrap rules. Test stale reuse, TLS shutdown, proxies, H2, WS integration, encodings and malformed input separately.

## C — worker traps

traps/plain with fork and join_ok exited 101 on division by zero. traps/lib compiled as a Blood staticlib with
--rt-prefix fence_rt. A Blood PoolTasks worker called its @export via extern service between thread_enter and thread_leave.
For divisors 2, 0, 3 the same worker returned 21, 0, 14 with immediate last_trap_code values 0, 2, 0. Host exited 0.
Reserve this boundary for high-risk pure transforms if cross-host tests justify it. Use bounded caller-owned bytes,
discard partial output on trap, hold no locks or external resources across calls. Native faults and reactor traps remain
process-wide risks. Keep checked parsing, fuzzing and supervised restart even with this boundary.

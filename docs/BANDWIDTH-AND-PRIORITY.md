# Bandwidth and Priority

How VoltGet shares bandwidth between downloads, and how priority decides
both which download starts and how much of a shared limit it gets. The
code is in `crates/voltget-core/src/limiter/` (`mod.rs`, `policy.rs`) and
`crates/voltget-app-api/src/power.rs`.

## Levels

Every received byte is charged, in order, to:

| Level | Kind | Scope |
|---|---|---|
| Per-download limit | Hard cap (`Level::Cap`, a plain token bucket) | That download only |
| Queue limit | Shared budget (`Level::Shared`) | Downloads in that queue |
| Global download limit | Shared budget | Every download |

A byte leaves only when every level has granted it, so the effective rate
of a download is the tightest level. Priority only decides how a *shared*
budget is split; it never lifts a download above its own cap, its queue's
limit or the global limit.

Upload has one level today: the global upload budget. Nothing in HTTP
uploads, so nothing charges it yet.

## Directions

`Direction::Download` and `Direction::Upload` are separate budgets
(`TrafficPolicy`). A byte charged to one never touches the other.

- Global download limit: `settings.global_limit_bps`, as before, set by
  `set_global_limit`.
- Global upload limit: `settings.global_upload_limit_bps`, default
  unlimited, set by `set_global_upload_limit`.

## Byte accounting API

Protocol-neutral; nothing in it knows about HTTP or BitTorrent.

```rust
// One per job; its clones share the weight.
let flow = Flow::new(job_id, Priority::Normal);
// What the job charges: download and upload levels (built inside the
// app API by `traffic_for`, crate-private until a second engine needs it).
let traffic: JobTraffic = core.traffic_for(id, &own_cap).await;
traffic.charge(Direction::Download, bytes).await;  // waits for the grant
flow.set_priority(Priority::High);                 // applies at the next grant
```

HTTP (segmented, single-stream, every network link), proxied transfers and
media/HLS all charge `JobTraffic::download` through `rates_for`. A future
engine charges the same way with its own job id, its direction and its
byte counts. It gets its job's share, whatever the number of connections
or peers it runs.

## Priority

`Priority { Low, Normal, High }`, default Normal, stored on the download
request and persisted with it. Downloads saved before this phase have no
field and load as Normal.

It does two things and nothing else:

1. **Start order.** Within a running queue, the free slots go to waiting
   downloads by priority, then queue order. The queue's max-active count
   still applies. A stopped queue starts nothing, and a manual Start
   doesn't bypass it. Download Later is unchanged. (`Queues::to_start`)
2. **Bandwidth share under contention.** See below.

It does not change connection counts or Volt Boost, which stays an
independent per-download controller.

A change goes through one Core command, `set_download_priority`, from every
surface: context menu (multi-select), the Downloads menu, Properties, and
Add Download (Advanced). It applies live, with no restart and no state
change. A waiting download moves in its queue. A running one's share
changes at its next grant.

## Weighted sharing: the algorithm

Start-time fair queuing (Goyal, Vin, Cheng, 1996) over a token bucket, per
shared budget. Weights: High 4, Normal 2, Low 1.

- Each job has a FIFO of waiting requests. Every request is a slice of at
  most `rate / 10`, clamped to 4 KiB–1 MiB.
- A request of `L` bytes from a job of weight `w` gets a start tag
  `S = max(V, F_prev)` and a finish tag `F = S + L / w`.
- When the bucket holds enough tokens, the waiting request with the
  smallest start tag is served, and `V` becomes its start tag.
- The bucket bursts to at most `rate / 4` (never less than one slice).
- A cancelled request is withdrawn (a drop guard), so a cancelled or paused
  job holds nothing.
- A weight change re-tags that job's waiting requests, keeping the first
  one's start.

### Properties, and why they hold

- **Work-conserving.** Only jobs with requests waiting are considered. If
  one job is waiting, it is served whenever the tokens allow, so an idle or
  capped job's share goes to the others at once. One job alone gets the
  whole budget.
- **Weighted fairness.** For two jobs *i*, *j* continuously waiting over
  any interval, SFQ bounds the difference in normalised service:
  `|W_i/w_i − W_j/w_j| ≤ L_max/w_i + L_max/w_j`. With `L_max` at most one
  slice, served bytes tend to the ratio 4:2:1. Measured at 700 KiB/s with
  High, Normal and Low all backlogged: 400 / 200 / 100 KiB/s.
- **No starvation.** Every job's weight is ≥ 1. A Low request with start
  tag `S` is served once `V` reaches `S`. Before then, each other job can
  be served at most about `w_j · (S − V) + L_max` bytes, a finite amount.
  So a Low request waits a bounded time, roughly `Σ w / w_low` slices at
  worst. Low always progresses.
- **Per job, not per connection.** The queue is keyed by the job's id, and
  all its workers and links share one `Flow`. Sixteen connections queue as
  one job, and so do two network links. Multi-WAN gets one allocation per
  job and no per-interface quota.
- **Fast rebalancing.** Start, pause, resume, completion, cancel, stall and
  priority change all take effect at the next grant. A stalled job asks for
  nothing, so it gets nothing.

## Queue limits and hard caps

- A queue's limit is its own shared budget, inside the global one. Its
  jobs split it by priority and also compete globally.
- A per-download limit is charged first, as a hard cap. A High download
  capped below its share takes only its cap, and the rest goes to others.

## Proxy

Proxied transfers go through the same `rates_for` and are charged the same
way. The limiter never chooses a route, so a limit or a priority never
bypasses the configured proxy. Covered by
`priority_and_the_global_cap_hold_through_a_proxy`.

## Media / HLS

Media sessions use `session_cfg.rate = rates_for(...)`, which is the same
download levels and the same flow, so they share by priority too. This was
verified by code audit. There is no dedicated media priority test.

## UI decisions

- The status-bar "Speed: Unlimited" menu is unchanged and sets the global
  **download** limit.
- There is **no upload control or upload figure** anywhere in the UI.
  Nothing uploads yet, and a control with nothing behind it would mislead.
  The upload budget exists in the Core, the settings and the IPC
  (`set_global_upload_limit`), and is tested there. The UI adds a control
  when an upload-capable engine lands. A frontend test asserts that no
  "upload" text appears.
- Priority column: optional, hidden by default, sorted High > Normal > Low.
- The Progress window shows no priority, to keep it uncluttered.

## Migration and contract

Additive only; the contract stays at version 3.

- Old stores load with every download at Normal.
- The global download limit is kept.
- The upload limit loads as unlimited.
- `set_interface_policy` was removed from the IPC. It had no caller, and
  the Core method stays for Core use only.

Covered by `priority_and_the_upload_limit_are_additive_to_the_frozen_contract`,
`priority_and_both_limits_survive_a_restart` and `settings_round_trip` (shell).

## The `the_global_limit_holds_across_downloads` flake

**Classification: C, cancelled-range overlap.** It was not a client ceiling
violation.

- **Symptom.** The test asserted that the test server never saw more than 3
  concurrent responses under a global connection limit of 3. It failed in
  about 9 of 80 runs under load.
- **Cause.** The server counted a response as active until its body was
  dropped. When the client cancels or steals a range, it drops the
  connection. The throttled server only notices on its next write, 0.1–1 ms
  later. The client's replacement request arrived inside that window. The
  server then briefly counted 4 responses while only 3 were flowing.
- **Evidence.**
  - Client permits, sampled every 0.2 ms, never exceeded 3.
  - The per-response lifetimes recorded in every failing run showed the
    fourth "response" was an abandoned body past its last write.
- **Fix.** The invariant measured the wrong thing, so it was replaced. The
  test server now records each response's lifetime: creation, last write,
  bytes requested and sent. `peak_flowing()` counts a body as flowing until
  its last write if it was abandoned, or until it was dropped if it
  completed. The test asserts `2 ≤ peak_flowing ≤ 3`. No tolerance was
  raised.
- **Proof it still catches violations.** Granting one extra client permit
  makes it fail with "4 responses flowing". It passed 36 of 36 runs under
  the same load.

## Cost

Measured with `policy_cost` in release, on 4 runtime threads with 1 KiB
charges, so the scheduler rather than the rate is the bound:

| Load | Grants/s | Per grant |
|---|---|---|
| Unlimited (no limit set) | — | 11 ns |
| 1 job × 16 workers | 1.09 M | ~0.9 µs |
| 10 jobs × 16 workers | 0.82 M | ~1.2 µs |
| 100 jobs × 2 workers | 0.70 M | ~1.4 µs |
| Old single FIFO bucket, 160 workers | 2.30 M | ~0.4 µs |

Real transfers charge 16–64 KiB slices. At 1 Gbit/s that is about 2,000
grants/s, or roughly 0.3 % of one core.

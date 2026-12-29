# Queues, the scheduler and automation

How VoltGet decides which downloads run, when the schedule acts, and what
happens when everything has finished. The Core (`voltget-app-api`) owns the
decisions; the desktop shell owns what only Windows can do (power actions,
keep-awake, wake timers).

## How many downloads run

Two limits apply to every download that wants to transfer:

| Limit | Where | Default | Range |
|---|---|---|---|
| Its queue's **Simultaneous downloads** | Queue Manager; Options › Downloads for Main | 4 | 1–16 |
| **Downloads at once, all queues** | Options › Downloads | 8 | 1–64, or no limit |

A queue never runs more than its own limit, and all queues together never run
more than the global one: three queues of four do not become twelve
transfers. When the global limit holds a download back, its status says so
(`global_limit`: "VoltGet is already running as many downloads at once as it
may") rather than "queue full".

When the global limit is the constraint, the planner (`QueueBook::to_start_capped`)
chooses:

1. higher priority first, across queues;
2. at equal priority the queues **take turns** — each queue's first
   candidate, then each queue's second — so a long queue cannot take every
   slot from a short one;
3. within a queue, its own order.

These are *downloads*, not connections. Connections per download are Volt
Boost's business (see [VOLT-BOOST.md](VOLT-BOOST.md)).

## Why a download waits (Smart Queue Policy)

A download the user wants to run that is not running is **Queued with a
reason**, never Failed. What the row shows, first match wins:

| Reason (`WaitReason`) | Row | Until |
|---|---|---|
| `user` | held for the user's decision (a plain-HTTP warning) | the user decides |
| `credentials` | the site or the proxy refused the login | a login is saved or changed, or Retry |
| `offline` | Windows reports no network | the network is back |
| `quota` | a data quota that covers it is used up | its reset (`waiting_until_unix_ms`) or an allowance |
| `scheduled` | its queue is stopped and a Start rule opens it | the rule's time (`waiting_until_unix_ms`) |
| `queue_stopped` | its queue is stopped, and nothing will start it | the user starts the queue |
| `retrying` | a failure that may pass | the retry's time |
| `global_limit` / `queue_full` | VoltGet's or its queue's limit on downloads at once | a slot frees |

They do not fight each other: a retry that falls due while a quota is used
up does not start and spends no attempt — it waits for the quota; a stopped
queue keeps a download's retry state and honours it when it starts again; a
quota is checked before any slot is handed out, so a held download never
takes a slot from one that could run. See `docs/QUOTAS.md` and
`docs/WATCH.md`.

## The schedule

A rule does one thing to one queue at a time of day:

| Action | What it does |
|---|---|
| **Start queue** | Lets the queue run, and starts its queued *and paused* downloads (as the Start button does). |
| **Stop queue** | Closes the queue; what was transferring goes back to waiting in it. |
| **Pause downloads** | Pauses the queue's running and waiting downloads. The queue stays open: a download added later still starts. |
| **Resume downloads** | Resumes the queue's paused downloads. A stopped queue keeps them waiting until it starts. |

A rule repeats **weekly** on chosen days, or happens **once** on a date. A
one-time rule switches itself off after it runs and stays in the list, so it
is visible that it ran. Its next run is shown however far away it is.

Timing rules (`schedule.rs`):

* Missed rules catch up once, within 24 hours: VoltGet closed through 01:00
  (start) and 02:00 (stop) applies only the stop when it next runs. An event
  is never applied twice.
* Daylight saving: a time that does not exist that day (the spring gap) runs
  at the first valid minute after it; a time that happens twice (autumn) runs
  once.
* Rules survive restarts; a tampered or invalid rule is dropped on load
  rather than trusted.

## When all downloads finish

Scheduler › **When all downloads finish**: do nothing, close VoltGet, sleep,
hibernate, shut down, or start a program.

* **Armed for one run.** It happens once, then resets to "do nothing". It is
  held in memory only, never saved, so a restart can never carry an old
  "shut down" forward.
* **"Finished"** means: nothing transferring, starting, waiting to start,
  being extracted or being scanned — and at least one download completed
  since it was armed (so arming it on an idle list does nothing at once).
  Paused and failed downloads do not hold it back.
* **Known gap (MP3 Phase L).** "Being extracted or being scanned" is read
  from what is *in flight* (`power.rs`, `check_all_finished`). A scan queued
  behind another download's, an extraction wanted and waiting for its scan
  or a slot, and a cloud export waiting, uploading or due to retry are not
  counted, and nothing is in flight in the moment between one step ending
  and the next starting — so a shutdown can come while a finished
  download's own pipeline still has work queued. `queues::post_download_pending`
  says what a download still has coming, without the user (an export whose
  account must be reconnected, a password question, anything failed or
  cancelled does not count, or the action would never come); wiring it into
  `check_all_finished` is an integration request.
* **A countdown first.** The shell shows the main window with a one-minute
  countdown: **Cancel** (focused; also Escape) or **Do it now**. The timer
  runs in the shell, so a hidden or throttled window cannot stretch it.
* **Shut down** asks Windows to shut down normally (`ExitWindowsEx`, not
  forced: an app with unsaved work may still ask), then closes VoltGet
  cleanly. **Sleep** and **Hibernate** use `SetSuspendState`; hibernate fails
  honestly if hibernation is turned off. All three enable only
  `SeShutdownPrivilege`, and report failure instead of pretending.
* **Start a program** takes an `.exe` by its full path and a list of
  arguments (one per line in the UI). It is started with
  `Command::new(path).args(args)` — never `cmd /C`, PowerShell or any shell,
  and never joined into one command line. The Core validates it when armed
  (absolute path, `.exe`, exists, at most 32 arguments of at most 1024
  characters, no NUL); the shell checks the file again before starting it.

## Keeping awake and waking up

Options › Downloads › Power:

* **Keep the PC awake while downloads run** (on by default):
  `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` from a
  dedicated thread while any download is active, released when none is or
  when VoltGet closes. It does not keep the display on, and Windows may still
  sleep when the lid closes or the power button is pressed.
* **Wake the PC for scheduled starts** (off by default): one waitable timer,
  set with resume for the next enabled Start or Resume rule
  (`Schedule::next_wake`); Stop and Pause never wake the PC. Windows honours
  it only if "Allow wake timers" is on in the power plan, and not every PC
  supports it — the setting says so. The timer is re-set as rules change.

Both are re-evaluated every 10 seconds.

## Tests

* Core unit: `queues::a_global_limit_holds_the_rest_and_queues_take_turns`,
  `queues::a_finished_download_is_settled_only_when_its_pipeline_has_nothing_left_on_its_own`,
  `schedule::a_one_time_rule_fires_once_on_its_date_and_switches_off`,
  `schedule::pause_and_stop_are_not_wakes`, DST and catch-up tests,
  `dto::the_global_cap_and_completion_action_read_and_write`.
* Core integration (`tests/power.rs`): `the_global_limit_caps_every_queue_together`,
  `scheduled_pause_and_one_time_resume`,
  `the_completion_action_fires_once_when_everything_has_finished` (validation,
  once only, disarmed, never across a restart).
* Shell: `automation::tests` (countdown happens once; cancelled and replaced
  countdowns never fire; a program is started as argv, only an `.exe` by
  full path, a `.bat` refused).
* Renderer: `test/automation.test.tsx`.

The power actions themselves (sleep, hibernate, shut down) are never invoked
by tests; they are the Win32 calls above, behind the `Executor` seam.

## Download speed by time of day (ENG-027)

`limit_schedule` is a download speed limit on the same schedule rules as the
alternative torrent speed (days, local times, windows past midnight,
daylight saving, a switch by hand that holds until the next boundary). While
it applies, its limit (or "no limit") replaces the global download limit for
HTTP downloads, and for torrents unless their own alternative speed applies.
It is applied through the same per-second cap balance as the global limit,
so running downloads keep to it from their next read; the scheduler applies
a boundary on its 15-second tick.

## When a queue or a download finishes (ENG-069)

Besides the action for when everything has finished, an action can be armed
for one queue (`set_queue_completion_action`) or for one download
(`set_download_completion_action`). A queue's action is due once nothing of
that queue is transferring, waiting to, being checked, extracted or
exported, and something of it finished since it was armed; a download's when
that download and its scan, extraction and exports are done. The Core sends
`CompletionDue` and the shell runs the same 60-second countdown. Like the
global action, these are never kept across a restart, and deleting a queue
disarms its action.

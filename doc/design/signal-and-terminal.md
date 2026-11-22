# Signal handling & terminal cleanup

The TUI puts the terminal into raw mode on an alternate screen. Any path
that ends the program — clean exit, signal, or panic — must put it back, or
the user is left with no echo, no cursor, and no working line editor.
Three pieces cooperate to make that bulletproof: the terminal guard, the
signal handler, and a panic hook. All three come from the shared
[`minitui`](https://github.com/Ukko-Ylijumala/minitui-rs) crate, which was
merged from this app's own copies (and those of its sibling TUIs); `main`
only wires them to the quit path.

## `TerminalGuard` (RAII)

`minitui::TerminalGuard`, re-exported as `ui::TerminalGuard`. Built once in
`run()` (`src/main.rs`), after the signal handler:

```text
TerminalGuard::builder()
    .on_panic(|_| quit_app())     // app.execute(Command::Quit)
    .panic_prefix(APP_PANIC)      // "Application panic: <info>"
    .build()
  ↓ panic hook installed          ── the hook FIRST
  ↓ enable_raw_mode()
  ↓ EnterAlternateScreen, Hide
  ↓ return the guard (guard.term is the ratatui Terminal)

Drop for TerminalGuard
  ↓ restore_terminal()            ── undoes exactly the steps that happened
```

The panic hook is installed **before** raw mode is enabled, so a panic
during initialization still gets cleanup; and every setup step that
succeeded is undone if a later one fails, so a failed start never strands
the shell in raw mode. Teardown is idempotent (the panic hook and the
unwinding `Drop` don't both undo it). Cleanup on drop is automatic for
normal exit; `run()` explicitly `drop(guard)`s before printing the final
stats so the post-TUI output appears on the normal terminal.

## The signal handler

`minitui::SignalHandler` runs a listener thread (via `signal-hook`) for
`SIGINT`, `SIGTERM`, `SIGHUP` and `SIGQUIT`. It is installed *before* the
guard, so from then on a signal can't strand the terminal:

```text
SignalHandler::builder()
    .on_signal(|sig| { signalled.set(sig); quit_app(); })
    .install()
```

The callback runs the same quit path as the `q` key: `AppState::quit` sets
the quit flag *and* cancels `AppState::shutdown`, so the render loop and
every (sleeping) `ping_loop` wake immediately. Cleanup then runs through
the normal exit path: the `TerminalGuard` drops (restoring the terminal),
ping tasks join, the final stats print, and `main` shuts the runtime down
with a short grace period so an in-flight blocking probe can't keep the
process alive (see [concurrency](concurrency.md#shutdown-and-blocking-work)).
Which signal it was is remembered (`signalled`) and said on stderr once the
terminal is back — printed any earlier it would land on the alternate
screen.

A **second** signal while that shutdown is still under way restores the
terminal and terminates the process by the signal's default action: a
shutdown that hangs can be ended without `kill -9`.

The render loop still has a `true = app.is_quitting_async()` branch, and
`run()` cancels the token once more after the loop: both are fallbacks for
anything that might raise only the flag, costing nothing otherwise.

`SIGQUIT` normally cores; here we just treat it like a graceful quit.
`SIGHUP` (a dropped SSH session) takes the quit path too. `SIGKILL` cannot
be caught — the README's `tput reset` note is the user-facing recovery.

## Why the keyboard handler also catches Ctrl-C

Raw mode turns off the terminal's own signal keys, so Ctrl-C arrives as a
key event, not as `SIGINT`. `key_event_poll` therefore has an explicit
`is_ctrl_c(key) => Command::Quit` arm (`src/ui/keyboard.rs`), first in the
match so it works over every overlay.

If the signal *does* arrive (e.g. from `kill -INT` from another terminal),
the signal handler takes it. Both paths converge on the same quit flag.

## Panic hook

minitui's hook restores the terminal and then reports the panic as
`Application panic: <info>` on stderr — after the alternate screen is
gone, so the message lands on the real terminal.

Before that it runs the quit path (the `on_panic` callback, i.e.
`app.execute(Command::Quit)`). A panic in a ping task, the keyboard thread
or a blocking task doesn't end the process, but the hook has already torn
the terminal down — without quitting, the app would keep drawing onto the
normal screen. The shutdown path then tolerates a panicked keyboard thread
(`join()` error is reported, not re-panicked) so the final stats still
print.

## Printing while the TUI is up

`minitui::tui_active()` says whether the terminal is ours at the moment
(it is true from the instant setup starts). The log buffer consults it for
its stderr echo (see [logging](logging.md)), and `minitui::eprintln_safe`
/ this crate's `eprintln_nomangle!` macro print only while it is false, so
nothing smears the alternate screen during runtime.

## Failed frames

A frame that fails to reach the terminal doesn't end the run: `draw_frame`
(`src/main.rs`) hands each `draw` result to a `minitui::DrawErrors`, which
counts the failures and yields a report for the first one, every 30th
after it and the recovery; the report goes to the log. The pings go on
and the next frame tries again. Only after `DRAW_GIVE_UP` (40) failed
frames in a row — a terminal that is gone for good — does the loop end,
and `run()` returns the error once everything is cleaned up.

## When there is no terminal left to print on

After a `SIGHUP`, or when drawing was given up on, the shutdown still runs
in full (ping tasks joined), but nothing is printed on the way out: no
signal line, no final stats. Nobody would read them, and `println!` /
`eprintln!` panic on a stream that is gone.

The keyboard thread is not joined unconditionally either. On a hung-up tty
crossterm's `poll` never returns (it spins on the dead descriptor), so the
thread never gets to see the quit flag and a plain `join()` would hang the
shutdown for good with a core burning. The thread reports over a channel
when it is done; `run()` waits `KEV_JOIN_GRACE` (500 ms) for that and
leaves the thread behind otherwise — it ends with the process.

## `tput reset` as last resort

If the program is killed with `SIGKILL`, or crashes in a way that
bypasses the panic hook (e.g. an abort from FFI), the terminal will be
left in raw mode with the cursor hidden. The README documents the
recovery: type `tput reset` blindly into the terminal. There's no way to
do better here — a process that can't run code can't undo its terminal
state.

## File map

- `src/main.rs` (`run`) — wiring of the signal handler and the guard, the
  explicit `drop(guard)` before the final stats, `draw_frame`, `signal_msg`.
- `src/ui/keyboard.rs` — the Ctrl-C arm.
- `src/ui/mod.rs` — the `TerminalGuard` re-export.
- minitui: `terminal.rs` (guard, panic hook, `tui_active`), `signals.rs`,
  `events.rs` (`DrawErrors`, `next_event`, `is_ctrl_c`).

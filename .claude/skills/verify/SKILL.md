---
name: verify
description: Prove a change works and collect the evidence a pull request needs. Use before opening or updating any pull request.
---

# Prove a change

"It should work" is not evidence. Evidence is a command and what it printed.

1. **Show the test fails without the change.** Run the new test against the
   code as it was; for new code, break the code instead, with
   `cargo xtask mutate --file <path>` (add `--test "<cargo test arguments>"`
   when the tests are not the package's own, `--lines <a>-<b>` for the new
   lines), not a script of your own: it works in a copy, so the working
   tree is never left broken. Keep the output. It cannot drop one condition
   of several, remove a call or a `match` arm, narrow a range, swap
   arguments or change `&`, `|`, `^` or `%`; make those breaks by hand, in a
   scratch copy, never in the working tree. It does not run doc tests, and
   code no test build compiles always comes back as not noticed.
   *Check:* the failure is the one the change is meant to fix, not a
   compile error or a typo; for a mutation run, every change it lists as
   NOT NOTICED is either covered by a new test or named in the pull
   request with the reason it stays, and each "noticed by X" where X does
   not run the changed code has had a second look.

2. **Show it passes with the change.**
   *Check:* the same test, the same command, now passing.

3. **Run everything.** `cargo xtask check`.
   *Check:* its last line, the verdict, is `check passed`. Keep the output
   in a file: each step's result, every line of it, starts with `check: `,
   spread through the tools' own output, so pick them out with
   `grep '^check' <file>`. That also shows the verdict `check passed` or
   `check FAILED at <step>`, but not the not-run verdict in the table
   below, which does not start with `check`: read the last line for that.

4. **List what the change adds to the system.** New `unsafe` blocks, system
   calls, message interfaces, components trusted to share memory with the
   core, dependencies.
   *Check:* you counted from the diff, not from memory.

5. **Write the evidence section.** Commands and output for steps 1 to 3, the
   list from step 4, and a plain statement of anything not run.
   *Check:* someone who has not seen the session could repeat each command.

6. **After the pull request is open, wait for its checks:**
   `cargo xtask pr-wait`. Do not check repeatedly by hand.
   *Check:* it printed every check's result, and for a failure, the end of
   the failing step's log.

## When a step fails

| Situation | Do this |
|---|---|
| The new test passes without the change | The test proves nothing. Rewrite it |
| QEMU is not installed | Every other step still runs. The line `check: boot test: NOT RUN: ...` says where it looked, the last line is `boot test NOT RUN: QEMU is not installed`, and the exit code is 3. Say the boot test did not run locally. The pull request check will run it, and there a missing QEMU is a failure, because it sets `BISMUTH_REQUIRE_QEMU`, which any value but empty and `0` sets |
| A check fails only on the code host | Read that job's log for the failing step. Do not rerun and hope |
| A test passes sometimes | Treat it as a bug. Find the cause or delete the test |
| `cargo xtask mutate` stops before mutating | The tests fail or do not build with the code unchanged, in its copy. Fix that first; the log it names is in `target/mutate/repo/target` |
| `cargo xtask mutate` stops: the copy no longer builds unchanged | Something in the copy breaks from one build to the next, such as a build script. The first lines of the error are in its message; fix that, then run again |
| `cargo xtask mutate` is not started: another run holds the lock | Wait for that run to end. A lock left by a killed run is taken over on its own; only a lock that names no run needs removing by hand |
| `cargo xtask mutate` refuses a link | Remove the link it names (under `target/mutate`), then run again |

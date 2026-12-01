# Working on Bismuth

Bismuth is an original operating system written in Rust.

Read these first, in this order:

1. [docs/map.md](docs/map.md): what exists and where.
2. [docs/decisions.md](docs/decisions.md): what has been decided and why.
3. [docs/workflow.md](docs/workflow.md): the path a task takes.
4. [docs/testing.md](docs/testing.md): how changes are verified.

## Whatever tool you are

The roles in `.claude/agents/` and the procedures in
`.claude/skills/<name>/SKILL.md` are plain text and hold for any agent, not
only the tool that loads them by itself. If yours does not, read the file for
your role before you start, and the procedure for the step you are on:
`task` to take an issue, `verify` before a pull request, `open-pr` to open
one, `handoff` when you stop part way, `papercut` when something gets in
your way.

## Finding work

The backlog is the open issues (`cargo xtask issue-list`). An issue's
comments list what earlier changes left. Take one item, not the whole issue,
and say which on the issue before you start. Look at the open pull requests
first and stay out of the files one is changing. Your work ends at a draft
pull request. An agent that did not write the change verifies it
(`.claude/agents/verifier.md`) before it is marked ready, and the owner
merges.

## Commands

| Command | What it does |
|---|---|
| `cargo xtask build` | Builds the boot image and the kernel into `target/esp` |
| `cargo xtask run` | Boots it in QEMU with a window and serial output |
| `cargo xtask test` | Boots the boot scenarios in QEMU with no window and checks the output and the stack figures against `snapshots/stack.txt`; `--update` stores them there |
| `cargo xtask snapshot` | Builds the boot image and prints the footprint report; `--update` also stores it in `snapshots/footprint.txt` |
| `cargo xtask check` | What the CI workflow (`.github/workflows/ci.yml`) runs on a pull request: the feature map check, format check, lints, unit tests, the footprint snapshot, the kernel file checks (that the full and lean files load the same pages, and that another folder builds the same bytes) and the boot scenarios. Not the text checks |
| `cargo xtask mutate` | Breaks the code of one package or file in small ways, one at a time, in a copy of the repository under `target/mutate`, runs the tests on each change and reports each change no test noticed. Not part of `check`: a run takes minutes |
| `cargo xtask pr-open`, `pr-edit`, `pr-ready`, `pr-wait` | Push the branch and open its pull request, replace its description, mark it ready, wait for its checks |
| `cargo xtask issue-list`, `issue-read`, `issue-comment`, `issue-new` | List the open issues, with `--label` only those with one label; read an issue with its comments, comment on one, file one |

Once per clone, turn on the commit hook:

```sh
git config core.hooksPath .githooks
```

## Rules

**Authorship.** Commits and pull requests are made as the repository owner.
Never add a credit line for a tool anywhere: no co-author trailers, no
"generated with" lines, no session links, in commit messages, pull request
titles or descriptions, code comments or documents.

**Names.** Branches are `type/short-description`. Commit subjects and pull
request titles are `type: description`. The types and examples are in
[docs/workflow.md](docs/workflow.md).

**Original code.** Do not copy code from Linux, Wine, ReactOS or any other
operating system. Never read Microsoft source code, including leaked source
and the Windows Research Kernel. Work from public specifications, and name
the specification section in a comment where a layout or protocol comes from
one.

**Dependencies.** The project has none. Adding one needs the owner's approval
first, with the reason and the licence stated.

**Unsafe code.** Keep `unsafe` in small, named modules. Every `unsafe` block
carries a `SAFETY:` comment saying why it is sound, and every `unsafe fn`
documents its contract. Kernel code returns an error on bad input; it does
not panic.

**Verification.** Every change passes `cargo xtask check` and comes with a
test that fails without it. Show what was run and what it printed. Say what
was not run. Never describe an unverified change as working.

**Decisions.** Architecture decisions belong to the owner. Do not change an
entry in `docs/decisions.md`, or build something that contradicts one,
without their agreement.

**Merging.** Do not push to `main`, merge, force-push or enable auto-merge
unless the owner has said to.

**When something gets in your way,** file an issue labelled `papercut`. Do
not work around it quietly.

**When you are corrected,** record the correction as high on the trust ladder
as it will fit. A rule in this file is the last resort.

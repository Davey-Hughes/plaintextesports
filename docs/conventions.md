# Conventions

How changes reach `main`: linear history, pull requests, squash messages and branch
protection. Also how code comments refer to UI controls.
Back to the [README](../README.md).

`main` is **linear** — no merge commits — and every commit on it is an **atomic unit**: it
builds and passes the gate on its own. Work happens on a feature branch, which lands as
**one squashed commit**.

```sh
scripts/check-all.sh                # the local mirror of CI
```

Pull requests are the only route to `main` — there is no local landing script. Push the
branch, open a PR, and squash-merge it with `forge-merge` once CI is green:

```sh
git push -u origin my-branch
# open a PR at forge.daveynet.xyz, then once CI is green:
forge-merge <N>
```

CI runs against the PR head on every push, so its result describes the commit you are about
to merge: `rust` (fmt, clippy and tests under `ssr`), `hydrate` (the same tests recompiled
under the client feature set), `wasm` (the release build plus the bundle-size budget) and
`scripts` (the tests of the commit-message script below).

What a squash-merge on the forge does **not** do, the way the retired `scripts/land.sh`
did, is check the **merged tree**. `land.sh` ran the gate on the merged tree *before the
commit existed* and refused to commit on failure — that ordering is what made "every commit
on `main` passes the gate" a property rather than a hope. A squash-merge inverts it: the
commit is built from the PR head, and merging is a decision a person makes by reading CI's
result, not a check the merge itself re-runs.

**`main` is branch-protected** (enabled 2026-08-04), which is what stands in for that
ordering:

- direct pushes are off — a PR is the only way in
- `ci / rust`, `ci / hydrate`, `ci / wasm`, `ci / scripts` and `pr-title / check`, in their
  `(pull_request)` form, are required status checks. `pr-title` can be one because it has no
  `paths:` filter and so reports on every PR
- `ci / docker` is deliberately **not** required. It is skipped on pull requests, and Forgejo
  reports a skipped job as `success` on the commit-status API — so requiring it would gate on
  nothing at all. The jobs above carry no `if:` condition, which is what makes requiring
  them directly safe here.
- `advisories / cargo-deny` is not required either: `.forgejo/workflows/advisories.yml`'s header says
  how to accept a finding, including the `ADVISORIES_MODE` switch for all of them at once
- `block_on_outdated_branch` is on, so a PR green against a `main` that has since moved cannot
  merge
- `apply_to_admins` is on, so the rule binds the repository owner too — without it the whole
  rule is advisory for the only account that merges

That is not identical to gating the merged tree — the merge commit itself is still never
tested before it exists — but it removes the two ways the gap actually bites: a red head, and
a stale base.

A plain `git merge --squash` discards every commit message on the branch, so `land.sh` used to
prefill the squash message with all of them verbatim. A PR's written body does that job now,
and does it better as prose. What moves is *where* the intermediate messages live: they are no
longer inside the commit object that lands on `main`. They still exist, on the PR page and
under `refs/pull/N/head` — but only on `forge.daveynet.xyz`, a dependency the git history
alone did not previously have.

Once per clone, so a non-fast-forward merge fails rather than quietly creating a merge
commit:

```sh
git config merge.ff only && git config pull.ff only
```

That is convenience — `.git/config` is untracked and binds nobody. The remote is the real
constraint: it allows only squash merges, and deletes the branch on merge. Fast-forward
merges are off because they would land the branch's own commits, which carry no `(#N)` and
fail `merge-message.yml`.

## Squash messages

The squash commit's message is the PR's title and description, wrapped at 72 columns by the
forge's `wrap-commit.js`. The subject is the title plus ` (#N)` and is never wrapped or
shortened, so:

- **A PR title is at most 65 characters** (64 from PR #1000), the `type(scope):` prefix
  included. The subject must fit in 72 columns, and 72 − len(` (#NNN)`) = 65. A longer title
  cannot be fixed at merge time.
- **A PR description is ordinary Markdown, one line per paragraph, never wrapped by hand.**
  Forgejo renders a single newline in a description as a line break, so a hand-wrapped
  description reads badly on the PR page; the wrapper does the wrapping when the commit is
  written.

`forge-merge <N>` shows the commit message it will write and asks before merging;
`--dry-run` stops after showing it and `--yes` skips the question. The web squash-merge form
has a **Wrap to 72** button that wraps the message in place, and must be pressed before
merging there.

Two workflows guard the message path, both running `scripts/forge-commit-message.mjs`:

- `pr-title.yml` runs when a PR is opened, edited, reopened or pushed to, and fails when the
  title plus ` (#N)` is over 72 columns. It is a workflow of its own because `ci.yml` never
  runs on `edited`.
- `merge-message.yml` runs after every push to `main`, rebuilds each new commit's message
  from its PR with the wrapper, and fails on a difference or on a commit without `(#N)`. It
  cannot block a merge: a red mark on `main` is the signal that a merge went around the
  wrapper. It skips forced pushes, which are rewrites rather than new merges, and fails as a
  check that could not run in a shallow clone, where an ordinary push can look forced.

## Code comments

A comment about a UI control names its component, not the text on it: write
``[`EarlierControl`]`` (or describe what it does, such as "the lookback"), not "‹ earlier".
Labels get shortened and reworded. When the date controls became "‹ earlier" and
"later ›", 25 comment lines across nine files quoted the old labels and had to change
too. A component name changes less often, and in a `///` doc comment it is a link that
`check-all.sh`'s rustdoc step fails on once it dangles.

Text written for users has to quote the label, so a label change still reaches the About
page (`src/app/pages/about.rs`) and `config.toml.example`.

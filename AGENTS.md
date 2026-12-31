# AGENTS.md

Guidance for coding agents working in this repository. Read
docs/development.md and docs/conventions.md before a first change.

## Build, test and the gate

- `cargo leptos serve` runs the site at http://127.0.0.1:4000, with demo data
  when neither a PandaScore token nor a saved schedule is available. In a watch loop use
  `LEPTOS_HASH_FILES=false cargo leptos watch`; docs/development.md says why.
- cargo-leptos is pinned in `.forgejo/workflows/ci.yml`, the `Dockerfile` and
  the README's quickstart: bump all three together.
- `scripts/check-all.sh` is the gate: it runs CI's gating jobs locally, all but
  the `wasm` job's size check. Run it before opening a PR; `--no-release` is
  for iterating. After a client-side change, run `scripts/perf/wasm_size.sh`
  after a full gate run; a PR that raises `scripts/perf/wasm-budget.txt` says
  why.
- When a gating job in `ci.yml` changes, change `scripts/check-all.sh` with it.
  docs/conventions.md lists the required checks; the workflows' comments say
  what each job does.
- `ssr` (server) and `hydrate` (browser) compile different code; on
  `#[cfg]`-gated code, also run the hydrate tests as CI does
  (`cargo test --lib --no-default-features --features hydrate`). Not
  `cargo leptos test`: its debug builds erase components, and the player page
  and box score tests fail under that (docs/development.md).
- The `#[ignore]`d live tests call the real upstreams and stay out of the
  gating jobs. Run them by hand when you touch a fetcher (docs/development.md).

## Layout and standing decisions

- `src/app/` is the Leptos UI. `src/lib.rs` marks the server-only modules;
  many are one data source each. `cache.rs` holds the poller and the
  in-memory snapshot, `store.rs` the SQLite store.
- Anything that could give a result away (a score, an overtime column, a
  play-by-play) stays hidden until the reader reveals it.
- Look up time zones through `feed::zone`, which falls back to the bundled
  database; the Alpine runtime image has none of its own.
- PWHL data comes from ESPN's keyless feed until HockeyTech issues the project
  a key. Do not call HockeyTech with the key embedded in thepwhl.com: it is not
  licensed to this project.
- `config.toml`, `.env` and `data/` are git-ignored and hold tokens, VAPID
  keys and real push subscriptions. Before serving a copy of a real database,
  empty its `reminders` and `subscriptions` tables and use a throwaway VAPID
  pair from `cargo run --example gen_vapid --features ssr`.
- A comment may point at a docs/ section or a PR number; one about a UI control
  names its component, not its label (docs/conventions.md).

## Pull requests

- A PR is the only route to `main`, which is linear: each PR lands as one
  squash commit that passes the gate on its own (docs/conventions.md).
- Title: `type(scope): summary`, as `git log` shows (`feat`, `fix(schedule)`,
  `build(deps)`, `ci`, `docs`). `pr-title` fails one too long for the
  squash subject. Keep the description short: it becomes the commit body.

## README and docs

- `README.md` is the project page for a first-time visitor: what the site does,
  its sports and sources, a quickstart, how it is built, and a Docs list.
  Reference material goes in docs/, not the README. No badges.
- `docs/` holds the reference, one page per topic. Each page opens with what it
  covers and a link back to the README, and has a line in the README's Docs
  list; a new doc goes there, never in a new top-level file. A tool's notes sit
  beside it (`scripts/perf/README.md`), a workflow's in its comments.
- Plans, specs and other working notes stay out of git, and follow-ups and
  known issues stay out of the README and docs. Screenshots are not committed;
  the README links a hosted one.
- A change to behaviour, a command, a setting or the layout updates the README,
  this file or the doc page that describes it in the same PR, including
  user-facing text: the About page (`src/app/pages/about.rs`),
  `config.toml.example` and the settings table in docs/setup.md. Check each
  claim against the code.

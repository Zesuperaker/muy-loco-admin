# Contributing

## Layout

| Path | Contents |
| --- | --- |
| `src/` | the crate; the guide published on docs.rs is the crate docs in `src/lib.rs` |
| `tests/` | crate integration tests; `tests/common` holds test entities and the HTTP client |
| `frontend/` | the UI (React, Vite); `frontend/dist` is embedded at build time and committed |
| `frontend/src/bindings.ts` | the API's TypeScript types, generated from the crate's Rust types by `src/bindings.rs` |
| `dogfood/` | a Loco app using the crate, run with Docker |
| `dogfood/e2e/` | Playwright tests against the dogfood app |
| `docs/screenshots/` | the screenshots in the README and on docs.rs, taken from the dogfood app |

## Checks

CI runs these; run them from the repository root before opening a pull request.

```sh
# Crate
cargo fmt --check && cargo clippy --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
cargo test                                                            # SQLite
DATABASE_URL=postgres://user:pass@localhost:5432/postgres cargo test  # Postgres

# Frontend: after any UI change, commit the rebuilt frontend/dist
(cd frontend && npm ci && npm run lint && npm run typecheck && npm run coverage && npm run build)

# Dogfood app: Rust tests against a Postgres at DATABASE_URL, by default
# postgres://loco:loco@localhost:5432/dogfood_test. The tests recreate its schema, so point
# DATABASE_URL at a throwaway database, never one whose data you need.
(cd dogfood && cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test)

# End-to-end: --force-recreate restarts the app, which reseeds the data the tests expect
(cd dogfood && docker compose up --build --force-recreate -d)
until curl -fs http://localhost:5150/_ping >/dev/null; do sleep 2; done
(cd dogfood/e2e && npm ci && npx playwright install chromium && npm test)
```

CI keeps line coverage at or above 90% for the crate and 85% for the frontend.

CI also runs the crate tests with each of the crate's dependencies at its floor, the lowest
version `Cargo.toml` allows, and at its latest release. To do the same locally:

```sh
python3 .github/scripts/unpin-shared-dev-deps.py            # lets the tests use other versions
RUSTC_BOOTSTRAP=1 cargo update -Z direct-minimal-versions   # floor; `cargo update` for latest
cargo test
git checkout Cargo.toml Cargo.lock                          # do not commit either
```

If the floor does not resolve, a floor in `Cargo.toml` is lower than another dependency allows.
Restore the two files with the last line, raise the floor to the version the error names, and
stage it with `git add Cargo.toml` before running the block again: the checkout restores the
files from the index, so it keeps a staged floor and drops an unstaged one.

The UI's types for API requests and responses come from the Rust types that define them, never
written by hand: derive `ts_rs::TS` on them in test builds, and list new top-level request or
response bodies in `src/bindings.rs`. `cargo test` regenerates `frontend/src/bindings.ts`
when it is out of date and fails once; commit the file.

## The dogfood app

`docker compose up --build` in `dogfood/` serves it at <http://localhost:5150/admin>. Sign in
with password `12341234` as:

- `user1@example.com`: admin
- `editor@example.com`: admin with the Editor role
- `user2@example.com`: no admin access

The database is reseeded on every start; set `SEED_ON_START=false` to keep data.

## Documentation

Setup steps live in `README.md`; everything else is the crate docs in `src/lib.rs`, published on
docs.rs. Preview them with `cargo doc --no-deps --open`.

## Commits and releases

Commit messages and PR titles follow [Conventional Commits](https://www.conventionalcommits.org)
(`feat: ...`, `fix(auth): ...`), and branches are named `<type>/<topic>` (`feat/site-link`).

After CI passes on `main`, release-please keeps a release PR up to date with the next version
and changelog; merging it tags the release and publishes the crate to crates.io. Below 1.0,
`fix:` bumps the patch version, and `feat:` and breaking changes (`feat!:`) the minor. Never
edit the crate version by hand.

`deps:` marks an update to the crate's own dependencies: the root `Cargo.toml` and `frontend/`,
whose npm packages are bundled into `frontend/dist`. It bumps the patch version and is listed
under Dependencies. Development dependencies count too, as some (Vite, Tailwind) shape the
bundle, so an update that changes nothing users get still releases a patch. An update that raises
a root `[dependencies]` requirement to a new major version of a crate whose types the crate's API
uses, such as loco-rs, sea-orm or axum, is a breaking change: set the squash commit's title to
`deps!: ...` when merging it. Updates to the dogfood app, the end-to-end tests, Docker images and
GitHub Actions use `build(deps):` or `build(deps-dev):`, which are not released. Dependabot
applies these prefixes itself (`.github/dependabot.yml`); use them for updates by hand too.
`docs:`, `test:`, `build:`, `ci:`, `chore:`, `refactor:` and `style:` changes are left out of the
changelog and start no release.

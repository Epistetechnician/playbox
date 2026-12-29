# Contributing

Thanks for helping. By contributing you agree that your work is licensed under the [Apache License 2.0](LICENSE) (section 5).

## Before you start
- Small fixes: open a pull request. Larger changes or new features: open an issue first so we agree on the shape.
- Security problems: do not file an issue; see [SECURITY.md](SECURITY.md).

## Build and test
```sh
cargo build --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
python3 ui/tests/test_hub.py        # the hub (Python 3.10+)
python3 conformance/trace.py        # every promise in docs/requirements.md has a check
```
`cargo deny check` and `cargo audit` run in CI; a new dependency must use a license in `deny.toml`.

## Pull requests
- One change per pull request, with a test. A bug fix includes the test that failed before.
- Add a line under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for anything a user would notice (what changed, not commit subjects).
- Changes to the wire format need a `PROTOCOL` bump (see [docs/releasing.md](docs/releasing.md)).
- A promise in `docs/requirements.md` is checked by a test carrying `REQ: ID`; keep them in step.
- Keep claims honest: if something is not proven, say so (see `docs/audit-claims.md`).

### When the `sentinel` check fails
It fails when a file gains a capability it did not have on `main`, such as network, file or process access. If the change does not need
it, remove it. If it does, add an entry to `.github/security/capability-exceptions.json`:

```json
{"path": "crates/example/tests/a.rs", "capabilities": ["rust_fs"], "reason": "The test writes a temporary folder and removes it."}
```

- Each entry covers one exact file and only the capabilities it names. There are no wildcards.
- Every exception a pull request uses appears on it as a warning. A reviewer should judge the reason: the check cannot, and an author can
  add an entry for their own change.
- An entry fails the check once its file is gone or no longer has the capability, so remove it then.
- Files under `.github/` are not scanned.

## Releases
Maintainers cut releases as described in [docs/releasing.md](docs/releasing.md): signed checksums, SBOM and build provenance.

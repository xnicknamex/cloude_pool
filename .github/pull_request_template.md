Closes #

## What changed

-

## Verification

Full record: `docs/verification.md`, section "...".

| Check | Result |
|---|---|
| `cargo fmt --all -- --check` | |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | |
| `cargo clippy --locked -p cloude_pool_backend --all-targets -- -D warnings` | |
| `cargo test --locked --workspace --all-targets` | passed / failed / ignored |
| `cargo deny --locked --workspace check` | |
| Mutation check | killed / total |

**Not run** (platforms, mounts, clients, anything not tested):

-

## Checklist

- [ ] The issue was assigned before work started.
- [ ] Gate items of the issue are met, or the open ones are named above.
- [ ] Docs updated where behavior or decisions changed (ADR, roadmap,
      `docs/verification.md`); no status lists added to the docs.
- [ ] CI is green on Linux and Windows.

Merging stays with the owner.

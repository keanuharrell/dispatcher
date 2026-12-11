<!-- Thanks for contributing! Keep pull requests small and focused. -->

## What and why

<!-- What does this change, and why? Link the issue: "Closes #123". -->

## How it was tested

<!-- New or updated tests, and anything you checked by hand (CLI output, the app). -->

## Checklist

- [ ] `cargo fmt --all`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Commits are signed off (`git commit -s`, see [CONTRIBUTING.md](../CONTRIBUTING.md#sign-your-commits-dco))
- [ ] New behavior goes through an action (no direct mutation from the CLI or app)
- [ ] `ARCHITECTURE.md` updated if a design decision changed
- [ ] No secrets in logs, `Debug` output, action outputs or fixtures

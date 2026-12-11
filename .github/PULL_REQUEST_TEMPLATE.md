## What and why

<!-- What this changes, and the problem it solves. Link the issue: Fixes #123 -->

## How it was tested

<!-- CI runs unit tests and builds only: GitHub's runners cannot start VMs. -->

- [ ] `sh scripts/lint.sh` (formatting and lint; `--fix` formats)
- [ ] `cargo test -p portal -p portal-proto`
- [ ] The smoke suites that cover this change, on a Mac (they run in their own home, `~/.portal-test`), e.g. `sh scripts/smoke-vm-docker.sh`
- [ ] The app, if it changed: `sh scripts/mk-app.sh`, then a look at what changed

## Notes for review

<!-- Anything risky, left out on purpose, or worth a closer look. -->

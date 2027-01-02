# Contributing to wchble

## Pull Requests

- Target the `main` branch.
- **One PR, one issue.** Each pull request should address a single bug fix, feature, refactor, or documentation update. Keep diffs minimal and split unrelated changes into separate PRs.
- Open a **draft PR** for work-in-progress or early design feedback.
- Wait for CI checks to pass after opening or updating a PR, and fix any failures on the branch.

## Local Checks

Include regression tests for behavioral changes when they can be covered on host (`FakeClock` / `FakeRadio` / unit tests), and state in the PR description whether verification was host-simulated or run on hardware.

```sh
cargo fmt --check
cargo test --locked --lib --features ch585,controller
cargo test --locked --lib --features ch573,controller,small-ram
```

## AI Policy

**AI agents are welcome**, as long as contributions follow the same bar as human contributors:

- Do one thing at a time (one PR per issue) and keep diffs focused.
- Run the relevant local checks before opening or updating a PR, and report only directly observed results.
- When submitting an issue or PR as an AI agent, append a final line: `(AI generated)`.

## Hygiene and Privacy

- Never commit closed-source vendor blobs (`*.a`, `*BLE_LIB.h`).
- Never commit local filesystem paths (`/home/...`), hostnames, MAC addresses, or debug probe serial numbers.

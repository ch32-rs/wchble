---
created_at: "2027-01-02T09:32:20+08:00"
updated_at: "2027-01-02T09:32:20+08:00"
---

# Contributing to wchble

## Pull Request Scope

- **One PR, one issue.** Each pull request must address a single well-defined bug fix, feature, refactor, or documentation update.
- Do not bundle unrelated cleanups, opportunistic refactors, or follow-up fixes into an existing PR. Split them into separate PRs targeting `main`.
- Keep PRs small and focused so reviewers can verify correctness, memory/stack impact, and hardware timing without noise.

## Verification

- Include regression tests for behavioral changes and bug fixes whenever they can be covered on host (`FakeClock` / `FakeRadio` / unit tests).
- State the exact `cargo test` or firmware build commands run and their observed results in the PR description.

## Privacy and Hardware Hygiene

- Never commit or include local machine paths (`/home/...`), hostnames, local Bluetooth/Wi-Fi/Ethernet MAC addresses, debug probe serial numbers, or personal device identifiers in commits, docs, or PR descriptions.
- Use generic hardware descriptions (e.g., `CH582M board`, `CH585 board`, `Linux BlueZ`).

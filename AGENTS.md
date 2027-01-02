---
created_at: "2027-01-02T09:32:20+08:00"
updated_at: "2027-01-02T09:32:20+08:00"
---

# Repository Agent Guidelines

See [CONTRIBUTING.md](CONTRIBUTING.md) for full contribution rules.

## Key Rules

- **One PR, one issue.** Never combine multiple unrelated fixes, features, or doc updates in the same pull request. If you discover additional issues while working on a PR, open separate PRs for them.
- **Verification.** Run relevant host unit tests (e.g., `cargo test --locked --lib --features ch585,controller ...`) before opening or updating a PR, and report only directly observed results.
- **Privacy.** Exclude local hostnames, absolute filesystem paths, MAC addresses, and debug probe serial numbers from all committed files and PR descriptions.

---
created_at: "2026-12-31T17:55:32+08:00"
updated_at: "2026-12-31T17:56:23+08:00"
---

# CH592 extended and periodic advertiser

The [shared transmitter](../ch58x-common/ext_adv.rs) configures one
non-connectable, non-scannable set via in-process HCI. Every 160 ms it
schedules one LE 1M primary on each of channels 37–39, each pointing to
one AUX packet at a 600 µs offset. With `periodic`, the final AUX carries
SyncInfo for a train of one periodic packet per round. `phy-2m` changes
both secondary PHYs. The fixture does not exercise chains, concurrent
connections or PAwR.

Use the sibling revisions from [CI](../../.github/workflows/ci.yml).
Build in this directory, choosing one configuration per run.

```sh
cargo build --release --locked
cargo build --release --locked --features phy-2m
cargo build --release --locked --features periodic
cargo build --release --locked --features periodic,phy-2m
```

Save the peer firmware. Build [ch582-ext-scan](../ch582-ext-scan)
with `cargo build --release --locked`, adding `--features sync` for
periodic runs. Reset the scanner first and then the advertiser. Allow the
20 s and 30 s budgets plus shutdown margin to expire before one parked
read per board, then reset. Restore the peer and verify by read-back.

## Board results

| Secondary | Periodic | Primary TX | AUX TX | Periodic TX | CH582M extended reports | Periodic reports | Sync misses |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1M | off | 564 | 564 | 0 | 31 | — | — |
| 2M | off | 564 | 564 | 0 | 26 | — | — |
| 1M | on | 564 | 564 | 188 | 2 | 105 | 12 |
| 2M | on | 564 | 564 | 188 | 12 | 80 | 1 |

All four runs reached `STATS[2] = 3` on both boards. The advertiser
counted 188 rounds in word 5, TX completions in 6–8 and zeros in
9–12 (TX errors, command failures, stop failures and last status). On the scanner, word 18 counted reports,
23 matched the secondary PHY and 26 held 600 µs. Words 36–37 counted
periodic reports and misses, 43 matched the periodic PHY. The last
128 bytes of HCI report data in `EVENT_DATA` and, when enabled,
`SYNC_DATA` matched the complete marker including CRC32. This checks
the final payload in each buffer. Scanning and advertising windows
differ, so the counts do not measure a delivery ratio.

## CH592 stack audit

| Build on either PHY | `_ebss` | Link gap | Emitted / disassembled path | Painted peak | Remaining |
| --- | --- | ---: | ---: | ---: | ---: |
| Extended | `0x20001f6c` | 18,580 B | 5,440 / 5,456 B | 4,596 B | 13,984 B |
| Periodic | `0x200024e4` | 17,180 B | 5,568 / 5,584 B | 4,740 B | 12,440 B |

The linker requires at least 6,144 B below `0x20006800`.
`-Zemit-stack-sizes` and instruction prologues give direct call
estimates. Stack paint measured the release runs above.

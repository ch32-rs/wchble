---
created_at: "2026-12-31T17:55:32+08:00"
updated_at: "2026-12-31T18:26:29+08:00"
---

# CH592 extended and periodic advertiser

The [shared transmitter](../ch58x-common/ext_adv.rs) configures a single
non-connectable, non-scannable set through in-process HCI. The
[scheduler](../ch58x-common/adv_schedule.rs) places one LE 1M primary
on each of channels 37–39 at 600 µs spacing. The three AuxPtr offsets
are 1,800, 1,200 and 600 µs. They point to the same channel and the
same AUX_ADV_IND, scheduled 1,815 µs after the first primary.

Each new event adds a pseudorandom 0–10 ms delay to the 160 ms base
interval. With `periodic`, a separate 160 ms train starts 80,010 µs
after the first primary. The scheduler selects delays that leave time for
both transmissions and computes SyncInfo from the common AUX start to
the next train anchor. Each new train draws a validated access address
and CRCInit and keeps its own DID. The fixture seeds the controller
from ADC samples and timing. Use an isolated pair. The test identities
are fixed and entropy quality is unmeasured.

`phy-2m` switches AUX_ADV_IND and AUX_SYNC_IND to LE 2M. The fixture
does not exercise chains, concurrent connections or PAwR.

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

| Secondary | Periodic | Primary TX | AUX TX | Periodic TX | Planned delay µs | Extended reports | Periodic reports | Sync misses |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1M | off | 549 | 183 | 0 | 18–9,872 | 33 | — | — |
| 2M | off | 546 | 182 | 0 | 0–9,982 | 35 | — | — |
| 1M | on | 549 | 183 | 187 | 30–9,870 | 1 | 117 | 3 |
| 2M | on | 549 | 183 | 187 | 60–9,840 | 1 | 109 | 11 |

All four runs reached `STATS[2] = 3` on both boards. Advertiser word 5
counts events. Words 6–8 count completed transmissions, 9–12 were zero
and 17–18 recorded the minimum and maximum scheduled delays. Each event
had three completed primaries and one completed AUX. On the CH582M
scanner word 18 counts extended reports, 23 holds the secondary PHY
and 26 the decoded AuxPtr offset. Words 36–37 count periodic reports
and misses, 43 holds the periodic PHY. The last 128-byte HCI payloads
in `EVENT_DATA` and, when enabled, `SYNC_DATA` matched the complete
marker including CRC32. These checks cover the last buffered data.
TX and RX windows differ, so totals do not measure a delivery ratio.

### Air checks

nRF Sniffer captured these complete groups of four consecutive valid
packets. Each group has the same advertising DID and the three pointers
name the channel of the following AUX. Times are start-to-start in µs
from the indicated primary to that AUX, using the sniffer gaps and
136 µs per primary.

| Secondary | Periodic | Complete groups | Channel 37 | Channel 38 | Channel 39 |
| --- | --- | ---: | ---: | ---: | ---: |
| 1M | off | 113 | 1,813–1,817 | 1,213–1,216 | 614–617 |
| 2M | off | 126 | 1,813–1,817 | 1,213–1,217 | 613–616 |
| 1M | on | 131 | 1,814–1,817 | 1,213–1,216 | 614–617 |
| 2M | on | 112 | 1,813–1,817 | 1,213–1,217 | 613–617 |

All 482 complete groups fell inside all three 30 µs windows.
Both periodic captures had SyncInfo on the observed AUX packets, with
different train access addresses and CRCInit values across the two runs.
For 245 pairs with successive event counters, adding the decoded
offset to each AUX timestamp gave predicted anchor spacings of
159,999–160,004 µs. The peer reports above separately confirm reception
of actual periodic data. The earlier image at `5d5aeb8` sent a different
AUX per primary. Its 564/564 counts describe only that older fixture.

## CH592 stack audit

| Build on either PHY | `_ebss` | Link gap | Emitted / disassembled path | Painted peak | Remaining |
| --- | --- | ---: | ---: | ---: | ---: |
| Extended | `0x20001f7c` | 18,564 B | 7,552 / 7,568 B | 6,708 B | 11,856 B |
| Periodic | `0x20002084` | 18,300 B | 7,552 / 7,568 B | 6,756 B | 11,544 B |

The linker requires at least 8,192 B below `0x20006800`.
`-Zemit-stack-sizes` and instruction prologues give direct call estimates.
The table uses the highest painted peak across both PHYs for each mode.

# The C station's duty cycle, for parity

stationd's EU868 duty cycle follows the rule of LoRa Basics Station as kept in
[xoseperez/basicstation](https://github.com/xoseperez/basicstation)
(`src/dutycycle.c`). The files here build that C code on its own and run it on
stationd's case list, so that the decisions in the fixtures can be made again
and checked.

Nothing here is built by `cargo`. The unit tests read only the fixtures one
folder up: `parity.tsv` (`parity_case_list` in `src/dutycycle.rs`) and
`airtime.tsv` (`airtime_matches_the_c_station` in `src/airtime.rs`).

## What you need

- A checkout of the fork with commit `29c62e0` in its history.
- A C11 compiler (`cc`, or set `CC`).
- `git` and a POSIX shell.

## Running it

```sh
tests/fixtures/dutycycle/fork/run.sh ~/src/basicstation 29c62e0          # everything
tests/fixtures/dutycycle/fork/run.sh ~/src/basicstation 29c62e0 decide   # the C station's columns
tests/fixtures/dutycycle/fork/run.sh ~/src/basicstation 29c62e0 replay   # stationd's frames on air
tests/fixtures/dutycycle/fork/run.sh ~/src/basicstation 29c62e0 airtime  # the airtime table
```

`run.sh` reads the fork's files with `git show` into a temporary folder and
builds them there. None of them is copied into this repository. It stops if a
file differs from the one the fixtures were made from:

| File | Blob |
|---|---|
| `src/dutycycle.c` | `e2c1ddd6fdf1d6b634267edec57533d0283a9e3d` |
| `src/dutycycle.h` | `939560025ad9432d6a08e04dd7b78691562cffab` |
| `src/s2e.c` (for `_calcAirTime`) | `6f26e1c161e13bafd5ec01770c8d120eca7078ed` |

## The modes

- **decide** prints `parity.tsv` with the C station's columns filled in:
  `air_us`, `fork` (`A` sent, `D` refused for the duty cycle, `N` no band) and
  `fork_at` (`decide`, `start`, or `-` when sent). The C station checks a frame
  when it queues it and again when it starts, and records it once it is on air.
  So each row is checked at `decide_us` and at `start_us`, and events are taken
  in time order.
- **replay** takes the rows stationd sent (`stationd` column `A`), and checks
  each at its start with the C station's rule, then records it. It prints every
  failure and a count; there should be none.
- **airtime** prints `_calcAirTime` for SF7–12 at 125, 250 and 500 kHz, and for
  FSK, with payloads of 0 to 255 bytes, no CRC and an 8-symbol preamble. That is
  `airtime.tsv`.

## Making the fixtures again

1. Edit the scenarios in `parity.tsv`.
2. Run `run.sh <fork> 29c62e0 decide > new.tsv`, and check the C station's
   columns.
3. Set the `stationd` column from stationd's tracker: `parity_case_list` names
   each row it disagrees with.
4. Run `run.sh <fork> 29c62e0 replay` on the result.

## The shims

`shim/rt.h` and `shim/s2conf.h` stand in for the station's own headers. They
hold only the types, constants and helpers that `dutycycle.c` and
`_calcAirTime` use, with the station's default values (`MAX_TXUNITS` 4,
`TXPOW_SCALE` 10).

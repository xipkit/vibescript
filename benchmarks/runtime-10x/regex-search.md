# Repeated regex searches and substitution (VIBE-299)

The 100 KB capture scan now skips runs of ASCII bytes that cannot start
a match. A one-byte literal substitution needs no failure table, and a
longer needle uses one table for all its hits. Alternating two regexes
exercises the compiled plans and buffer reuse across different program sizes.

## Results on shannon

I built `59185d86` and `bceb9d5d` on Linux with Rust 1.100.0, release SIMD
and the [runtime audit settings](README.md#measurement-and-reproduction).
Both builds produced the same digest for every one of the 61 original
cases. Only the first four rows below changed steps or allocations in that
suite. The first two include the compiler work from VIBE-294.

Each arrow runs from the baseline to the new build. Counts are per call
from the allocation build. Repeating each measurement with the same binary
gave identical digests, steps, allocations and tracked bytes.

| Case | Digest | Steps | Allocations | Peak tracked bytes |
| --- | --- | ---: | ---: | ---: |
| `regex-alt-compile-500` | `af63ac4c86019afc` | 287,210 → 34,964 | 592 → 98 | 506,644 → 510,676 |
| `regex-alt-compile-1000` | `af63ac4c86019afc` | 1,074,905 → 70,514 | 1,100 → 106 | 1,010,452 → 1,018,580 |
| `regex-scan-captures-100k` | `af63ac4c86019afc` | 2,203,882 → 3,456 | 30 → 29 | 301,016 → 301,016 |
| `gsub-literal-50000` | `31755d1a8ea147a4` | 503,171 → 203,173 | 100,015 → 15 | 201,960 → 201,960 |
| `rewrite_date` | `f45fd7f0ea8fb9d0` | 1,153,941 → 379,932 | 9,038 → 3,053 | 285,300 → 317,836 |
| `multiline` | `8e7179cfa0708ee0` | 922,565 → 258,789 | 10,026 → 10,037 | 644,697 → 695,841 |
| `token_union` | `8e7179cfa0708ee0` | 1,591,029 → 213,631 | 43 → 51 | 106,622 → 222,486 |
| `regex-alternating-prefix-match-q` | `183e2e0b358bfc77` | 1,238,044 → 118,061 | 26,015 → 18 | 17,592 → 17,772 |
| `regex-alternating-anchored-match-q` | `183e2e0b358bfc77` | 278,044 → 114,107 | 6,017 → 19 | 48,558 → 48,730 |
| `regex-alternating-prefix-match-op` | `183e2e0b358bfc77` | 1,250,044 → 130,061 | 26,015 → 18 | 17,592 → 17,772 |
| `regex-alternating-anchored-match-op` | `183e2e0b358bfc77` | 290,044 → 126,107 | 6,017 → 19 | 48,558 → 48,730 |
| `gsub-multibyte-50000` | `31755d1a8ea147a4` | 503,951 → 203,953 | 100,015 → 32 | 251,960 → 348,472 |
| `small-scan` | `af63ac4c86019afc` | 107 → 43 | 22 → 21 | 4,240 → 4,296 |
| `small-gsub` | `0b41e7b55f3206c3` | 30 → 23 | 15 → 11 | 1,731 → 1,723 |
| `small-replace` | `2c34992023984c1b` | 100 → 87 | 23 → 22 | 2,528 → 2,464 |
| `small-match` | `5b5c98ef514dbfa5` | 33 → 21 | 14 → 12 | 2,596 → 2,696 |

A dense scan can use more memory because it grows the output array while
matching. For example, `token_union` takes 87% fewer steps and raises peak
tracked memory by 115,864 bytes. With little memory available the runtime
keeps the sizing pass. All rows above retain zero bytes after the call.

## Small inputs

These are median nanoseconds per call over seven rounds in the timing
build. Each round ran the baseline once and the new binary twice, reversing
the order on alternate rounds. The last column repeats the same new
executable to show local timing variation. Each run uses 2,500 iterations.

| Case | Baseline | New | Same binary again |
| --- | ---: | ---: | ---: |
| `small-scan` | 2,681 | 1,837 | 1,857 |
| `small-gsub` | 1,266 | 1,102 | 1,125 |
| `small-replace` | 2,634 | 2,429 | 2,454 |
| `small-match` | 1,327 | 1,191 | 1,194 |

## Inputs

Use [cases.json](cases.json) and [regex-search.json](regex-search.json)
with the audit's `compare` commands. The latter adds alternating `match?`
and `=~` calls, a two-byte separator and the small inputs. For
`rewrite_date`, `multiline` and `token_union`, use the corresponding
[program](../xipkit/program) as the source with no arguments, five timing
iterations and a 50 million step limit.

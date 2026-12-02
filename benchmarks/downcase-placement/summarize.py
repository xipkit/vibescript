#!/usr/bin/env python3
"""Summarize sweep.py samples: each variant's spread over layouts, and its paired change against the first.

A layout's time is the median of its samples. The spread is over those
medians; the paired change compares two variants at the same layout. Front
pads and shuffle seeds are summarized separately, over the layouts that
every variant of the case ran.
"""
import argparse
import json
import pathlib
import statistics
from collections import defaultdict


def summarize(rows):
    """Per case and kind of layout: each variant's layout medians, and paired changes against the first."""
    result = {}
    for case, kind in sorted({(row['case'], row['kind']) for row in rows}):
        selected = [row for row in rows if row['case'] == case and row['kind'] == kind]
        labels = list(dict.fromkeys(row['label'] for row in selected))
        samples = defaultdict(lambda: defaultdict(list))
        for row in selected:
            samples[row['label']][row['layout']].append(row['ns'])
        shared = sorted(set.intersection(*(set(samples[label]) for label in labels)))
        if not shared:
            continue
        medians = {label: [statistics.median(samples[label][layout]) for layout in shared] for label in labels}
        variants = {}
        for label in labels:
            variants[label] = spread(medians[label])
            if label != labels[0]:
                ratios = [new / old - 1 for new, old in zip(medians[label], medians[labels[0]])]
                variants[label]['paired'] = {**spread(ratios), 'slower': sum(ratio > 0 for ratio in ratios)}
        result[f'{case} ({kind})'] = {'layouts': len(shared), 'baseline': labels[0], 'variants': variants}
    return result


def spread(values):
    """The median, 5th and 95th percentiles, minimum and maximum of `values`."""
    values = sorted(values)
    cuts = statistics.quantiles(values, n=20) if len(values) > 1 else values * 19
    return {'median': statistics.median(values), 'p5': cuts[0], 'p95': cuts[-1], 'min': values[0], 'max': values[-1]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('samples', type=pathlib.Path, nargs='+')
    options = parser.parse_args()
    for path in options.samples:
        rows = [json.loads(line) for line in path.read_text().splitlines()]
        for case, summary in summarize(rows).items():
            print(f'{path.name} {case}: {summary["layouts"]} layouts')
            for label, v in summary['variants'].items():
                line = (f'  {label:8} median {v["median"]:7.1f} ns  p5 {v["p5"]:7.1f}  p95 {v["p95"]:7.1f}'
                        f'  min {v["min"]:7.1f}  max {v["max"]:7.1f}  p95/p5 {100 * (v["p95"] / v["p5"] - 1):5.2f}%')
                if 'paired' in v:
                    p = v['paired']
                    line += (f'\n           vs {summary["baseline"]}: median {100 * p["median"]:+6.2f}%'
                             f'  p5 {100 * p["p5"]:+6.2f}%  p95 {100 * p["p95"]:+6.2f}%'
                             f'  range {100 * p["min"]:+6.2f}..{100 * p["max"]:+6.2f}%'
                             f'  slower at {p["slower"]}/{summary["layouts"]}')
                print(line)


if __name__ == '__main__':
    main()

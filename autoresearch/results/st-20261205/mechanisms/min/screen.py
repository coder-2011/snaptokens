#!/usr/bin/env python3
"""Small exhaustive selector check; models key selection, not tokenizer output."""
from itertools import product
M = (1 << 32) - 1
priorities = [0, 1, M-1, M]
tested = 0
for n in (2, 3, 4, 5):
    for ranks in product(priorities, repeat=n-1):
        base = min(((rank, i) for i, rank in enumerate(ranks) if rank != M), default=None)
        keys = [(rank << 32) | i if rank != M else (1 << 64) - 1 for i, rank in enumerate(ranks)]
        key = min(keys)
        packed = None if key == (1 << 64)-1 else (key >> 32, key & M)
        assert base == packed, (ranks, base, packed)
        tested += 1
print(f'{tested} arrays: identical rank/leftmost choice, including sentinel and ties')

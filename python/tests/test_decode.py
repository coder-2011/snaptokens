import json
import threading
import types

import pytest

from snaptokens import Tokenizer
from snaptokens._native import DecodeStream

# Conftest vocabulary: 0 -> "a", 1 -> "b", 2 -> "ab"; unknown IDs decode to nothing.
TEXT = {0: "a", 1: "b", 2: "ab"}


def _text(ids) -> str:
    return "".join(TEXT.get(int(i), "") for i in ids)


class _Index:
    """Integer-like object, as NumPy scalars are."""

    def __init__(self, value: int) -> None:
        self.value = value

    def __index__(self) -> int:
        return self.value


@pytest.fixture
def special_tokenizer(tokenizer_config):
    tokenizer_config["added_tokens"] = [
        {
            "id": 3,
            "content": "<s>",
            "special": True,
            "normalized": False,
            "single_word": False,
            "lstrip": False,
            "rstrip": False,
        }
    ]
    return Tokenizer.from_json_str(json.dumps(tokenizer_config))


# 63 IDs stay in the stack buffer, 64 release the GIL, 200 sit well past both.
@pytest.mark.parametrize("length", [0, 1, 8, 63, 64, 65, 200])
def test_decode_accepts_any_integer_iterable_at_every_length(tokenizer, length) -> None:
    ids = [i % 3 for i in range(length)]
    expected = _text(ids)

    assert tokenizer.decode(ids) == expected
    assert tokenizer.decode(tuple(ids)) == expected
    assert tokenizer.decode(iter(ids)) == expected
    assert tokenizer.decode(i for i in ids) == expected
    assert tokenizer.decode(bytes(ids)) == expected
    assert tokenizer.decode([_Index(i) for i in ids]) == expected
    assert tokenizer.decode(ids, skip_special_tokens=True) == expected


def test_decode_ignores_unknown_ids_and_accepts_the_largest_id(tokenizer) -> None:
    assert tokenizer.decode([2, 2**32 - 1, 7, True, 0]) == "abba"
    assert tokenizer.decode(range(3)) == "abab"


@pytest.mark.parametrize("bad", [-1, 2**32, 2**64 - 1, 2**64, 2**200, _Index(-1)])
@pytest.mark.parametrize("length", [1, 100])
def test_out_of_range_ids_raise_overflow_error(tokenizer, bad, length) -> None:
    ids = [0] * (length - 1) + [bad]

    for row in (ids, tuple(ids)):
        with pytest.raises(OverflowError):
            tokenizer.decode(row)
        with pytest.raises(OverflowError):
            tokenizer.decode_batch([[0], row])


@pytest.mark.parametrize("bad", [1.5, "a", None, [0], b"a"])
@pytest.mark.parametrize("length", [1, 100])
def test_non_integer_ids_raise_type_error(tokenizer, bad, length) -> None:
    ids = [0] * (length - 1) + [bad]

    for row in (ids, tuple(ids)):
        with pytest.raises(TypeError, match="argument 'ids'"):
            tokenizer.decode(row)
        with pytest.raises(TypeError, match="argument 'sentences'"):
            tokenizer.decode_batch([[0], row])


@pytest.mark.parametrize("bad", ["ab", "", 5, None, 1.5])
def test_non_iterable_and_str_rows_raise_type_error(tokenizer, bad) -> None:
    with pytest.raises(TypeError, match="argument 'ids'"):
        tokenizer.decode(bad)
    with pytest.raises(TypeError, match="argument 'sentences'"):
        tokenizer.decode_batch([[0], bad])
    with pytest.raises(TypeError, match="argument 'sentences'"):
        tokenizer.decode_batch(bad)


def test_decode_survives_a_list_mutated_by_its_own_items(tokenizer) -> None:
    ids: list = []

    class Shrink:
        def __index__(self) -> int:
            ids.clear()
            return 0

    class Grow:
        def __index__(self) -> int:
            ids.extend([2] * 1000)
            return 0

    ids[:] = [Shrink(), 1, 2]
    with pytest.raises(IndexError):
        tokenizer.decode(ids)

    ids[:] = [0, Shrink(), 1, 2]
    with pytest.raises(IndexError):
        tokenizer.decode_batch([[2], ids])

    # Only the IDs present when extraction started are decoded.
    ids[:] = [Grow(), 1, 2]
    assert tokenizer.decode(ids) == "abab"


def test_decode_batch_edge_shapes(tokenizer) -> None:
    assert tokenizer.decode_batch([]) == []
    assert tokenizer.decode_batch(()) == []
    assert tokenizer.decode_batch(iter([])) == []
    assert tokenizer.decode_batch([[]]) == [""]
    assert tokenizer.decode_batch([[], [2], [], [0, 1, 2], ()]) == [
        "",
        "ab",
        "",
        "abab",
        "",
    ]
    assert type(tokenizer.decode_batch([[2]])) is list


def test_decode_batch_accepts_any_iterable_of_integer_iterables(tokenizer) -> None:
    rows = [[2, 0], [1], [], [0, 1, 2, 2]]
    expected = [_text(row) for row in rows]

    assert tokenizer.decode_batch(rows) == expected
    assert tokenizer.decode_batch(tuple(tuple(row) for row in rows)) == expected
    assert tokenizer.decode_batch(iter(rows)) == expected
    assert tokenizer.decode_batch(row for row in rows) == expected
    assert tokenizer.decode_batch([iter(row) for row in rows]) == expected
    assert tokenizer.decode_batch((i for i in row) for row in rows) == expected
    assert tokenizer.decode_batch([bytes(row) for row in rows]) == expected
    assert (
        tokenizer.decode_batch([[_Index(i) for i in row] for row in rows]) == expected
    )
    assert tokenizer.decode_batch(rows, skip_special_tokens=True) == expected
    assert tokenizer.decode_batch({(2, 0): None}) == ["aba"]


# 2048 IDs is where a batch releases the GIL and decodes in parallel.
@pytest.mark.parametrize(
    "lengths",
    [
        [8] * 64,
        [1] * 2047,
        [1] * 2048,
        [2047],
        [2048],
        [1023, 1024],
        [1024, 1024],
        [33] * 300,
        [5000] + [1] * 40,
        [0, 3000, 0, 7, 0],
        [i % 97 for i in range(1000)],
    ],
)
def test_decode_batch_matches_decode_below_and_above_parallel_size(
    tokenizer, lengths
) -> None:
    rows = [[(i + n) % 4 for i in range(n)] for n in lengths]
    expected = [_text(row) for row in rows]

    assert [tokenizer.decode(row) for row in rows] == expected
    assert tokenizer.decode_batch(rows) == expected
    assert tokenizer.decode_batch(tuple(row) for row in rows) == expected


@pytest.mark.parametrize("copies", [1, 400])
def test_decode_batch_skips_special_tokens_at_both_sizes(
    special_tokenizer, copies
) -> None:
    rows = [[3, 2, 3, 0, 1, 3]] * copies

    assert special_tokenizer.decode_batch(rows) == ["<s>ab<s>ab<s>"] * copies
    assert special_tokenizer.decode_batch(rows, False) == ["<s>ab<s>ab<s>"] * copies
    assert special_tokenizer.decode_batch(rows, True) == ["abab"] * copies
    assert (
        special_tokenizer.decode_batch(rows, skip_special_tokens=True)
        == ["abab"] * copies
    )
    assert special_tokenizer.decode(rows[0], skip_special_tokens=True) == "abab"


def test_decode_batch_errors_in_large_batches_keep_their_type(tokenizer) -> None:
    rows = [[0, 1, 2]] * 2000

    with pytest.raises(OverflowError):
        tokenizer.decode_batch(rows + [[0, -1]])
    with pytest.raises(TypeError, match="argument 'sentences'"):
        tokenizer.decode_batch(rows + [[0, 1.5]])
    with pytest.raises(TypeError, match="argument 'sentences'"):
        tokenizer.decode_batch(rows + ["ab"])


def test_decode_and_setters_do_not_deadlock_across_threads(tokenizer) -> None:
    small = [[2, 0, 1]] * 64
    large = [[2, 0, 1]] * 1000
    stop = threading.Event()
    failures: list[BaseException] = []

    def decode_forever() -> None:
        try:
            while not stop.is_set():
                assert tokenizer.decode_batch(small) == ["abab"] * 64
                assert tokenizer.decode_batch(large) == ["abab"] * 1000
                assert tokenizer.decode(small[0]) == "abab"
                assert tokenizer.decode(large[0] * 100) == "abab" * 100
        except BaseException as error:  # noqa: BLE001 - reported by the main thread.
            failures.append(error)

    threads = [threading.Thread(target=decode_forever, daemon=True) for _ in range(4)]
    for thread in threads:
        thread.start()
    for _ in range(200):
        tokenizer.enable_truncation(max_length=8)
        tokenizer.no_truncation()
        tokenizer.encode_batch(["ab", "a"])
    stop.set()
    for thread in threads:
        thread.join(timeout=30)

    assert not any(thread.is_alive() for thread in threads)
    assert not failures


def test_decode_stream_steps_through_tokenizer_and_shim(tokenizer) -> None:
    stream = DecodeStream()
    assert stream.step(tokenizer, 2) == "ab"
    assert stream.step(tokenizer, [0, 1]) == "ab"
    assert stream.step(tokenizer, 99) is None

    shim = types.SimpleNamespace(_fast=tokenizer)
    stream = DecodeStream([2], skip_special_tokens=True)
    assert stream.step(shim, 0) == "a"
    assert stream.step(shim, (1, 2)) == "bab"
    assert stream.step(tokenizer, 0) == "a"
    with pytest.raises(AttributeError, match="_fast"):
        stream.step(object(), 0)
    with pytest.raises(TypeError):
        stream.step(tokenizer, "a")


def test_decode_stream_list_steps_match_single_steps_and_report_bad_ids(tokenizer) -> None:
    # Lists up to 16 IDs are read into a stack buffer; longer ones and other sequences are not.
    for size in (0, 1, 2, 15, 16, 17, 40):
        ids = [(index * 7 + size) % 4 for index in range(size)]
        for step in (ids, tuple(ids), [_Index(i) for i in ids]):
            assert DecodeStream().step(tokenizer, step) == (_text(ids) or None)
        singles = DecodeStream()
        chunks = [singles.step(tokenizer, i) for i in ids]
        assert "".join(chunk or "" for chunk in chunks) == _text(ids)

    stream = DecodeStream()
    for bad, error in (
        (["a"], TypeError),
        ([0, 1.5], TypeError),
        ([-1], OverflowError),
        ([2**32], OverflowError),
        ([0] * 17 + [-1], OverflowError),
        (-1, TypeError),
        (None, TypeError),
    ):
        with pytest.raises(error):
            stream.step(tokenizer, bad)
    # A rejected step leaves the stream untouched.
    assert stream.step(tokenizer, [2**32 - 1, True, _Index(2)]) == "bab"
    assert stream.step(tokenizer, _Index(0)) == "a"


def test_encode_batch_rows_match_single_encode_with_and_without_truncation(
    tokenizer_json, template_json
) -> None:
    inputs = ["ab", "a", "", "abab", "ba" * 20]

    for config in (tokenizer_json, template_json):
        tokenizer = Tokenizer.from_json_str(config)
        for max_length in (None, 4):
            if max_length is not None:
                tokenizer.enable_truncation(max_length=max_length)
            for add_special_tokens in (True, False):
                singles = [tokenizer.encode(text, add_special_tokens) for text in inputs]
                rows = tokenizer.encode_batch(inputs, add_special_tokens)
                assert [row.ids for row in rows] == [row.ids for row in singles]
                assert [row.type_ids for row in rows] == [
                    row.type_ids for row in singles
                ]
                assert [row.special_tokens_mask for row in rows] == [
                    row.special_tokens_mask for row in singles
                ]
                packed, offsets = tokenizer.encode_batch_flat(
                    inputs, add_special_tokens
                )
                assert list(memoryview(packed).cast("I")) == [
                    token for row in singles for token in row.ids
                ]
                assert list(memoryview(offsets).cast("Q"))[-1] == sum(
                    len(row.ids) for row in singles
                )

    with pytest.raises(TypeError):
        tokenizer.encode_batch(["ab", 3])
    with pytest.raises(TypeError):
        tokenizer.encode_batch("ab")

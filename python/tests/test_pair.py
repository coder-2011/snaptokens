import json

import pytest

from snaptokens import Tokenizer


def _pair_template_config() -> dict:
    return {
        "version": "1.0",
        "added_tokens": [],
        "normalizer": None,
        "pre_tokenizer": {"type": "WhitespaceSplit"},
        "model": {
            "type": "BPE",
            "vocab": {"a": 0, "b": 1, "<s>": 2, "</s>": 3},
            "merges": [],
        },
        "post_processor": {
            "type": "TemplateProcessing",
            "single": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
            ],
            "pair": [
                {"SpecialToken": {"id": "<s>", "type_id": 0}},
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 1}},
                {"Sequence": {"id": "B", "type_id": 1}},
                {"SpecialToken": {"id": "</s>", "type_id": 1}},
            ],
            "special_tokens": {
                "<s>": {"id": "<s>", "ids": [2], "tokens": ["<s>"]},
                "</s>": {"id": "</s>", "ids": [3], "tokens": ["</s>"]},
            },
        },
        "decoder": None,
    }


def _load(tmp_path, config) -> Tokenizer:
    path = tmp_path / "tokenizer.json"
    path.write_text(json.dumps(config), encoding="utf-8")
    return Tokenizer.from_file(str(path))


def _load_reference(config):
    Reference = pytest.importorskip("tokenizers").Tokenizer
    return Reference.from_str(json.dumps(config))


PAIR_INPUTS = [("a b", "b a"), ("a", "b"), ("", "a b"), ("a b", ""), ("", "")]


@pytest.mark.parametrize("add_special_tokens", [True, False])
def test_pair_template_matches_tokenizers(tmp_path, add_special_tokens) -> None:
    config = _pair_template_config()
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    for first, second in PAIR_INPUTS:
        ours = tokenizer.encode(
            first, pair=second, add_special_tokens=add_special_tokens
        )
        theirs = reference.encode(
            first, second, add_special_tokens=add_special_tokens
        )
        assert ours.ids == theirs.ids
        assert ours.type_ids == theirs.type_ids
        assert ours.special_tokens_mask == theirs.special_tokens_mask
        assert ours.attention_mask == theirs.attention_mask
        assert ours.n_sequences == theirs.n_sequences


@pytest.mark.parametrize(
    "post_processor",
    [
        None,
        {
            "type": "ByteLevel",
            "add_prefix_space": True,
            "trim_offsets": True,
            "use_regex": True,
        },
    ],
)
def test_pair_without_template_matches_tokenizers(tmp_path, post_processor) -> None:
    config = _pair_template_config()
    config["post_processor"] = post_processor
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    ours = tokenizer.encode("a b", pair="b a", add_special_tokens=True)
    theirs = reference.encode("a b", "b a", add_special_tokens=True)
    assert ours.ids == theirs.ids
    assert ours.type_ids == theirs.type_ids
    assert ours.special_tokens_mask == theirs.special_tokens_mask


@pytest.mark.parametrize("add_special_tokens", [True, False])
def test_unigram_pair_matches_tokenizers(tmp_path, add_special_tokens) -> None:
    config = {
        "added_tokens": [],
        "normalizer": None,
        "pre_tokenizer": {
            "type": "Sequence",
            "pretokenizers": [
                {"type": "WhitespaceSplit"},
                {"type": "Metaspace", "replacement": "▁", "add_prefix_space": True},
            ],
        },
        "post_processor": {
            "type": "TemplateProcessing",
            "single": [
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}},
            ],
            "pair": [
                {"Sequence": {"id": "A", "type_id": 0}},
                {"SpecialToken": {"id": "</s>", "type_id": 0}},
                {"Sequence": {"id": "B", "type_id": 1}},
                {"SpecialToken": {"id": "</s>", "type_id": 1}},
            ],
            "special_tokens": {"</s>": {"id": "</s>", "ids": [0], "tokens": ["<unk>"]}},
        },
        "decoder": None,
        "model": {
            "type": "Unigram",
            "unk_id": 0,
            "vocab": [["<unk>", 0.0], ["▁hello", 3.0], ["▁world", 3.0]],
        },
    }
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    ours = tokenizer.encode(
        "hello world", pair="world", add_special_tokens=add_special_tokens
    )
    theirs = reference.encode(
        "hello world", "world", add_special_tokens=add_special_tokens
    )
    assert ours.ids == theirs.ids
    assert ours.type_ids == theirs.type_ids
    assert ours.special_tokens_mask == theirs.special_tokens_mask


def test_pair_with_padding_matches_tokenizers(tmp_path) -> None:
    config = _pair_template_config()
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)
    tokenizer.enable_padding(length=12)
    reference.enable_padding(length=12)

    ours = tokenizer.encode("a b", pair="b", add_special_tokens=True)
    theirs = reference.encode("a b", "b", add_special_tokens=True)
    assert ours.ids == theirs.ids
    assert ours.type_ids == theirs.type_ids
    assert ours.attention_mask == theirs.attention_mask
    assert ours.special_tokens_mask == theirs.special_tokens_mask


def test_single_padding_marks_special_tokens_mask_like_tokenizers(tmp_path) -> None:
    config = _pair_template_config()
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)
    tokenizer.enable_padding(length=6)
    reference.enable_padding(length=6)

    ours = tokenizer.encode("a b", add_special_tokens=True)
    theirs = reference.encode("a b", add_special_tokens=True)
    assert ours.ids == theirs.ids
    assert ours.special_tokens_mask == theirs.special_tokens_mask
    assert ours.type_ids == theirs.type_ids


@pytest.mark.parametrize("add_special_tokens", [True, False])
def test_single_template_metadata_matches_tokenizers(
    tmp_path, add_special_tokens
) -> None:
    # Templates stamp type IDs on singles too, even without special tokens.
    config = _pair_template_config()
    config["post_processor"]["single"] = [
        {"Sequence": {"id": "A", "type_id": 0}},
        {"SpecialToken": {"id": "</s>", "type_id": 1}},
    ]
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    ours = tokenizer.encode("a b", add_special_tokens=add_special_tokens)
    theirs = reference.encode("a b", add_special_tokens=add_special_tokens)
    assert ours.ids == theirs.ids
    assert ours.type_ids == theirs.type_ids
    assert ours.special_tokens_mask == theirs.special_tokens_mask


def test_pair_batch_matches_tokenizers(tmp_path) -> None:
    config = _pair_template_config()
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    pairs = [("a b", "b a"), ("a", "b"), ("b b", "a"), ("", "a")]
    ours = tokenizer.encode_pair_batch(pairs, add_special_tokens=True)
    theirs = reference.encode_batch(pairs, add_special_tokens=True)
    assert len(ours) == len(theirs)
    for our_row, their_row in zip(ours, theirs):
        assert our_row.ids == their_row.ids
        assert our_row.type_ids == their_row.type_ids
        assert our_row.special_tokens_mask == their_row.special_tokens_mask


def test_unicode_text_and_pairs_match_tokenizers() -> None:
    config = _pair_template_config()
    config["model"]["vocab"].update({"é": 4, "猫": 5, "🙂": 6, "\x00": 7})
    serialized = json.dumps(config, ensure_ascii=False)
    native = Tokenizer.from_json_str(serialized)
    reference = pytest.importorskip("tokenizers").Tokenizer.from_str(serialized)
    pairs = [("é 猫", "🙂 \x00"), ("", "猫"), ("🙂", "")]

    for (first, second), batch in zip(pairs, native.encode_pair_batch(pairs)):
        assert native.encode(first).ids == reference.encode(first).ids
        expected = reference.encode(first, pair=second)
        for encoded in (native.encode(first, pair=second), batch):
            assert encoded.ids == expected.ids
            assert encoded.type_ids == expected.type_ids
            assert encoded.special_tokens_mask == expected.special_tokens_mask


def test_pair_template_survives_st_cache(tmp_path) -> None:
    path = tmp_path / "tokenizer.json"
    path.write_text(json.dumps(_pair_template_config()), encoding="utf-8")
    Tokenizer.from_file(str(path), st_cache=True)
    cached = Tokenizer.from_file(str(path.with_suffix(".st")))
    encoding = cached.encode("a b", pair="b a", add_special_tokens=True)
    assert encoding.ids == [2, 0, 1, 3, 1, 0, 3]
    assert encoding.type_ids == [0, 0, 0, 1, 1, 1, 1]


def test_pair_with_truncation_raises(tmp_path) -> None:
    tokenizer = _load(tmp_path, _pair_template_config())
    tokenizer.enable_truncation(4)
    with pytest.raises(NotImplementedError):
        tokenizer.encode("a b", pair="b a")


def test_num_special_tokens_to_add_pair(tmp_path) -> None:
    config = _pair_template_config()
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)
    assert tokenizer.num_special_tokens_to_add(True) == 3
    assert tokenizer.num_special_tokens_to_add(
        True
    ) == reference.num_special_tokens_to_add(True)
    assert tokenizer.num_special_tokens_to_add(
        False
    ) == reference.num_special_tokens_to_add(False)


def test_post_process_single_stamps_template_metadata(tmp_path) -> None:
    # Standalone post_process must agree with encode at both flag values.
    config = _pair_template_config()
    config["post_processor"]["single"] = [{"Sequence": {"id": "A", "type_id": 1}}]
    tokenizer = _load(tmp_path, config)

    for add_special_tokens in (True, False):
        encoded = tokenizer.encode("a b", add_special_tokens=add_special_tokens)
        processed = tokenizer.post_process(
            tokenizer.encode("a b", add_special_tokens=False),
            add_special_tokens=add_special_tokens,
        )
        assert processed.ids == encoded.ids
        assert processed.type_ids == encoded.type_ids == [1, 1]


def test_post_process_preserves_padded_metadata_like_tokenizers(tmp_path) -> None:
    # A padded encoding keeps its attention and special-token mask through
    # standalone post_process while the template stamps type IDs over it.
    config = _pair_template_config()
    config["post_processor"]["single"] = [{"Sequence": {"id": "A", "type_id": 1}}]
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)

    tokenizer.enable_padding(length=5)
    reference.enable_padding(length=5)
    padded_ours = tokenizer.encode("a b", add_special_tokens=False)
    padded_theirs = reference.encode("a b", add_special_tokens=False)
    tokenizer.no_padding()
    reference.no_padding()

    ours = tokenizer.post_process(padded_ours, add_special_tokens=False)
    theirs = reference.post_process(padded_theirs, add_special_tokens=False)
    assert ours.ids == theirs.ids
    assert ours.attention_mask == theirs.attention_mask
    assert ours.type_ids == theirs.type_ids
    assert ours.special_tokens_mask == theirs.special_tokens_mask


def test_post_process_pair(tmp_path) -> None:
    tokenizer = _load(tmp_path, _pair_template_config())
    first = tokenizer.encode("a b", add_special_tokens=False)
    second = tokenizer.encode("b a", add_special_tokens=False)
    combined = tokenizer.post_process(first, second, add_special_tokens=True)
    assert combined.ids == [2, 0, 1, 3, 1, 0, 3]
    assert combined.type_ids == [0, 0, 0, 1, 1, 1, 1]
    assert combined.n_sequences == 2


def test_transformers_patch_encodes_pairs(tmp_path) -> None:
    transformers = pytest.importorskip("transformers")

    path = tmp_path / "tokenizer.json"
    path.write_text(json.dumps(_pair_template_config()), encoding="utf-8")
    (tmp_path / "tokenizer_config.json").write_text(
        json.dumps(
            {
                "tokenizer_class": "PreTrainedTokenizerFast",
                "model_input_names": [
                    "input_ids",
                    "token_type_ids",
                    "attention_mask",
                ],
            }
        ),
        encoding="utf-8",
    )

    import snaptokens

    reference = transformers.AutoTokenizer.from_pretrained(tmp_path)
    expected = reference("a b", "b a")

    snaptokens.patch_transformers()
    try:
        patched = transformers.AutoTokenizer.from_pretrained(tmp_path)
        result = patched("a b", "b a")
        assert result["input_ids"] == expected["input_ids"]
        assert result["token_type_ids"] == expected["token_type_ids"]
        assert result["attention_mask"] == expected["attention_mask"]
    finally:
        snaptokens.unpatch_transformers()


@pytest.mark.parametrize("direction", ["left", "right"])
@pytest.mark.parametrize("add_special_tokens", [True, False])
@pytest.mark.parametrize("kind", ["template", "reordered", "none", "bytelevel"])
def test_post_process_pair_preserves_padded_metadata(
    tmp_path, direction, add_special_tokens, kind
) -> None:
    config = _pair_template_config()
    if kind == "reordered":
        pieces = config["post_processor"]["pair"]
        config["post_processor"]["pair"] = [pieces[3], pieces[2], pieces[1], pieces[4]]
    elif kind == "none":
        config["post_processor"] = None
    elif kind == "bytelevel":
        config["post_processor"] = {
            "type": "ByteLevel", "add_prefix_space": True,
            "trim_offsets": True, "use_regex": True,
        }
    tokenizer = _load(tmp_path, config)
    reference = _load_reference(config)
    for processor in (tokenizer, reference):
        processor.enable_padding(length=4, direction=direction, pad_id=0, pad_type_id=7)
    inputs = [
        (processor.encode("a", add_special_tokens=False),
         processor.encode("b", add_special_tokens=False))
        for processor in (tokenizer, reference)
    ]
    for processor in (tokenizer, reference):
        processor.no_padding()
    ours = tokenizer.post_process(*inputs[0], add_special_tokens=add_special_tokens)
    theirs = reference.post_process(*inputs[1], add_special_tokens=add_special_tokens)
    for field in ("ids", "type_ids", "special_tokens_mask", "attention_mask"):
        assert getattr(ours, field) == getattr(theirs, field), field


@pytest.mark.parametrize(
    "first_types,second_types", [([], [0]), ([0], []), ([], [4, 5])]
)
@pytest.mark.parametrize("add_special_tokens", [True, False])
def test_post_process_pair_invalid_type_lengths_use_baseline(
    tmp_path, first_types, second_types, add_special_tokens
) -> None:
    config = _pair_template_config()
    config["post_processor"] = None
    tokenizer = _load(tmp_path, config)
    first = tokenizer.encode("a", add_special_tokens=False)
    second = tokenizer.encode("b", add_special_tokens=False)
    first.type_ids = first_types
    second.type_ids = second_types
    result = tokenizer.post_process(first, second, add_special_tokens)
    assert result.ids == [0, 1]
    assert result.type_ids == [0, 1]
    assert result.attention_mask == [1, 1]
    assert result.special_tokens_mask == [0, 0]


@pytest.mark.parametrize("kind", ["template", "none", "bytelevel"])
@pytest.mark.parametrize("add_special_tokens", [True, False])
@pytest.mark.parametrize("custom_types", [True, False])
def test_post_process_pair_default_masks(
    tmp_path, kind, add_special_tokens, custom_types
) -> None:
    config = _pair_template_config()
    if kind == "none":
        config["post_processor"] = None
    elif kind == "bytelevel":
        config["post_processor"] = {
            "type": "ByteLevel",
            "add_prefix_space": True,
            "trim_offsets": True,
            "use_regex": True,
        }
    tokenizer = _load(tmp_path, config)
    first = tokenizer.encode("a b", add_special_tokens=False)
    second = tokenizer.encode("b", add_special_tokens=False)
    if custom_types:
        first.type_ids = [4, 5]
        second.type_ids = [6]

    result = tokenizer.post_process(first, second, add_special_tokens)

    if kind == "template" and add_special_tokens:
        assert result.ids == [2, 0, 1, 3, 1, 3]
        assert result.type_ids == [0, 0, 0, 1, 1, 1]
        assert result.special_tokens_mask == [1, 0, 0, 1, 0, 1]
    else:
        assert result.ids == [0, 1, 1]
        assert result.special_tokens_mask == [0, 0, 0]
        if kind == "none":
            assert result.type_ids == ([4, 5, 6] if custom_types else [0, 0, 0])
        else:
            assert result.type_ids == [0, 0, 1]
    assert result.attention_mask == [1] * len(result.ids)

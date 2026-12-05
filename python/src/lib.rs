use std::{
    ffi::c_ulong,
    path::Path,
    sync::{Mutex, RwLock},
};

use pyo3::exceptions::{PyNotImplementedError, PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedStr;
use pyo3::types::{PyBytes, PyDict, PyInt, PyIterator, PyList, PyString};
use serde::Serialize;
use snaptokens::PostProcessed;
use snaptokens::TruncationDirection as Direction;
use snaptokens::json_structs::{
    LoadError, PaddingParams, PaddingStrategy, PostProcessorConfig, TokenizerJson,
    TruncationParams, TruncationStrategy,
};
use snaptokens::post_processors::PostProcessor;

/// Shortest single input whose encoding justifies releasing the GIL.
const GIL_RELEASE_MIN_ENCODE_BYTES: usize = 256;
/// Shortest single-row decode whose work justifies releasing the GIL.
const GIL_RELEASE_MIN_DECODE_IDS: usize = 64;
/// Fewest IDs in a decoded batch that justify releasing the GIL: the size at
/// which the core tokenizer starts decoding rows in parallel.
const GIL_RELEASE_MIN_DECODE_BATCH_IDS: usize = 2048;
/// Most IDs reserved ahead for a decoded batch on the strength of its first row.
const MAX_ID_PREALLOCATION: usize = 1 << 20;
/// Slots in the cache of Python ints for recently listed token IDs.
const SHARED_ID_INTS: usize = 1 << 13;

// The int last listed for each slot's token ID, so IDs that recur within and across ID lists
// share one object instead of allocating and freeing one per token.
static ID_INTS: Mutex<Vec<(u32, Option<Py<PyInt>>)>> = Mutex::new(Vec::new());

/// Builds the Python list for a row of token IDs.
fn id_list<'py>(py: Python<'py>, ids: &[u32]) -> PyResult<Bound<'py, PyList>> {
    // Creating the list can run finalizers that list IDs themselves; they take the plain path.
    let Ok(mut ints) = ID_INTS.try_lock() else {
        return PyList::new(py, ids);
    };
    if ints.is_empty() {
        ints.resize_with(SHARED_ID_INTS, || (0, None));
    }
    PyList::new(
        py,
        ids.iter().map(|&id| {
            let slot = &mut ints[id as usize % SHARED_ID_INTS];
            match slot {
                (shared, Some(int)) if *shared == id => int.clone_ref(py),
                _ => {
                    let Ok(int) = id.into_pyobject(py);
                    let int = int.unbind();
                    *slot = (id, Some(int.clone_ref(py)));
                    int
                }
            }
        }),
    )
}

/// Longest list of IDs one `DecodeStream.step` reads into a stack buffer.
const MAX_STACK_STEP_IDS: usize = 16;

#[derive(Clone)]
enum Metadata<T> {
    Repeated { value: T, len: usize },
    Values(Vec<T>),
}

impl<T: Copy + PartialEq> Metadata<T> {
    fn len(&self) -> usize {
        match self {
            Self::Repeated { len, .. } => *len,
            Self::Values(values) => values.len(),
        }
    }

    fn at(&self, index: usize) -> T {
        match self {
            Self::Repeated { value, .. } => *value,
            Self::Values(values) => values[index],
        }
    }

    fn concatenated(&self, other: &Self) -> Self {
        let mut combined = self.clone();
        combined.append(other);
        combined
    }

    fn to_vec(&self) -> Vec<T> {
        match self {
            Self::Repeated { value, len } => vec![*value; *len],
            Self::Values(values) => values.clone(),
        }
    }

    fn slice(&mut self, start: usize, end: usize) {
        match self {
            Self::Repeated { len, .. } => {
                assert!(start <= end && end <= *len, "metadata slice out of bounds");
                *len = end - start;
            }
            Self::Values(values) => {
                values.copy_within(start..end, 0);
                values.truncate(end - start);
            }
        }
    }

    fn append(&mut self, other: &Self) {
        if let (
            Self::Repeated { value, len },
            Self::Repeated {
                value: next,
                len: count,
            },
        ) = (&mut *self, other)
            && (*value == *next || *len == 0)
        {
            *value = *next;
            *len += count;
            return;
        }
        if let Self::Repeated { .. } = self {
            *self = Self::Values(self.to_vec());
        }
        if let Self::Values(values) = self {
            match other {
                Self::Repeated { value, len } => values.resize(values.len() + len, *value),
                Self::Values(other) => values.extend_from_slice(other),
            }
        }
    }

    fn pad(&mut self, value: T, count: usize, left: bool) {
        if left && let Self::Values(values) = self {
            let len = values.len();
            values.resize(len + count, value);
            values.copy_within(..len, count);
            values[..count].fill(value);
            return;
        }
        let mut padding = Self::Repeated { value, len: count };
        if left {
            padding.append(self);
            *self = padding;
        } else {
            self.append(&padding);
        }
    }
}

/// Minimal stand-in for `tokenizers.Encoding`.
///
/// Returned directly by `Tokenizer.encode` and `Tokenizer.encode_batch` so
/// no Python-side wrapping is needed.  Fields that `snaptokens` does not
/// track (`tokens`, `offsets`, `sequence_ids`, `word_ids`) have getters that
/// raise `NotImplementedError` to match the HuggingFace API surface.
#[pyclass(name = "Encoding", module = "snaptokens._native")]
pub struct PyEncoding {
    /// Token IDs in this encoded sequence.
    #[pyo3(set)]
    pub ids: Vec<u32>,
    attention_mask: Metadata<u32>,
    type_ids: Metadata<u32>,
    special_tokens_mask: Metadata<u32>,
    /// Number of source sequences represented by this encoding.
    #[pyo3(get, set)]
    pub n_sequences: usize,
    _sequence_ids: Metadata<Option<i64>>,
    _word_ids: Metadata<Option<i64>>,
    // True only when tokens were discarded, so overflow access can report unsupported data.
    truncated: bool,
}

impl PyEncoding {
    /// Creates an encoding from IDs and an optional attention mask.
    pub fn make(ids: Vec<u32>, attention_mask: Option<Vec<u32>>) -> Self {
        let mut encoding = Self::zero_meta(ids, 1);
        if let Some(mask) = attention_mask {
            encoding.attention_mask = Metadata::Values(mask);
        }
        encoding
    }

    /// Creates an encoding whose type IDs and special-token mask are all zeros.
    ///
    /// Both rows stay lazily repeated, so callers that know single-sequence
    /// post-processing produced no metadata pay no per-token allocation.
    pub fn zero_meta(ids: Vec<u32>, n_sequences: usize) -> Self {
        let n = ids.len();
        Self {
            type_ids: Metadata::Repeated { value: 0, len: n },
            special_tokens_mask: Metadata::Repeated { value: 0, len: n },
            n_sequences,
            _sequence_ids: Metadata::Repeated {
                value: Some(0),
                len: n,
            },
            _word_ids: Metadata::Repeated {
                value: None,
                len: n,
            },
            ids,
            attention_mask: Metadata::Repeated { value: 1, len: n },
            truncated: false,
        }
    }

    /// Creates an encoding carrying post-processed per-token metadata.
    pub fn from_processed(processed: PostProcessed, n_sequences: usize) -> Self {
        let n = processed.ids.len();
        Self {
            type_ids: Metadata::Values(processed.type_ids),
            special_tokens_mask: Metadata::Values(processed.special_tokens_mask),
            n_sequences,
            _sequence_ids: Metadata::Repeated {
                value: Some(0),
                len: n,
            },
            _word_ids: Metadata::Repeated {
                value: None,
                len: n,
            },
            ids: processed.ids,
            attention_mask: Metadata::Repeated { value: 1, len: n },
            truncated: false,
        }
    }

    fn empty_merge() -> Self {
        Self {
            ids: Vec::new(),
            attention_mask: Metadata::Repeated { value: 1, len: 0 },
            type_ids: Metadata::Repeated { value: 0, len: 0 },
            special_tokens_mask: Metadata::Repeated { value: 0, len: 0 },
            n_sequences: 0,
            _sequence_ids: Metadata::Repeated {
                value: None,
                len: 0,
            },
            _word_ids: Metadata::Repeated {
                value: None,
                len: 0,
            },
            truncated: false,
        }
    }

    fn append(&mut self, other: &Self) {
        self.ids.extend_from_slice(&other.ids);
        self.attention_mask.append(&other.attention_mask);
        self.type_ids.append(&other.type_ids);
        self.special_tokens_mask.append(&other.special_tokens_mask);
        self.n_sequences += other.n_sequences;
        self._sequence_ids.append(&other._sequence_ids);
        self._word_ids.append(&other._word_ids);
        self.truncated |= other.truncated;
    }

    fn apply_slice(&mut self, start: usize, end: usize) {
        self.ids.copy_within(start..end, 0);
        self.ids.truncate(end - start);
        self.attention_mask.slice(start, end);
        self.type_ids.slice(start, end);
        self.special_tokens_mask.slice(start, end);
        self._sequence_ids.slice(start, end);
        self._word_ids.slice(start, end);
    }

    fn extend_right(&mut self, pad_id: u32, pad_type_id: u32, count: usize) {
        self.ids.resize(self.ids.len() + count, pad_id);
        self.attention_mask.pad(0, count, false);
        self.type_ids.pad(pad_type_id, count, false);
        // Hugging Face marks padding positions as special tokens.
        self.special_tokens_mask.pad(1, count, false);
        self._sequence_ids.pad(None, count, false);
        self._word_ids.pad(None, count, false);
    }

    fn extend_left(&mut self, pad_id: u32, pad_type_id: u32, count: usize) {
        let len = self.ids.len();
        self.ids.resize(len + count, pad_id);
        self.ids.copy_within(..len, count);
        self.ids[..count].fill(pad_id);
        self.attention_mask.pad(0, count, true);
        self.type_ids.pad(pad_type_id, count, true);
        self.special_tokens_mask.pad(1, count, true);
        self._sequence_ids.pad(None, count, true);
        self._word_ids.pad(None, count, true);
    }
}

#[pymethods]
impl PyEncoding {
    /// Creates an encoding with optional explicit attention-mask values.
    #[new]
    #[pyo3(signature = (ids, attention_mask = None))]
    fn new(ids: Vec<u32>, attention_mask: Option<Vec<u32>>) -> Self {
        Self::make(ids, attention_mask)
    }

    /// Token IDs in this encoded sequence.
    #[getter]
    fn ids<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        id_list(py, &self.ids)
    }

    /// Returns one attention-mask value per token.
    #[getter]
    fn attention_mask(&self) -> Vec<u32> {
        self.attention_mask.to_vec()
    }

    #[setter]
    fn set_attention_mask(&mut self, values: Vec<u32>) {
        self.attention_mask = Metadata::Values(values);
    }

    /// Returns one type ID per token.
    #[getter]
    fn type_ids(&self) -> Vec<u32> {
        self.type_ids.to_vec()
    }

    #[setter]
    fn set_type_ids(&mut self, values: Vec<u32>) {
        self.type_ids = Metadata::Values(values);
    }

    /// Returns one special-token marker per token.
    #[getter]
    fn special_tokens_mask(&self) -> Vec<u32> {
        self.special_tokens_mask.to_vec()
    }

    #[setter]
    fn set_special_tokens_mask(&mut self, values: Vec<u32>) {
        self.special_tokens_mask = Metadata::Values(values);
    }

    fn __len__(&self) -> usize {
        self.ids.len()
    }

    /// Returns the number of token IDs.
    #[getter]
    fn num_tokens(&self) -> usize {
        self.ids.len()
    }

    fn __repr__(&self) -> String {
        format!("Encoding(num_tokens={})", self.ids.len())
    }

    #[getter]
    fn tokens(&self) -> PyResult<Vec<String>> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track token strings; \
             use Tokenizer.id_to_token() to convert individual IDs",
        ))
    }
    #[setter]
    fn set_tokens(&mut self, _v: &Bound<'_, PyAny>) -> PyResult<()> {
        Err(PyNotImplementedError::new_err(
            "snaptokens cannot assign token strings without storing them",
        ))
    }

    #[getter]
    fn offsets(&self) -> PyResult<Vec<(usize, usize)>> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track character offsets",
        ))
    }
    #[setter]
    fn set_offsets(&mut self, _v: &Bound<'_, PyAny>) -> PyResult<()> {
        Err(PyNotImplementedError::new_err(
            "snaptokens cannot assign character offsets without storing them",
        ))
    }

    #[getter]
    fn sequence_ids(&self) -> PyResult<Vec<Option<i64>>> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track sequence IDs",
        ))
    }
    #[setter]
    fn set_sequence_ids(&mut self, value: Vec<Option<i64>>) {
        self._sequence_ids = Metadata::Values(value);
    }

    #[getter]
    fn word_ids(&self) -> PyResult<Vec<Option<i64>>> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track word IDs",
        ))
    }
    #[setter]
    fn set_word_ids(&mut self, value: Vec<Option<i64>>) {
        self._word_ids = Metadata::Values(value);
    }

    #[getter]
    fn words(&self) -> PyResult<Vec<Option<i64>>> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track word IDs",
        ))
    }
    #[setter]
    fn set_words(&mut self, value: Vec<Option<i64>>) {
        self._word_ids = Metadata::Values(value);
    }

    /// Returns an empty list until truncation has discarded tokens.
    ///
    /// An untruncated encoding genuinely has no overflow rows, so the empty
    /// list is exact. Truncation discards precisely the tokens overflow rows
    /// would have carried, and answering with an empty list there would hide
    /// that loss from a caller who asked for them.
    #[getter]
    fn overflowing<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        if self.truncated {
            return Err(PyNotImplementedError::new_err(
                "snaptokens does not produce overflowing encodings; \
                 truncation discarded the tokens past max_length",
            ));
        }
        Ok(PyList::empty(py))
    }
    #[setter]
    fn set_overflowing(&mut self, _v: &Bound<'_, PyAny>) -> PyResult<()> {
        Err(PyNotImplementedError::new_err(
            "snaptokens does not support overflowing encodings",
        ))
    }

    /// Assigns one sequence ID to every token.
    fn set_sequence_id(&mut self, sequence_id: i64) {
        let n = self.ids.len();
        self._sequence_ids = Metadata::Repeated {
            value: Some(sequence_id),
            len: n,
        };
    }

    #[pyo3(signature = (char_pos, sequence_index = 0))]
    fn char_to_token(&self, char_pos: usize, sequence_index: usize) -> PyResult<Option<usize>> {
        let _ = (char_pos, sequence_index);
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track character offsets",
        ))
    }

    #[pyo3(signature = (char_pos, sequence_index = 0))]
    fn char_to_word(&self, char_pos: usize, sequence_index: usize) -> PyResult<Option<usize>> {
        let _ = (char_pos, sequence_index);
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track word IDs",
        ))
    }

    fn token_to_chars(&self, token_index: usize) -> PyResult<Option<(usize, usize)>> {
        let _ = token_index;
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track character offsets",
        ))
    }

    fn token_to_sequence(&self, token_index: usize) -> PyResult<Option<usize>> {
        let _ = token_index;
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track sequence IDs",
        ))
    }

    fn token_to_word(&self, token_index: usize) -> PyResult<Option<usize>> {
        let _ = token_index;
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track word IDs",
        ))
    }

    #[pyo3(signature = (word_index, sequence_index = 0))]
    fn word_to_chars(
        &self,
        word_index: usize,
        sequence_index: usize,
    ) -> PyResult<Option<(usize, usize)>> {
        let _ = (word_index, sequence_index);
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track character offsets",
        ))
    }

    #[pyo3(signature = (word_index, sequence_index = 0))]
    fn word_to_tokens(
        &self,
        word_index: usize,
        sequence_index: usize,
    ) -> PyResult<Option<(usize, usize)>> {
        let _ = (word_index, sequence_index);
        Err(PyNotImplementedError::new_err(
            "snaptokens does not track word IDs",
        ))
    }

    /// Truncates in place from the left or right.
    #[pyo3(signature = (max_length, stride = 0, direction = "right"))]
    fn truncate(&mut self, max_length: usize, stride: usize, direction: &str) -> PyResult<()> {
        let direction = parse_direction(direction)?;
        if stride != 0 {
            return Err(PyNotImplementedError::new_err(
                "nonzero truncation stride requires overflow rows",
            ));
        }
        let n = self.ids.len();
        if n <= max_length {
            return Ok(());
        }
        if direction == Direction::Left {
            self.apply_slice(n - max_length, n);
        } else {
            self.apply_slice(0, max_length);
        }
        self.truncated = true;
        Ok(())
    }

    /// Pads in place to `length` with the configured ID and direction.
    #[pyo3(signature = (length, direction = "right", pad_id = 0, pad_type_id = 0, pad_token = "[PAD]"))]
    fn pad(
        &mut self,
        length: usize,
        direction: &str,
        pad_id: u32,
        pad_type_id: u32,
        pad_token: &str,
    ) -> PyResult<()> {
        let _ = pad_token;
        let direction = parse_direction(direction)?;
        let n = self.ids.len();
        if length <= n {
            return Ok(());
        }
        let deficit = length - n;
        if direction == Direction::Left {
            self.extend_left(pad_id, pad_type_id, deficit);
        } else {
            self.extend_right(pad_id, pad_type_id, deficit);
        }
        Ok(())
    }

    /// Concatenates encodings into one encoding.
    #[staticmethod]
    #[pyo3(signature = (encodings, growing_offsets = true))]
    fn merge(py: Python<'_>, encodings: Vec<Py<PyEncoding>>, growing_offsets: bool) -> PyEncoding {
        let _ = growing_offsets;
        let mut merged = Self::empty_merge();
        for enc_py in &encodings {
            merged.append(&enc_py.borrow(py));
        }
        merged
    }
}

fn parse_direction(value: &str) -> PyResult<Direction> {
    match value {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        _ => Err(PyValueError::new_err("direction must be 'left' or 'right'")),
    }
}

fn parse_truncation_strategy(value: &str) -> PyResult<TruncationStrategy> {
    match value {
        "longest_first" => Ok(TruncationStrategy::LongestFirst),
        "only_first" => Ok(TruncationStrategy::OnlyFirst),
        "only_second" => Err(PyNotImplementedError::new_err(
            "only_second requires pair truncation, which is not supported",
        )),
        _ => Err(PyValueError::new_err("unknown truncation strategy")),
    }
}

fn validate_truncation(truncation: &TruncationParams) -> PyResult<()> {
    parse_truncation_strategy(truncation.strategy.as_str())?;
    if truncation.stride != 0 {
        return Err(PyNotImplementedError::new_err(
            "nonzero truncation stride requires overflow rows",
        ));
    }
    Ok(())
}

// Reports a hand-extracted argument's `TypeError` the way PyO3 reports its own.
fn argument_error(py: Python<'_>, name: &str, error: PyErr) -> PyErr {
    if !error.get_type(py).is(py.get_type::<PyTypeError>()) {
        return error;
    }
    let renamed = PyTypeError::new_err(format!("argument '{name}': {}", error.value(py)));
    renamed.set_cause(py, error.cause(py));
    renamed
}

// Fills `out` with the first `out.len()` IDs of `list`, skipping the iterator protocol.
fn fill_ids(list: &Bound<'_, PyList>, out: &mut [u32]) -> PyResult<()> {
    for (index, id) in out.iter_mut().enumerate() {
        // SAFETY: the GIL is held and nothing runs between borrowing the item and
        // reading it, so the list still owns it. Raising can run finalizers, so a
        // failed read never touches the borrowed item again.
        let value = unsafe {
            let item = ffi::PyList_GetItem(list.as_ptr(), index as ffi::Py_ssize_t);
            if item.is_null() {
                return Err(PyErr::fetch(list.py()));
            }
            ffi::PyLong_AsUnsignedLong(item)
        };
        *id = if value < c_ulong::from(u32::MAX) {
            value as u32
        } else {
            // Not an in-range `int`: PyO3 converts `__index__` objects and reports errors.
            unsafe { ffi::PyErr_Clear() };
            list.get_item(index)?.extract()?
        };
    }
    Ok(())
}

// Iterates any iterable except `str`, which `Vec` extraction refuses too.
fn iter_non_str<'py>(values: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyIterator>> {
    if values.is_instance_of::<PyString>() {
        return Err(PyTypeError::new_err("Can't extract `str` to `Vec`"));
    }
    values.try_iter()
}

fn extend_ids(ids: &Bound<'_, PyAny>, out: &mut Vec<u32>) -> PyResult<()> {
    if let Ok(list) = ids.downcast_exact::<PyList>() {
        let start = out.len();
        out.resize(start + list.len(), 0);
        return fill_ids(list, &mut out[start..]);
    }
    for id in iter_non_str(ids)? {
        out.push(id?.extract()?);
    }
    Ok(())
}

// Flattens rows of IDs into one buffer and each row's end offset, so a batch
// costs two allocations instead of one per row.
fn flatten_rows(rows: &Bound<'_, PyAny>) -> PyResult<(Vec<u32>, Vec<usize>)> {
    let row_count = rows.len().unwrap_or(0);
    let mut ids = Vec::new();
    let mut ends = Vec::with_capacity(row_count);
    for row in iter_non_str(rows)? {
        extend_ids(&row?, &mut ids)?;
        if ends.is_empty() {
            // Rows are usually alike, so the first one sizes the buffer for the rest.
            let rest = ids.len().saturating_mul(row_count.saturating_sub(1));
            ids.reserve(rest.min(MAX_ID_PREALLOCATION));
        }
        ends.push(ids.len());
    }
    Ok((ids, ends))
}

/// Post-processed token IDs, carrying metadata only when it is not all zeros.
enum Processed {
    /// IDs whose type IDs and special-token mask are all zeros.
    Zero(Vec<u32>),
    /// IDs with aligned per-token metadata.
    Typed(PostProcessed),
}

impl Processed {
    /// Number of token IDs in this row.
    fn len(&self) -> usize {
        match self {
            Self::Zero(ids) => ids.len(),
            Self::Typed(processed) => processed.ids.len(),
        }
    }
}

fn build_encoding(
    processed: Processed,
    n_sequences: usize,
    pad: Option<&PaddingParams>,
    target: usize,
    truncated: bool,
) -> PyEncoding {
    let mut enc = match processed {
        Processed::Zero(ids) => PyEncoding::zero_meta(ids, n_sequences),
        Processed::Typed(processed) => PyEncoding::from_processed(processed, n_sequences),
    };
    enc.truncated = truncated;
    if let Some(p) = pad {
        let deficit = target.saturating_sub(enc.ids.len());
        match p.direction {
            Direction::Left => enc.extend_left(p.pad_id, p.pad_type_id, deficit),
            Direction::Right => enc.extend_right(p.pad_id, p.pad_type_id, deficit),
        }
    }
    enc
}

/// Python-facing post-processor object — mirrors `tokenizers.processors.*`.
///
/// Keeps typed configuration until an external caller requests JSON.
#[pyclass(name = "PostProcessor", module = "snaptokens._native")]
#[derive(Clone)]
struct PyPostProcessor {
    config: PostProcessorConfig,
}

#[pymethods]
impl PyPostProcessor {
    fn __str__(&self) -> PyResult<String> {
        serde_json::to_string(&self.config).map_err(|e| PyValueError::new_err(e.to_string()))
    }
    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }
}

#[derive(Serialize)]
struct TokenizerState {
    // Never replaced: a `DecodeStream` keeps decoding from the table it shares
    // with this tokenizer for as long as it is passed the same Python object.
    #[serde(skip)]
    inner: snaptokens::Tokenizer,
    truncation: Option<TruncationParams>,
    padding: Option<PaddingParams>,
    post_processor: Option<PostProcessorConfig>,
}

impl TokenizerState {
    // Reserve special-token space before asking BPE for a limited content sequence.
    fn content_limit(
        &self,
        add_special_tokens: bool,
    ) -> Result<Option<(usize, Direction)>, String> {
        self.truncation
            .as_ref()
            .map(|t| {
                let added = self
                    .inner
                    .post_process(Vec::new(), add_special_tokens)
                    .len();
                t.max_length
                    .checked_sub(added)
                    .map(|limit| (limit, t.direction))
                    .ok_or_else(|| {
                        format!(
                            "truncation max_length {} cannot fit {added} special tokens",
                            t.max_length
                        )
                    })
            })
            .transpose()
    }

    fn encode(&self, input: &str, add_special_tokens: bool) -> Result<(Processed, bool), String> {
        let (ids, truncated) =
            if let Some((max_tokens, direction)) = self.content_limit(add_special_tokens)? {
                self.inner
                    .encode_with_limit(input, max_tokens, direction)
                    .map_err(|e| e.to_string())?
            } else {
                (
                    self.inner.encode(input, false).map_err(|e| e.to_string())?,
                    false,
                )
            };
        Ok((self.post_process(ids, add_special_tokens), truncated))
    }

    /// Applies single-sequence post-processing, skipping metadata when it is
    /// known to be all zeros so no per-token rows are allocated.
    fn post_process(&self, ids: Vec<u32>, add_special_tokens: bool) -> Processed {
        if self.zero_meta(add_special_tokens) {
            Processed::Zero(self.inner.post_process(ids, add_special_tokens))
        } else {
            self.typed(ids, add_special_tokens)
        }
    }

    fn typed(&self, ids: Vec<u32>, add_special_tokens: bool) -> Processed {
        Processed::Typed(self.inner.post_process_meta(ids, add_special_tokens))
    }

    /// Whether single-sequence post-processing leaves both metadata rows zero.
    fn zero_meta(&self, add_special_tokens: bool) -> bool {
        self.inner
            .post_processor()
            .is_none_or(|processor| processor.single_meta_is_zero(add_special_tokens))
    }

    fn encode_pair(
        &self,
        first: &str,
        second: &str,
        add_special_tokens: bool,
    ) -> Result<PostProcessed, String> {
        self.reject_pair_truncation()?;
        self.inner
            .encode_pair(first, second, add_special_tokens)
            .map_err(|e| e.to_string())
    }

    fn pad_target(&self, n: usize) -> usize {
        let Some(ref p) = self.padding else { return n };
        let base = p.length().unwrap_or(n).max(n);
        match p.pad_to_multiple_of {
            Some(m) if m > 0 => base.div_ceil(m) * m,
            _ => base,
        }
    }

    fn encode_batch<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<Vec<(Processed, bool)>, String> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let zero_meta = self.zero_meta(add_special_tokens);
        if let Some((max_tokens, direction)) = self.content_limit(add_special_tokens)? {
            return self
                .inner
                .encode_batch_with_limit(inputs, max_tokens, direction)
                .map(|rows| {
                    rows.into_iter()
                        .map(|(ids, truncated)| {
                            let processed = if zero_meta {
                                Processed::Zero(self.inner.post_process(ids, add_special_tokens))
                            } else {
                                self.typed(ids, add_special_tokens)
                            };
                            (processed, truncated)
                        })
                        .collect()
                })
                .map_err(|e| e.to_string());
        }
        if zero_meta {
            return self
                .inner
                .encode_batch(inputs, add_special_tokens)
                .map(|rows| {
                    rows.into_iter()
                        .map(|ids| (Processed::Zero(ids), false))
                        .collect()
                })
                .map_err(|e| e.to_string());
        }
        self.inner
            .encode_batch_meta(inputs, add_special_tokens)
            .map(|rows| {
                rows.into_iter()
                    .map(|row| (Processed::Typed(row), false))
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    /// Encodes a batch into plain ID rows, without building per-token metadata.
    fn encode_batch_ids<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        add_special_tokens: bool,
    ) -> Result<Vec<(Vec<u32>, bool)>, String> {
        if let Some((max_tokens, direction)) = self.content_limit(add_special_tokens)? {
            return self
                .inner
                .encode_batch_with_limit(inputs, max_tokens, direction)
                .map(|rows| {
                    rows.into_iter()
                        .map(|(ids, truncated)| {
                            (self.inner.post_process(ids, add_special_tokens), truncated)
                        })
                        .collect()
                })
                .map_err(|e| e.to_string());
        }
        self.inner
            .encode_batch(inputs, add_special_tokens)
            .map(|rows| rows.into_iter().map(|ids| (ids, false)).collect())
            .map_err(|e| e.to_string())
    }

    fn reject_pair_truncation(&self) -> Result<(), String> {
        if self.truncation.is_some() {
            return Err("pair encoding does not support truncation".into());
        }
        Ok(())
    }

    fn update_post_processor(&mut self, config: Option<PostProcessorConfig>) -> PyResult<()> {
        let processor = config
            .clone()
            .map(snaptokens::PostProcessor::from_config)
            .transpose()
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        self.inner.set_post_processor(processor);
        self.post_processor = config;
        Ok(())
    }
}

/// A thread-safe tokenizer backed by local `tokenizer.json` or `.st` data.
#[pyclass(name = "Tokenizer", module = "snaptokens._native", frozen)]
struct PyTokenizer {
    state: RwLock<TokenizerState>,
}

impl PyTokenizer {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, TokenizerState> {
        self.state.read().expect("PyTokenizer state lock poisoned")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, TokenizerState> {
        self.state.write().expect("PyTokenizer state lock poisoned")
    }

    #[allow(non_snake_case)]
    fn constructPythonTokenizer(mut config: TokenizerJson) -> PyResult<Self> {
        if let Some(truncation) = &config.truncation {
            validate_truncation(truncation)?;
        }
        let truncation = config.truncation.take();
        let padding = config.padding.take();
        let post_processor = config.post_processor.clone();
        let inner = snaptokens::Tokenizer::from_config(config)
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        Ok(Self {
            state: RwLock::new(TokenizerState {
                inner,
                truncation,
                padding,
                post_processor,
            }),
        })
    }
}

#[pymethods]
impl PyTokenizer {
    /// Create a tokenizer from local JSON or `.st` data.
    ///
    /// JSON remains read-only unless `st_cache` is true. Direct `.st` paths
    /// always use the snapshot loader.
    /// Valid snapshots are reused without reading JSON. Delete the `.st` file
    /// to rebuild it after changing the JSON.
    #[staticmethod]
    #[pyo3(signature = (path, st_cache = false))]
    fn from_file(path: &str, st_cache: bool, py: Python<'_>) -> PyResult<Self> {
        let path = Path::new(path);
        let extension = path.extension();
        let is_st = extension.is_some_and(|extension| extension == "st");
        let mode = if st_cache || is_st {
            snaptokens::LoadMode::StCache
        } else {
            snaptokens::LoadMode::JsonOnly
        };
        py.allow_threads(|| {
            TokenizerJson::load_file_with(path, mode, Self::constructPythonTokenizer).map_err(
                |error| match error {
                    LoadError::Load(error) => PyValueError::new_err(error.to_string()),
                    LoadError::Construct(error) => error,
                },
            )
        })
    }

    #[staticmethod]
    /// Builds a tokenizer from serialized Hugging Face tokenizer JSON.
    fn from_json_str(json: PyBackedStr, py: Python<'_>) -> PyResult<Self> {
        py.allow_threads(|| {
            let config =
                serde_json::from_str(&json).map_err(|e| PyValueError::new_err(e.to_string()))?;
            Self::constructPythonTokenizer(config)
        })
    }

    /// The current post-processor, or ``None`` if none is configured.
    ///
    /// The returned object's ``__str__`` yields its JSON representation,
    /// so ``str(tokenizer.post_processor)`` round-trips through the setter.
    #[getter]
    fn post_processor(&self, py: Python<'_>) -> PyResult<PyObject> {
        match &self.read().post_processor {
            None => Ok(py.None()),
            Some(config) => Py::new(
                py,
                PyPostProcessor {
                    config: config.clone(),
                },
            )
            .map(|p| p.into_any()),
        }
    }

    /// Serialize the saved source with live settings at the output boundary.
    fn _serialize(&self, source: &str, pretty: bool) -> PyResult<String> {
        #[derive(Serialize)]
        struct SavedTokenizer<'a> {
            #[serde(flatten)]
            source: serde_json::Map<String, serde_json::Value>,
            #[serde(flatten)]
            state: &'a TokenizerState,
        }

        let mut source: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(source).map_err(|e| PyValueError::new_err(e.to_string()))?;
        for field in ["truncation", "padding", "post_processor"] {
            source.remove(field);
        }
        let saved = SavedTokenizer {
            source,
            state: &self.read(),
        };
        if pretty {
            serde_json::to_string_pretty(&saved)
        } else {
            serde_json::to_string(&saved)
        }
        .map_err(|e| PyValueError::new_err(e.to_string()))
    }

    /// Set the post-processor.
    ///
    /// Accepts anything whose ``str()`` yields a valid post-processor JSON —
    /// including our own ``PostProcessor`` objects and ``tokenizers.processors.*``
    /// objects from the HuggingFace tokenizers library.
    #[setter]
    fn set_post_processor(&self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let config =
            if value.is_none() {
                None
            } else if let Ok(processor) = value.extract::<PyRef<'_, PyPostProcessor>>() {
                Some(processor.config.clone())
            } else {
                let json = match value
                    .call_method0("__getstate__")
                    .and_then(|state| state.extract::<Vec<u8>>())
                {
                    Ok(bytes) => String::from_utf8(bytes).map_err(|e| {
                        PyValueError::new_err(format!("non-UTF-8 processor state: {e}"))
                    })?,
                    Err(_) => value.str()?.to_cow()?.into_owned(),
                };
                Some(serde_json::from_str(&json).map_err(|e| {
                    PyValueError::new_err(format!("invalid post-processor JSON: {e}"))
                })?)
            };
        self.write().update_post_processor(config)
    }

    /// Enables per-encoding truncation for later encode calls.
    #[pyo3(signature = (max_length, stride = 0, strategy = "longest_first", direction = "right"))]
    fn enable_truncation(
        &self,
        max_length: usize,
        stride: usize,
        strategy: &str,
        direction: &str,
    ) -> PyResult<()> {
        let trunc = TruncationParams {
            max_length,
            stride,
            strategy: parse_truncation_strategy(strategy)?,
            direction: parse_direction(direction)?,
        };
        validate_truncation(&trunc)?;
        self.write().truncation = Some(trunc);
        Ok(())
    }

    /// Disables configured truncation.
    fn no_truncation(&self) {
        self.write().truncation = None;
    }

    /// Returns the active truncation settings, or `None`.
    #[getter]
    fn truncation(&self, py: Python<'_>) -> PyResult<PyObject> {
        match &self.read().truncation {
            None => Ok(py.None()),
            Some(t) => {
                let d = PyDict::new(py);
                d.set_item("max_length", t.max_length)?;
                d.set_item("stride", t.stride)?;
                d.set_item("strategy", t.strategy.as_str())?;
                d.set_item("direction", t.direction.as_str())?;
                Ok(d.into())
            }
        }
    }

    /// Enables padding for later batch encode calls.
    #[pyo3(signature = (direction = "right", pad_id = 0, pad_type_id = 0, pad_token = "[PAD]", length = None, pad_to_multiple_of = None))]
    fn enable_padding(
        &self,
        direction: &str,
        pad_id: u32,
        pad_type_id: u32,
        pad_token: &str,
        length: Option<usize>,
        pad_to_multiple_of: Option<usize>,
    ) -> PyResult<()> {
        self.write().padding = Some(PaddingParams {
            direction: parse_direction(direction)?,
            pad_id,
            pad_type_id,
            pad_token: pad_token.to_string(),
            strategy: length.map_or(PaddingStrategy::BatchLongest, PaddingStrategy::Fixed),
            pad_to_multiple_of,
        });
        Ok(())
    }

    /// Disables configured padding.
    fn no_padding(&self) {
        self.write().padding = None;
    }

    /// Returns the active padding settings, or `None`.
    #[getter]
    fn padding(&self, py: Python<'_>) -> PyResult<PyObject> {
        match &self.read().padding {
            None => Ok(py.None()),
            Some(p) => {
                let d = PyDict::new(py);
                d.set_item("direction", p.direction.as_str())?;
                d.set_item("pad_id", p.pad_id)?;
                d.set_item("pad_type_id", p.pad_type_id)?;
                d.set_item("pad_token", &p.pad_token)?;
                d.set_item("length", p.length())?;
                d.set_item("pad_to_multiple_of", p.pad_to_multiple_of)?;
                Ok(d.into())
            }
        }
    }

    /// Run the full encoding pipeline.
    ///
    /// Truncation and padding configured via `enable_truncation` /
    /// `enable_padding` are applied before returning. `pair` encodes a second
    /// sequence through the configured pair post-processing; truncation is not
    /// supported for pairs.
    #[pyo3(signature = (input, add_special_tokens = true, *, pair = None))]
    fn encode(
        &self,
        input: PyBackedStr,
        add_special_tokens: bool,
        pair: Option<PyBackedStr>,
        py: Python<'_>,
    ) -> PyResult<Py<PyEncoding>> {
        if pair.is_some() && self.read().truncation.is_some() {
            return Err(PyNotImplementedError::new_err(
                "pair encoding does not support truncation; call no_truncation() first",
            ));
        }
        // Release state before reacquiring the GIL: a setter may hold the GIL while waiting for state.
        let encode = || {
            let state = self.read();
            if let Some(pair) = pair.as_deref() {
                let processed = state.encode_pair(&input, pair, add_special_tokens)?;
                let target = state.pad_target(processed.ids.len());
                return Ok(build_encoding(
                    Processed::Typed(processed),
                    2,
                    state.padding.as_ref(),
                    target,
                    false,
                ));
            }
            let (processed, truncated) = state.encode(&input, add_special_tokens)?;
            let target = state.pad_target(processed.len());
            Ok::<_, String>(build_encoding(
                processed,
                1,
                state.padding.as_ref(),
                target,
                truncated,
            ))
        };
        // A short input keeps the GIL: no setter can wait for state while this thread holds it.
        let encoding = if pair.is_none() && input.len() < GIL_RELEASE_MIN_ENCODE_BYTES {
            encode()
        } else {
            py.allow_threads(encode)
        }
        .map_err(PyValueError::new_err)?;
        Py::new(py, encoding)
    }

    /// Encode a batch of inputs in parallel.
    ///
    /// Truncation is applied per-sequence; padding (if enabled) pads the
    /// batch to a uniform length.
    #[pyo3(signature = (inputs, add_special_tokens = true))]
    fn encode_batch(
        &self,
        inputs: Vec<PyBackedStr>,
        add_special_tokens: bool,
        py: Python<'_>,
    ) -> PyResult<Vec<Py<PyEncoding>>> {
        let encodings = py
            .allow_threads(|| {
                let state = self.read();
                let batch = state.encode_batch(&inputs, add_special_tokens)?;
                let pad_target = state.padding.as_ref().map(|_| {
                    let max_len = batch
                        .iter()
                        .map(|(processed, _)| processed.len())
                        .max()
                        .unwrap_or(0);
                    state.pad_target(max_len)
                });
                Ok::<Vec<_>, String>(
                    batch
                        .into_iter()
                        .map(|(processed, truncated)| {
                            let target = pad_target.unwrap_or(processed.len());
                            build_encoding(processed, 1, state.padding.as_ref(), target, truncated)
                        })
                        .collect(),
                )
            })
            .map_err(PyValueError::new_err)?;
        encodings
            .into_iter()
            .map(|encoding| Py::new(py, encoding))
            .collect()
    }

    /// Encode a batch of sequence pairs in parallel.
    ///
    /// Truncation is not supported for pairs; padding (if enabled) pads the
    /// batch to a uniform length.
    #[pyo3(signature = (inputs, add_special_tokens = true))]
    fn encode_pair_batch(
        &self,
        inputs: Vec<(PyBackedStr, PyBackedStr)>,
        add_special_tokens: bool,
        py: Python<'_>,
    ) -> PyResult<Vec<Py<PyEncoding>>> {
        if self.read().truncation.is_some() {
            return Err(PyNotImplementedError::new_err(
                "pair encoding does not support truncation; call no_truncation() first",
            ));
        }
        let encodings = py
            .allow_threads(|| {
                let state = self.read();
                state.reject_pair_truncation()?;
                let rows = state
                    .inner
                    .encode_pair_batch(&inputs, add_special_tokens)
                    .map_err(|e| e.to_string())?;
                let pad_target = state.padding.as_ref().map(|_| {
                    let max_len = rows.iter().map(|p| p.ids.len()).max().unwrap_or(0);
                    state.pad_target(max_len)
                });
                Ok::<Vec<_>, String>(
                    rows.into_iter()
                        .map(|processed| {
                            let target = pad_target.unwrap_or(processed.ids.len());
                            build_encoding(
                                Processed::Typed(processed),
                                2,
                                state.padding.as_ref(),
                                target,
                                false,
                            )
                        })
                        .collect(),
                )
            })
            .map_err(PyValueError::new_err)?;
        encodings
            .into_iter()
            .map(|encoding| Py::new(py, encoding))
            .collect()
    }

    /// Encode a batch into packed token IDs and cumulative row offsets.
    ///
    /// This keeps per-token Python objects out of high-throughput corpus work.
    /// Padding is intentionally omitted because offsets already delimit rows.
    #[pyo3(signature = (inputs, add_special_tokens = true))]
    fn encode_batch_flat<'py>(
        &self,
        inputs: Vec<PyBackedStr>,
        add_special_tokens: bool,
        py: Python<'py>,
    ) -> PyResult<(Bound<'py, PyBytes>, Bound<'py, PyBytes>)> {
        let (ids, offsets) = py
            .allow_threads(|| {
                let state = self.read();
                let (ids, lengths) = if state.truncation.is_some() {
                    let rows = state.encode_batch_ids(&inputs, add_special_tokens)?;
                    let lengths: Vec<usize> = rows.iter().map(|(ids, _)| ids.len()).collect();
                    let mut ids = Vec::with_capacity(lengths.iter().sum());
                    for (row, _) in rows {
                        ids.extend(row);
                    }
                    (ids, lengths)
                } else {
                    state
                        .inner
                        .encode_batch_ragged(&inputs, add_special_tokens)
                        .map_err(|error| error.to_string())?
                };
                let mut offsets = Vec::with_capacity(lengths.len() + 1);
                let mut total = 0u64;
                offsets.push(0u64);
                for length in lengths {
                    total += length as u64;
                    offsets.push(total);
                }
                Ok::<_, String>((ids, offsets))
            })
            .map_err(PyValueError::new_err)?;

        let id_bytes = unsafe {
            std::slice::from_raw_parts(ids.as_ptr().cast::<u8>(), ids.len() * size_of::<u32>())
        };
        let offset_bytes = unsafe {
            std::slice::from_raw_parts(
                offsets.as_ptr().cast::<u8>(),
                offsets.len() * size_of::<u64>(),
            )
        };
        Ok((PyBytes::new(py, id_bytes), PyBytes::new(py, offset_bytes)))
    }

    /// Apply the post-processor to an existing encoding or encoding pair.
    ///
    /// When `add_special_tokens` is true the post-processor inserts special
    /// tokens (BOS/EOS/etc.). A `pair` encoding routes through the configured
    /// pair post-processing.
    #[pyo3(signature = (encoding, pair = None, add_special_tokens = true))]
    fn post_process(
        &self,
        encoding: Py<PyEncoding>,
        pair: Option<Py<PyEncoding>>,
        add_special_tokens: bool,
        py: Python<'_>,
    ) -> PyResult<Py<PyEncoding>> {
        if let Some(pair) = pair {
            let state = self.read();
            // Hugging Face truncates inside post_process; reject rather than diverge.
            if state.truncation.is_some() {
                return Err(PyNotImplementedError::new_err(
                    "pair post-processing does not support truncation; call no_truncation() first",
                ));
            }
            let first = encoding.borrow(py);
            let second = pair.borrow(py);
            let processor = state.inner.post_processor();
            let combined = state.inner.post_process_pair(
                first.ids.clone(),
                second.ids.clone(),
                add_special_tokens,
            );
            let mut processed = PyEncoding::from_processed(combined, 2);
            processed.truncated = first.truncated || second.truncated;
            if processor.is_none()
                && first.type_ids.len() == first.ids.len()
                && second.type_ids.len() == second.ids.len()
            {
                processed.type_ids = first.type_ids.concatenated(&second.type_ids);
            }

            // Freshly encoded rows already have the masks produced by the core.
            let default_masks = |enc: &PyEncoding| {
                matches!(enc.attention_mask, Metadata::Repeated { value: 1, len } if len == enc.ids.len())
                    && matches!(enc.special_tokens_mask, Metadata::Repeated { value: 0, len } if len == enc.ids.len())
            };
            let aligned_masks = |enc: &PyEncoding| {
                enc.attention_mask.len() == enc.ids.len()
                    && enc.special_tokens_mask.len() == enc.ids.len()
            };
            if (default_masks(&first) && default_masks(&second))
                || !aligned_masks(&first)
                || !aligned_masks(&second)
            {
                return Py::new(py, processed);
            }

            match processor {
                None | Some(PostProcessor::ByteLevel) => {
                    // The output keeps both rows in order without inserting tokens.
                    processed.attention_mask =
                        first.attention_mask.concatenated(&second.attention_mask);
                    processed.special_tokens_mask = first
                        .special_tokens_mask
                        .concatenated(&second.special_tokens_mask);
                }
                Some(PostProcessor::TemplateProcessing(_)) => {
                    // Replay positions, not token values: templates can reorder or
                    // duplicate inputs, and token IDs can equal special IDs.
                    let split = first.ids.len();
                    if let Some(len) = split
                        .checked_add(second.ids.len())
                        .and_then(|len| u32::try_from(len).ok())
                    {
                        let markers = state.inner.post_process_pair(
                            (0..split as u32).collect(),
                            (split as u32..len).collect(),
                            add_special_tokens,
                        );
                        let mut attention = Vec::with_capacity(markers.ids.len());
                        let mut mask = Vec::with_capacity(markers.ids.len());
                        for (id, special) in
                            markers.ids.into_iter().zip(markers.special_tokens_mask)
                        {
                            let index = id as usize;
                            if special == 1 {
                                attention.push(1);
                                mask.push(1);
                            } else {
                                let (source, pos) = if index < split {
                                    (&*first, index)
                                } else {
                                    (&*second, index - split)
                                };
                                attention.push(source.attention_mask.at(pos));
                                mask.push(source.special_tokens_mask.at(pos));
                            }
                        }
                        processed.attention_mask = Metadata::Values(attention);
                        processed.special_tokens_mask = Metadata::Values(mask);
                    }
                }
                // Chained templates need piece-preserving processing (issue #78).
                Some(PostProcessor::Sequence(_)) => {}
            }
            return Py::new(py, processed);
        }
        let (ids, attention, input_mask, sequence_ids, word_ids, truncated) = {
            let enc = encoding.borrow(py);
            (
                enc.ids.clone(),
                enc.attention_mask.to_vec(),
                enc.special_tokens_mask.to_vec(),
                enc._sequence_ids.clone(),
                enc._word_ids.clone(),
                enc.truncated,
            )
        };
        // Applied at both flag values: templates stamp type IDs even without specials.
        let mut meta = self.read().inner.post_process_meta(ids, add_special_tokens);
        // When the length is unchanged, Hugging Face keeps the caller's per-token
        // metadata under the stamped type IDs (e.g. padding attention and mask).
        let preserved = (attention.len() == meta.ids.len() && input_mask.len() == meta.ids.len())
            .then(|| {
                for (stamped, input) in meta.special_tokens_mask.iter_mut().zip(&input_mask) {
                    *stamped = (*stamped).max(*input);
                }
                attention
            });
        let mut processed = PyEncoding::from_processed(meta, 1);
        if let Some(attention) = preserved {
            processed.attention_mask = Metadata::Values(attention);
            processed._sequence_ids = sequence_ids;
            processed._word_ids = word_ids;
        }
        processed.truncated = truncated;
        Py::new(py, processed)
    }

    /// Returns how many tokens single-sequence post-processing adds.
    fn num_special_tokens_to_add(&self, is_pair: bool) -> usize {
        let state = self.read();
        if is_pair {
            state
                .inner
                .post_process_pair(Vec::new(), Vec::new(), true)
                .ids
                .len()
        } else {
            state.inner.post_process(Vec::new(), true).len()
        }
    }

    /// Decode a list of token strings back into text using the decoder pipeline.
    ///
    /// This is what `convert_tokens_to_string` needs: token strings (e.g.
    /// "Ġhello") → decoded text (" hello").  The decoder (e.g. ByteLevel)
    /// is applied exactly as during normal `decode`.
    fn decode_tokens(&self, tokens: Vec<String>) -> PyResult<String> {
        self.read()
            .inner
            .decode_tokens(tokens)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    /// Decodes token IDs into text.
    ///
    /// `ids` is a list of integers, or any other iterable of them except `str`.
    #[pyo3(signature = (ids, skip_special_tokens = false))]
    fn decode(
        &self,
        ids: &Bound<'_, PyAny>,
        skip_special_tokens: bool,
        py: Python<'_>,
    ) -> PyResult<String> {
        // Lists short enough to decode under the GIL fit a stack buffer.
        let mut stack = [0u32; GIL_RELEASE_MIN_DECODE_IDS];
        let mut heap = Vec::new();
        let filled = match ids
            .downcast_exact::<PyList>()
            .map(|list| (list, list.len()))
        {
            Ok((list, len)) if len < stack.len() => {
                fill_ids(list, &mut stack[..len]).map(|()| &stack[..len])
            }
            _ => extend_ids(ids, &mut heap).map(|()| heap.as_slice()),
        };
        let ids = filled.map_err(|error| argument_error(py, "ids", error))?;
        // Releasing the GIL costs more than it saves on trivial rows, so only
        // long rows hand the interpreter to other threads.
        if ids.len() < GIL_RELEASE_MIN_DECODE_IDS {
            return self
                .read()
                .inner
                .decode(ids, skip_special_tokens)
                .map_err(|error| PyValueError::new_err(error.to_string()));
        }
        py.allow_threads(|| {
            self.read()
                .inner
                .decode(ids, skip_special_tokens)
                .map_err(|error| error.to_string())
        })
        .map_err(PyValueError::new_err)
    }

    /// Decodes every token-ID row in order, in parallel across large batches.
    ///
    /// `sentences` is any iterable of rows; each row is a list of integers, or
    /// any other iterable of them except `str`.
    #[pyo3(signature = (sentences, skip_special_tokens = false))]
    fn decode_batch<'py>(
        &self,
        sentences: &Bound<'py, PyAny>,
        skip_special_tokens: bool,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyList>> {
        let (ids, ends) =
            flatten_rows(sentences).map_err(|error| argument_error(py, "sentences", error))?;
        if ids.len() < GIL_RELEASE_MIN_DECODE_BATCH_IDS {
            // Too little work to release the GIL: each row becomes a Python
            // string as soon as it is decoded.
            let mut texts = Vec::with_capacity(ends.len());
            let state = self.read();
            let mut start = 0;
            for &end in &ends {
                let text = state
                    .inner
                    .decode(&ids[start..end], skip_special_tokens)
                    .map_err(|error| PyValueError::new_err(error.to_string()))?;
                texts.push(PyString::new(py, &text));
                start = end;
            }
            // Allocating the list can run finalizers, which may want the state lock.
            drop(state);
            return PyList::new(py, texts);
        }
        let texts = py
            .allow_threads(|| {
                let mut start = 0;
                let rows: Vec<&[u32]> = ends
                    .iter()
                    .map(|&end| {
                        let row = &ids[start..end];
                        start = end;
                        row
                    })
                    .collect();
                self.read()
                    .inner
                    .decode_batch(&rows, skip_special_tokens)
                    .map_err(|error| error.to_string())
            })
            .map_err(PyValueError::new_err)?;
        PyList::new(py, texts)
    }

    /// Returns the ID for exact token text, if present.
    fn token_to_id(&self, token: &str) -> Option<u32> {
        self.read().inner.token_to_id(token)
    }

    /// Returns the token text for an ID, if present.
    fn id_to_token(&self, id: u32) -> Option<String> {
        self.read().inner.id_to_token(id).map(String::from)
    }

    /// Returns the model vocabulary size including added tokens.
    #[getter]
    fn vocab_size(&self) -> usize {
        self.read().inner.vocab_size()
    }
}

/// Python binding for [`snaptokens::DecodeStream`].
///
/// Drop-in replacement for `tokenizers.decoders.DecodeStream`. Accepts both a
/// bare `snaptokens.Tokenizer` and any shim that stores one in `._fast`
/// (e.g. `_TokenizerShim`).
#[pyclass(name = "DecodeStream", module = "snaptokens._native")]
struct PyDecodeStream {
    inner: snaptokens::DecodeStream,
    /// Tokenizer object passed to the last `step`, if any.
    source: Option<Py<PyAny>>,
    /// Fast tokenizer resolved from `source`, so `_fast` is looked up once.
    fast: Option<Py<PyTokenizer>>,
}

impl PyDecodeStream {
    /// Returns the fast tokenizer behind `tokenizer`, reusing the cached one
    /// while the caller keeps passing the same object.
    ///
    /// Borrows the cache instead of cloning the handle, so a repeated step
    /// touches no reference count.
    fn resolve<'a>(
        source: &mut Option<Py<PyAny>>,
        fast: &'a mut Option<Py<PyTokenizer>>,
        tokenizer: &Bound<'_, PyAny>,
    ) -> PyResult<&'a PyTokenizer> {
        if !source
            .as_ref()
            .is_some_and(|source| source.as_ptr() == tokenizer.as_ptr())
        {
            let resolved = tokenizer
                .extract::<Py<PyTokenizer>>()
                .or_else(|_| tokenizer.getattr("_fast")?.extract::<Py<PyTokenizer>>())?;
            *source = Some(tokenizer.clone().unbind());
            *fast = Some(resolved);
        }
        Ok(fast
            .as_ref()
            .expect("a cached source always has its fast tokenizer")
            .get())
    }
}

#[pymethods]
impl PyDecodeStream {
    /// Starts a stream, optionally seeded with prompt token IDs.
    #[new]
    #[pyo3(signature = (ids = None, skip_special_tokens = false))]
    fn new(ids: Option<Vec<u32>>, skip_special_tokens: bool) -> Self {
        Self {
            inner: snaptokens::DecodeStream::new(ids.unwrap_or_default(), skip_special_tokens),
            source: None,
            fast: None,
        }
    }

    /// Appends one ID or a list of IDs and returns newly completed text, if any.
    #[pyo3(signature = (tokenizer, id))]
    fn step<'py>(
        &mut self,
        tokenizer: &Bound<'py, PyAny>,
        id: &Bound<'py, PyAny>,
        py: Python<'py>,
    ) -> PyResult<Option<Bound<'py, PyString>>> {
        // An exact list is never an `int`, so short ones skip both the failed
        // integer conversion and the heap vector.
        let mut stack = [0u32; MAX_STACK_STEP_IDS];
        let heap: Vec<u32>;
        let new_ids = match id.downcast_exact::<PyList>() {
            Ok(list) if list.len() <= stack.len() => {
                let new_ids = &mut stack[..list.len()];
                fill_ids(list, new_ids)?;
                &*new_ids
            }
            _ => match id.extract::<u32>() {
                Ok(single) => {
                    stack[0] = single;
                    &stack[..1]
                }
                Err(_) => {
                    heap = id.extract()?;
                    &heap
                }
            },
        };
        // Completed text becomes a Python string straight from the stream's bytes.
        let emit = move |text: &str| PyString::new(py, text);
        // A repeated tokenizer object still holds the tokenizer the stream
        // shares its decode table with, so the step takes no lock.
        if self
            .source
            .as_ref()
            .is_some_and(|source| source.as_ptr() == tokenizer.as_ptr())
            && let Some(text) = self.inner.step_cached_with(new_ids, emit)
        {
            return Ok(text);
        }
        let state = Self::resolve(&mut self.source, &mut self.fast, tokenizer)?.read();
        self.inner
            .step_with(&state.inner, new_ids, emit)
            .map_err(PyValueError::new_err)
    }
}

/// Native classes backing the public `snaptokens` Python package.
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyEncoding>()?;
    m.add_class::<PyPostProcessor>()?;
    m.add_class::<PyTokenizer>()?;
    m.add_class::<PyDecodeStream>()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_pad_applies_pad_type_id() {
        let mut enc = PyEncoding::new(vec![10u32, 20, 30], None);
        enc.pad(5, "right", 0u32, 1u32, "[PAD]").unwrap();

        assert_eq!(enc.ids, vec![10u32, 20, 30, 0, 0]);
        assert_eq!(enc.attention_mask(), vec![1u32, 1, 1, 0, 0]);
        assert_eq!(
            enc.type_ids(),
            vec![0u32, 0, 0, 1, 1],
            "padded positions should carry pad_type_id=1 in type_ids"
        );
    }

    #[test]
    fn encode_batch_pad_type_id_applied_to_type_ids() {
        let pad = PaddingParams {
            direction: Direction::Right,
            pad_id: 0,
            pad_type_id: 1,
            pad_token: "[PAD]".to_string(),
            strategy: PaddingStrategy::BatchLongest,
            pad_to_multiple_of: None,
        };
        let enc = build_encoding(
            Processed::Zero(vec![10u32, 20, 30]),
            1,
            Some(&pad),
            5,
            false,
        );

        assert_eq!(enc.ids, vec![10u32, 20, 30, 0, 0]);
        assert_eq!(enc.attention_mask(), vec![1u32, 1, 1, 0, 0]);
        assert_eq!(enc.type_ids(), vec![0u32, 0, 0, 1, 1]);
    }

    #[test]
    fn build_encoding_left_padding_applies_pad_type_id() {
        let pad = PaddingParams {
            direction: Direction::Left,
            pad_id: 0,
            pad_type_id: 7,
            pad_token: "[PAD]".to_string(),
            strategy: PaddingStrategy::BatchLongest,
            pad_to_multiple_of: None,
        };
        let enc = build_encoding(
            Processed::Zero(vec![10u32, 20, 30]),
            1,
            Some(&pad),
            5,
            false,
        );

        assert_eq!(enc.ids, vec![0u32, 0, 10, 20, 30]);
        assert_eq!(enc.attention_mask(), vec![0u32, 0, 1, 1, 1]);
        assert_eq!(enc.type_ids(), vec![7u32, 7, 0, 0, 0]);
    }
}

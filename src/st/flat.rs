//! Fixed-width little-endian snapshot sections. No runtime struct layout is on disk.
//!
//! Each array starts with a u32 element count, followed by packed elements.
//! Reads are bounded by the checked envelope before allocating; the checksum
//! covers exactly the bytes consumed, not a second read of the file.
use std::io::{Read, Write};

use crate::Error;

const BLOCK_BYTES: usize = 64 * 1024;

pub(crate) struct FlatReader<R> {
    input: R,
    remaining: usize,
    allocation_left: usize,
    hash: blake3::Hasher,
    block: Box<[u8]>,
}

impl<R: Read> FlatReader<R> {
    pub(crate) fn new(input: R, payload_len: usize) -> Self {
        Self {
            input,
            remaining: payload_len,
            allocation_left: super::MAX_FILE_BYTES,
            hash: blake3::Hasher::new(),
            block: vec![0; BLOCK_BYTES].into_boxed_slice(),
        }
    }

    pub(crate) fn finish(mut self, expected: &[u8]) -> Result<(), Error> {
        if self.remaining != 0 || self.input.read(&mut [0])? != 0 {
            return Err(Error::St("trailing payload bytes".into()));
        }
        if self.hash.finalize().as_bytes() != expected {
            return Err(Error::St("payload checksum mismatch".into()));
        }
        Ok(())
    }

    pub(crate) fn word(&mut self) -> Result<u32, Error> {
        let mut bytes = [0; 4];
        self.validate_size(4)?;
        self.input.read_exact(&mut bytes)?;
        self.hash.update(&bytes);
        self.remaining -= 4;
        Ok(u32::from_le_bytes(bytes))
    }

    pub(crate) fn bytes(&mut self) -> Result<Vec<u8>, Error> {
        let len = self.word()? as usize;
        self.validate_size(len)?;
        self.claim::<u8>(len)?;
        let mut bytes = vec![0; len];
        self.input.read_exact(&mut bytes)?;
        self.hash.update(&bytes);
        self.remaining -= len;
        Ok(bytes)
    }

    pub(crate) fn array<T, const N: usize>(
        &mut self,
        decode: impl Fn(&[u8; N]) -> T,
    ) -> Result<Vec<T>, Error> {
        let len = self.array_count::<N>()?;
        self.claim::<T>(len)?;
        let mut values = Vec::with_capacity(len);
        self.read_elements::<N>(len, |items| values.extend(items.iter().map(&decode)))?;
        Ok(values)
    }

    pub(crate) fn slotted_array<T: Copy, const N: usize>(
        &mut self,
        mask: &SlotMask,
        empty: T,
        decode: impl Fn(&[u8; N]) -> T,
    ) -> Result<Vec<T>, Error> {
        let len = self.array_count::<N>()?;
        if len != mask.occupied {
            return Err(Error::St("flat table occupancy mismatch".into()));
        }
        // Expand directly into the final columns, without holding an intermediate
        // encoded file, slot-number table, or compact column in memory.
        self.claim::<T>(mask.capacity)?;
        let mut values = vec![empty; mask.capacity];
        let mut slots = mask.slots();
        self.read_elements::<N>(len, |items| {
            for item in items {
                // Exact occupied count and in-range positions were checked when
                // reading the mask. Column lengths must equal that count.
                let slot = slots.next().unwrap();
                values[slot] = decode(item);
            }
        })?;
        Ok(values)
    }

    /// Decode packed occupied rows into their final, properly aligned Rust storage.
    pub(crate) fn packed_rows<T: Copy, const N: usize>(
        &mut self,
        lengths: &[u8],
        empty: T,
        mut decode: impl FnMut(&mut T, usize, &[u8; N]),
    ) -> Result<Vec<T>, Error> {
        let count = self.array_count::<N>()?;
        if lengths.iter().map(|&n| n as usize).sum::<usize>() != count {
            return Err(Error::St("flat row occupancy mismatch".into()));
        }
        self.claim::<T>(lengths.len())?;
        let mut rows = vec![empty; lengths.len()];
        let mut occupied = rows.iter_mut().zip(lengths).filter(|(_, n)| **n != 0);
        let mut row = occupied.next();
        let mut slot = 0;
        self.read_elements::<N>(count, |items| {
            for item in items {
                let (target, n) = row.as_mut().unwrap();
                decode(target, slot, item);
                slot += 1;
                if slot == **n as usize {
                    row = occupied.next();
                    slot = 0;
                }
            }
        })?;
        Ok(rows)
    }

    fn array_count<const N: usize>(&mut self) -> Result<usize, Error> {
        let len = self.word()? as usize;
        self.validate_size(len.checked_mul(N).ok_or_else(invalid_section)?)?;
        Ok(len)
    }

    fn read_elements<const N: usize>(
        &mut self,
        len: usize,
        mut consume: impl FnMut(&[[u8; N]]),
    ) -> Result<(), Error> {
        // All callers checked this multiplication against the envelope.
        let nbytes = len * N;
        let block_bytes = (BLOCK_BYTES / N) * N;
        let mut left = nbytes;
        while left != 0 {
            let read_len = left.min(block_bytes);
            let block = &mut self.block[..read_len];
            self.input.read_exact(block)?;
            self.hash.update(block);
            consume(block.as_chunks::<N>().0);
            left -= read_len;
        }
        self.remaining -= nbytes;
        Ok(())
    }

    fn claim<T>(&mut self, len: usize) -> Result<(), Error> {
        self.allocation_left = len
            .checked_mul(size_of::<T>())
            .and_then(|bytes| self.allocation_left.checked_sub(bytes))
            .ok_or_else(|| Error::St("flat snapshot allocation exceeds the limit".into()))?;
        Ok(())
    }

    fn validate_size(&self, len: usize) -> Result<(), Error> {
        if len > self.remaining {
            return Err(invalid_section());
        }
        Ok(())
    }
}

fn invalid_section() -> Error {
    Error::St("flat section exceeds the payload length".into())
}

pub(crate) struct FlatWriter<W> {
    output: W,
    len: usize,
    hash: blake3::Hasher,
    block: Box<[u8]>,
}

impl<W: Write> FlatWriter<W> {
    pub(crate) fn new(output: W) -> Self {
        Self {
            output,
            len: 0,
            hash: blake3::Hasher::new(),
            block: vec![0; BLOCK_BYTES].into_boxed_slice(),
        }
    }

    pub(crate) fn finish(mut self) -> Result<(usize, blake3::Hash), Error> {
        self.output.flush()?;
        Ok((self.len, self.hash.finalize()))
    }

    pub(crate) fn word(&mut self, value: u32) -> Result<(), Error> {
        let bytes = value.to_le_bytes();
        self.grow(bytes.len())?;
        self.output.write_all(&bytes)?;
        self.hash.update(&bytes);
        Ok(())
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.write_count(bytes.len())?;
        self.grow(bytes.len())?;
        self.output.write_all(bytes)?;
        self.hash.update(bytes);
        Ok(())
    }

    pub(crate) fn array<const N: usize>(
        &mut self,
        values: impl ExactSizeIterator<Item = [u8; N]>,
    ) -> Result<(), Error> {
        self.counted_array(values.len(), values)
    }

    pub(crate) fn counted_array<const N: usize>(
        &mut self,
        count: usize,
        values: impl Iterator<Item = [u8; N]>,
    ) -> Result<(), Error> {
        self.write_count(count)?;
        self.grow(count.checked_mul(N).ok_or_else(invalid_section)?)?;
        let (elements, _) = self.block.as_chunks_mut::<N>();
        let mut buffered = 0;
        let mut left = count;
        for value in values {
            left = left.checked_sub(1).ok_or_else(invalid_section)?;
            elements[buffered] = value;
            buffered += 1;
            if buffered == elements.len() {
                let bytes = elements.as_flattened();
                self.output.write_all(bytes)?;
                self.hash.update(bytes);
                buffered = 0;
            }
        }
        if left != 0 {
            return Err(invalid_section());
        }
        let bytes = elements[..buffered].as_flattened();
        self.output.write_all(bytes)?;
        self.hash.update(bytes);
        Ok(())
    }

    fn write_count(&mut self, len: usize) -> Result<(), Error> {
        self.word(u32::try_from(len).map_err(|_| invalid_section())?)
    }

    fn grow(&mut self, bytes: usize) -> Result<(), Error> {
        self.len = self
            .len
            .checked_add(bytes)
            .filter(|&len| len <= super::MAX_FILE_BYTES - super::HEADER_LEN)
            .ok_or_else(invalid_section)?;
        Ok(())
    }
}

/// One validated occupancy bitmap, shared between the key and value columns.
pub(crate) struct SlotMask {
    capacity: usize,
    occupied: usize,
    bits: Vec<u8>,
}

impl SlotMask {
    pub(crate) fn read(input: &mut FlatReader<impl Read>) -> Result<Self, Error> {
        let mask = Self::read_bits(input)?;
        let expected_capacity = if mask.occupied == 0 {
            0
        } else {
            mask.occupied
                .checked_mul(2)
                .and_then(usize::checked_next_power_of_two)
                .ok_or_else(invalid_section)?
        };
        if mask.capacity != expected_capacity {
            return Err(Error::St("flat slot mask capacity mismatch".into()));
        }
        Ok(mask)
    }

    pub(crate) fn read_shaped(
        input: &mut FlatReader<impl Read>,
        capacity: usize,
    ) -> Result<Self, Error> {
        let mask = Self::read_bits(input)?;
        if mask.capacity != capacity {
            return Err(Error::St("flat shaped mask capacity mismatch".into()));
        }
        Ok(mask)
    }

    fn read_bits(input: &mut FlatReader<impl Read>) -> Result<Self, Error> {
        let capacity = input.word()? as usize;
        let bits = input.bytes()?;
        if bits.len() != capacity.div_ceil(8)
            || (!capacity.is_multiple_of(8)
                && bits.last().is_some_and(|last| last >> (capacity % 8) != 0))
        {
            return Err(Error::St("invalid flat slot mask".into()));
        }
        let occupied = bits.iter().map(|b| b.count_ones() as usize).sum();
        Ok(Self {
            capacity,
            occupied,
            bits,
        })
    }

    fn slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.bits.iter().enumerate().flat_map(|(i, &bits)| {
            let mut bits = bits;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(i * 8 + bit)
            })
        })
    }

    pub(crate) fn write(
        out: &mut FlatWriter<impl Write>,
        capacity: u32,
        slots: &[u32],
    ) -> Result<(), Error> {
        let mut bits = vec![0; (capacity as usize).div_ceil(8)];
        for &slot in slots {
            bits[slot as usize / 8] |= 1 << (slot % 8);
        }
        out.word(capacity)?;
        out.bytes(&bits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_columns_require_exact_occupancy_and_in_range_bits() {
        let mut bytes = Vec::new();
        let mut writer = FlatWriter::new(&mut bytes);
        SlotMask::write(&mut writer, 8, &[1, 4, 7]).unwrap();
        writer
            .array([11u32, 44, 77].into_iter().map(u32::to_le_bytes))
            .unwrap();
        let (len, hash) = writer.finish().unwrap();
        let mut reader = FlatReader::new(bytes.as_slice(), len);
        let mask = SlotMask::read(&mut reader).unwrap();
        let column = reader
            .slotted_array(&mask, 0, |b| u32::from_le_bytes(*b))
            .unwrap();
        assert_eq!(column, [0, 11, 0, 0, 44, 0, 0, 77]);
        reader.finish(hash.as_bytes()).unwrap();

        let mut wrong_len = bytes.clone();
        wrong_len[9..13].copy_from_slice(&2u32.to_le_bytes());
        let mut reader = FlatReader::new(wrong_len.as_slice(), len);
        let mask = SlotMask::read(&mut reader).unwrap();
        assert!(
            reader
                .slotted_array(&mask, 0, |b| u32::from_le_bytes(*b))
                .is_err()
        );

        // Two low slots in a four-slot mask are valid; bit 7 is not addressable.
        let corrupt = [4u8, 0, 0, 0, 1, 0, 0, 0, 0b1000_0001];
        assert!(SlotMask::read(&mut FlatReader::new(corrupt.as_slice(), corrupt.len())).is_err());
    }
}

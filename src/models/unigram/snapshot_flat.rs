use std::io::{Read, Write};

use crate::{
    Error,
    st::flat::{FlatReader, FlatWriter},
};

use super::UnigramSnapshot;

impl UnigramSnapshot {
    pub(crate) fn write_flat(&self, out: &mut FlatWriter<impl Write>) -> Result<(), Error> {
        out.word(self.unk_id.unwrap_or(u32::MAX))?;
        out.word(self.byte_fallback.into())?;
        let mut arena = Vec::new();
        let mut offsets = vec![0u32];
        for (piece, _) in &self.vocab {
            arena.extend_from_slice(piece.as_bytes());
            offsets.push(u32::try_from(arena.len()).map_err(|_| bad_arena())?);
        }
        out.bytes(&arena)?;
        out.array(offsets.into_iter().map(u32::to_le_bytes))?;
        out.array(self.vocab.iter().map(|(_, score)| score.to_le_bytes()))?;
        Ok(())
    }

    pub(crate) fn read_flat(input: &mut FlatReader<impl Read>) -> Result<Self, Error> {
        let unk = input.word()?;
        let byte_fallback = match input.word()? {
            0 => false,
            1 => true,
            _ => return Err(Error::St("unknown flat Unigram flags".into())),
        };
        let arena = input.bytes()?;
        let offsets = input.array(|n| u32::from_le_bytes(*n))?;
        let scores = input.array(|n| f64::from_le_bytes(*n))?;
        if offsets.len().checked_sub(1) != Some(scores.len())
            || offsets.first() != Some(&0)
            || offsets.last().copied().map(|n| n as usize) != Some(arena.len())
        {
            return Err(bad_arena());
        }
        let text = std::str::from_utf8(&arena).map_err(|_| bad_arena())?;
        let vocab = offsets
            .windows(2)
            .zip(scores)
            .map(|(pair, score)| {
                let piece = text
                    .get(pair[0] as usize..pair[1] as usize)
                    .ok_or_else(bad_arena)?;
                Ok((piece.to_owned(), score))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            vocab,
            unk_id: (unk != u32::MAX).then_some(unk),
            byte_fallback,
        })
    }
}

fn bad_arena() -> Error {
    Error::St("invalid flat Unigram vocabulary arena".into())
}

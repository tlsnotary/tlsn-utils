// Copyright (c) 2019 Parity Technologies (UK) Ltd.
// Modifications Copyright (c) 2026 TLSNotary
//
// Licensed under the Apache License, Version 2.0 or MIT license, at your
// option.
//
// A copy of the Apache License, Version 2.0 is included in the software as
// LICENSE-APACHE and a copy of the MIT license is included in the software
// as LICENSE-MIT. You may also obtain a copy of the Apache License, Version 2.0
// at https://www.apache.org/licenses/LICENSE-2.0 and a copy of the MIT license
// at https://opensource.org/licenses/MIT.

use std::collections::VecDeque;

/// Small frames are coalesced into chunks of at most this many bytes.
///
/// Receive buffering must be proportional to buffered payload bytes, not to
/// the number of DATA frames: a peer can split its window into arbitrarily
/// many tiny frames, and one allocation per frame would amplify memory use by
/// roughly two orders of magnitude. Frames at least this large are stored
/// directly, so their allocation is still proportional to their payload.
const MAX_CHUNK_SIZE: usize = 1024;

/// A sequence of [`Chunk`] values.
///
/// [`Chunks::len`] considers all [`Chunk`] elements and computes the total
/// result, i.e. the length of all bytes, by summing up the lengths of all
/// [`Chunk`] elements.
#[derive(Debug)]
pub(crate) struct Chunks {
    seq: VecDeque<Chunk>,
    len: usize,
}

impl Chunks {
    /// A new empty chunk list.
    pub(crate) fn new() -> Self {
        Chunks {
            seq: VecDeque::new(),
            len: 0,
        }
    }

    /// The total length of bytes yet-to-be-read in all `Chunk`s.
    pub(crate) fn len(&self) -> usize {
        self.len - self.seq.front().map(|c| c.offset()).unwrap_or(0)
    }

    /// Add a frame's bytes to the end, coalescing small frames into bounded
    /// chunks instead of allocating one chunk per frame.
    pub(crate) fn push(&mut self, x: Vec<u8>) {
        if x.is_empty() {
            return;
        }

        self.len += x.len();

        if x.len() < MAX_CHUNK_SIZE {
            let mut remaining = x.as_slice();
            while !remaining.is_empty() {
                if let Some(last) = self.seq.back_mut()
                    && last.bytes.len() < MAX_CHUNK_SIZE
                {
                    let space = MAX_CHUNK_SIZE - last.bytes.len();
                    let k = std::cmp::min(space, remaining.len());
                    last.bytes.extend_from_slice(&remaining[..k]);
                    remaining = &remaining[k..];
                    continue;
                }

                let k = std::cmp::min(MAX_CHUNK_SIZE, remaining.len());
                let mut bytes = Vec::with_capacity(MAX_CHUNK_SIZE);
                bytes.extend_from_slice(&remaining[..k]);
                self.seq.push_back(Chunk { bytes, read: 0 });
                remaining = &remaining[k..];
            }
        } else {
            // Large frames are already one allocation proportional to their
            // payload; avoid copying them.
            self.seq.push_back(Chunk { bytes: x, read: 0 });
        }
    }

    /// Remove and return the first chunk.
    pub(crate) fn pop(&mut self) -> Option<Chunk> {
        let chunk = self.seq.pop_front();
        self.len -= chunk.as_ref().map(|c| c.offset() + c.len()).unwrap_or(0);
        chunk
    }

    /// Get a mutable reference to the first chunk.
    pub(crate) fn front_mut(&mut self) -> Option<&mut Chunk> {
        self.seq.front_mut()
    }
}

/// A `Chunk` holds a slice of buffered bytes and a read offset into them.
#[derive(Debug)]
pub(crate) struct Chunk {
    bytes: Vec<u8>,
    /// Number of bytes at the start of `bytes` that have already been read.
    read: usize,
}

impl Chunk {
    /// Is this chunk empty?
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The remaining number of bytes in this `Chunk`.
    pub(crate) fn len(&self) -> usize {
        self.bytes.len() - self.read
    }

    /// The sum of bytes that have been read from this `Chunk`.
    pub(crate) fn offset(&self) -> usize {
        self.read
    }

    /// Move the read offset by `amount` bytes.
    pub(crate) fn advance(&mut self, amount: usize) {
        assert!({
            // the new position must not exceed the vector's length
            let pos = self.read.checked_add(amount);
            let max = self.bytes.len();
            pos.is_some() && pos <= Some(max)
        });

        self.read += amount;
    }
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[self.read..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_into(chunks: &mut Chunks, out: &mut Vec<u8>, buf: &mut [u8]) {
        while chunks.len() > 0 {
            let mut n = 0;
            while let Some(chunk) = chunks.front_mut() {
                if chunk.is_empty() {
                    let _ = chunks.pop();
                    continue;
                }
                let k = std::cmp::min(chunk.len(), buf.len() - n);
                buf[n..n + k].copy_from_slice(&chunk.as_ref()[..k]);
                n += k;
                chunk.advance(k);
                if n == buf.len() {
                    break;
                }
            }
            out.extend_from_slice(&buf[..n]);
            if chunks.front_mut().is_some_and(|chunk| chunk.is_empty()) {
                let _ = chunks.pop();
            }
        }
    }

    #[test]
    fn coalesces_small_frames_into_bounded_chunks() {
        let mut chunks = Chunks::new();
        let frames = 10 * MAX_CHUNK_SIZE + 17;
        for i in 0..frames {
            chunks.push(vec![(i % 251) as u8]);
        }

        assert_eq!(chunks.len(), frames);
        assert_eq!(chunks.seq.len(), frames.div_ceil(MAX_CHUNK_SIZE));
        assert!(
            chunks
                .seq
                .iter()
                .all(|chunk| chunk.bytes.capacity() <= MAX_CHUNK_SIZE)
        );

        let mut out = Vec::new();
        let mut buf = [0u8; 257];
        drain_into(&mut chunks, &mut out, &mut buf);
        assert_eq!(out.len(), frames);
        assert!(out.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8));
        assert_eq!(chunks.len(), 0);
        assert!(chunks.seq.is_empty());
    }

    #[test]
    fn preserves_order_across_large_and_small_frames() {
        let mut chunks = Chunks::new();
        let large = vec![7u8; MAX_CHUNK_SIZE + 1];
        chunks.push(vec![1, 2, 3]);
        chunks.push(large.clone());
        chunks.push(vec![4, 5]);

        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        drain_into(&mut chunks, &mut out, &mut buf);

        let mut expected = vec![1, 2, 3];
        expected.extend_from_slice(&large);
        expected.extend_from_slice(&[4, 5]);
        assert_eq!(out, expected);
        assert_eq!(chunks.len(), 0);
    }

    #[test]
    fn partial_reads_and_appends_keep_coalescing_bounded() {
        let mut chunks = Chunks::new();
        for _ in 0..MAX_CHUNK_SIZE {
            chunks.push(vec![9]);
        }

        let mut buf = [0u8; 100];
        let first = chunks.front_mut().expect("chunk");
        let k = std::cmp::min(first.len(), buf.len());
        buf[..k].copy_from_slice(&first.as_ref()[..k]);
        first.advance(k);

        // Appending more small frames must remain into the existing bounded
        // head chunk until it fills, rather than allocating a chunk per frame.
        for _ in 0..MAX_CHUNK_SIZE {
            chunks.push(vec![9]);
        }

        assert_eq!(chunks.len(), 2 * MAX_CHUNK_SIZE - k);
        assert!(chunks.seq.len() <= 2 * MAX_CHUNK_SIZE.div_ceil(MAX_CHUNK_SIZE));
    }
}

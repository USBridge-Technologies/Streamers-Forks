//! Contiguous pooled datagram slabs for zero-allocation packetization and single-`WSABUF` GSO.
//!
//! Every datagram in a Moonlight, PyroWave, or GF(2^16) FEC block has identical length
//! `stride = envelope + packet_size + 16`. Storing a block's datagrams back-to-back in one
//! contiguous `Vec<u8>` eliminates thousands of per-packet heap allocations per frame, keeps
//! FEC and AEAD sweeps sequential in L1/L2 cache, and lets Windows `WSASendMsg` UDP GSO
//! transmit a 64 KiB batch from one contiguous `WSABUF` instead of up to 64 scattered pointers.

use std::{collections::VecDeque, sync::Mutex};

/// Maximum bytes retained per recycled [`PacketSlab`] (4 MiB, covering 2,800+ MTU packets).
pub const RECYCLED_SLAB_MAX_BYTES: usize = 4 << 20;

/// Maximum total slab bytes retained across a sender's [`SlabPool`] (32 MiB).
pub const RECYCLED_SLAB_POOL_MAX_BYTES: usize = 32 << 20;

/// Contiguous storage for one video FEC block of `count` equal-sized datagrams (`stride` bytes each).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacketSlab {
    data: Vec<u8>,
    stride: usize,
    count: usize,
}

impl PacketSlab {
    /// Creates an empty slab with no allocation.
    pub fn new() -> Self {
        Self::default()
    }

    /// Prepares storage for `count` packets of `stride` bytes each, reusing the
    /// underlying allocation without zero-filling already-allocated bytes when
    /// callers overwrite every packet. Newly grown bytes are zero-initialized.
    pub fn prepare(&mut self, count: usize, stride: usize) {
        let needed = count
            .checked_mul(stride)
            .expect("packet slab size overflow");
        self.data.resize(needed, 0);
        self.stride = stride;
        self.count = count;
    }

    /// Number of valid packets currently stored in this slab.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the slab holds zero valid packets.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Fixed byte length of each packet in this slab.
    pub fn stride(&self) -> usize {
        self.stride
    }

    /// Contiguous byte backing for packets `0..self.len()`.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data[..self.count * self.stride]
    }

    /// Mutable contiguous byte backing for packets `0..self.len()`.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        let len = self.count * self.stride;
        &mut self.data[..len]
    }

    /// Packet at `index` (`0..self.len()`).
    pub fn packet(&self, index: usize) -> Option<&[u8]> {
        (index < self.count).then(|| {
            let start = index * self.stride;
            &self.data[start..start + self.stride]
        })
    }

    /// Contiguous slice covering packets `start..start + count`.
    pub fn range_bytes(&self, start: usize, count: usize) -> &[u8] {
        let begin = start * self.stride;
        let end = (start + count) * self.stride;
        &self.data[begin..end]
    }

    /// Allocated backing capacity in bytes.
    pub fn capacity_bytes(&self) -> usize {
        self.data.capacity()
    }

    /// Converts the slab into individual owned packet `Vec<u8>`s (for tests and legacy callers).
    pub fn to_vec_packets(&self) -> Vec<Vec<u8>> {
        (0..self.count)
            .map(|i| {
                let start = i * self.stride;
                self.data[start..start + self.stride].to_vec()
            })
            .collect()
    }

    /// Shrinks oversized burst slabs before returning them to a reuse pool.
    pub fn trim_for_pool(&mut self) {
        if self.data.capacity() > RECYCLED_SLAB_MAX_BYTES {
            self.count = 0;
            self.data.truncate(RECYCLED_SLAB_MAX_BYTES);
            self.data.shrink_to(RECYCLED_SLAB_MAX_BYTES);
        }
    }
}

/// Reusable FIFO pool of [`PacketSlab`]s shared between packetizer and paced transport threads.
#[derive(Default)]
pub struct SlabPool(Mutex<VecDeque<PacketSlab>>);

impl SlabPool {
    const KEEP: usize = 16;

    pub fn take(&self) -> PacketSlab {
        self.0.lock().unwrap().pop_front().unwrap_or_default()
    }

    pub fn give(&self, mut slab: PacketSlab) {
        if slab.capacity_bytes() == 0 {
            return;
        }
        slab.trim_for_pool();
        let mut slabs = self.0.lock().unwrap();
        let pooled_bytes: usize = slabs.iter().map(PacketSlab::capacity_bytes).sum();
        if slabs.len() < Self::KEEP
            && pooled_bytes.saturating_add(slab.capacity_bytes()) <= RECYCLED_SLAB_POOL_MAX_BYTES
        {
            slabs.push_back(slab);
            return;
        }
        drop(slabs);
        drop(slab);
    }

    pub(crate) fn unused(&self, mut slab: PacketSlab) {
        if slab.capacity_bytes() == 0 {
            return;
        }
        slab.trim_for_pool();
        let mut slabs = self.0.lock().unwrap();
        let pooled_bytes: usize = slabs.iter().map(PacketSlab::capacity_bytes).sum();
        if slabs.len() < Self::KEEP
            && pooled_bytes.saturating_add(slab.capacity_bytes()) <= RECYCLED_SLAB_POOL_MAX_BYTES
        {
            slabs.push_front(slab);
            return;
        }
        drop(slabs);
        drop(slab);
    }
}

//! GF(2^16) Leopard-RS video FEC for clients that negotiate it, and PyroWave's bitrate past
//! Moonlight's framing: the [`FecScheme`] a stream uses, the block plan, the packetizer
//! ([`VideoPacketizer::encode_gf16`]), and the bits-per-pixel rate with its 8 Gbit/s ceiling.
//!
//! Moonlight's GF(2^8) Cauchy code stops at 255 shards a block and four blocks a frame, about
//! 5.6 MB at 1392-byte packets: a 4K PyroWave frame past 2 Gbit/s does not fit. A client that
//! asks for GF(2^16) (`rubylight_protocol::fec_gf16`) gets blocks of up to 8192 data shards and up
//! to 16 blocks a frame; one that asks for nothing keeps [`FecScheme::Gf8`], the unchanged
//! [`VideoPacketizer::encode_recovery`].
//!
//! The erasure code is `reed-solomon-simd`, driven the way Punktfunk's GF(2^16) coder drives it
//! (`punktfunk-core/src/fec/gf16.rs`: a cached encoder reset per block, even shard lengths), and
//! the bits-per-pixel rate follows Punktfunk's `pyrowave::kbps_for`; both Copyright (c) 2026
//! unom - Enrico Bühler, used under MIT (<https://github.com/punktfunk/punktfunk>).
use anyhow::{Context, Result, anyhow, bail, ensure};
use reed_solomon_simd::ReedSolomonEncoder;
use std::cell::RefCell;

use crate::packet::{
    BlockPool, FrameOptions, PacketBlock, PacketSlab, PooledBlock, SlabPool, VideoPacketizer,
};
use crate::pyrowave::Payload;
pub use rubylight_protocol::fec_gf16::{
    ANNOUNCE_ATTRIBUTE, BlockHeader, DESCRIBE_ATTRIBUTE, HEADER_OFFSET, MAX_BLOCK_DATA_SHARDS,
    MAX_BLOCK_PARITY_SHARDS, MAX_BLOCKS, MAX_FRAME_SHARDS, MULTI_FEC_FLAG_GF16,
    MULTI_FEC_FLAGS_OFFSET, PAYLOAD_OFFSET, SERVERINFO_FIELD, SERVERINFO_VERSION, shard_bytes_ok,
    slice_bytes,
};

/// Moonlight's frame limit: 4092 shards (four blocks of 1023 indexes) of `packet_size - 16`.
const GF8_FRAME_SHARDS: usize = 4092;

/// The erasure code that frames a stream's video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FecScheme {
    /// Moonlight's GF(2^8) Cauchy Reed-Solomon: four blocks of 255 shards. Every stock client.
    #[default]
    Gf8,
    /// GF(2^16) Leopard-RS: up to [`MAX_BLOCKS`] blocks of [`MAX_BLOCK_DATA_SHARDS`] data shards,
    /// for a client that asked with [`ANNOUNCE_ATTRIBUTE`].
    Gf16,
}

impl FecScheme {
    /// The scheme of a stream whose host `offered` GF(2^16) framing and whose ANNOUNCE carried
    /// `announced` for [`ANNOUNCE_ATTRIBUTE`]. A client that sends nothing keeps
    /// [`FecScheme::Gf8`]; one that asks for what was not offered, or sends a value this version
    /// does not define, is refused, naming the attribute.
    pub fn negotiate(offered: bool, announced: Option<&str>) -> Result<Self> {
        match announced.map(str::trim) {
            None | Some("0") => Ok(Self::Gf8),
            Some("1") if offered => Ok(Self::Gf16),
            Some("1") => bail!("{ANNOUNCE_ATTRIBUTE} 1 was not offered"),
            Some(other) => bail!("invalid {ANNOUNCE_ATTRIBUTE} {other:?}"),
        }
    }

    /// The most data shards one frame takes.
    pub fn max_frame_shards(self) -> usize {
        match self {
            Self::Gf8 => GF8_FRAME_SHARDS,
            Self::Gf16 => MAX_FRAME_SHARDS,
        }
    }

    /// The largest encoded frame this scheme frames at `packet_size`, its 8-byte frame header
    /// excluded; 0 for a packet too small to carry any.
    pub fn max_frame_bytes(self, packet_size: usize) -> usize {
        self.max_frame_bytes_for_header(packet_size, 8)
    }

    /// The largest encoded frame this scheme frames at `packet_size` with a frame header of
    /// `header_bytes` (8, or 16 when capture-timing timestamps are appended).
    pub fn max_frame_bytes_for_header(self, packet_size: usize, header_bytes: usize) -> usize {
        let slice = match self {
            Self::Gf8 => packet_size.saturating_sub(16),
            Self::Gf16 => slice_bytes(packet_size).unwrap_or(0),
        };
        (slice * self.max_frame_shards()).saturating_sub(header_bytes)
    }
}

/// The parity a GF(2^16) frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gf16Fec {
    /// Parity shards per 100 data shards of each block, at most 100.
    pub percentage: usize,
    /// The fewest parity shards a block with any parity gets (the client's
    /// `minRequiredFecPackets`), never more than its data shards.
    pub minimum: usize,
}

impl Gf16Fec {
    /// The parity the packetizer's own `fec_percent` and `min_fec` ask for.
    pub fn of(packetizer: &VideoPacketizer) -> Self {
        Self {
            percentage: packetizer.fec_percent,
            minimum: packetizer.min_fec,
        }
    }

    /// Parity shards of a block of `data` shards.
    pub fn parity(&self, data: usize) -> usize {
        if data == 0 || self.percentage == 0 {
            return 0;
        }
        (data * self.percentage)
            .div_ceil(100)
            .max(self.minimum.min(data))
            .min(MAX_BLOCK_PARITY_SHARDS)
    }
}

/// One GF(2^16) block: its data and parity shards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gf16Block {
    pub data: usize,
    pub parity: usize,
}

/// Target data shards per GF(2^16) block for low-latency early-block pipelining and L2 cache
/// locality. Larger frames split across up to [`MAX_BLOCKS`] blocks so block 0 hits the wire
/// in under 200 µs while later blocks encode; frames above `TARGET_BLOCK_DATA_SHARDS * MAX_BLOCKS`
/// still scale cleanly up to [`MAX_FRAME_SHARDS`] (`16 * 8192`).
pub const TARGET_BLOCK_DATA_SHARDS: usize = 512;

/// The blocks of a frame of `total_shards` data shards: pipelined at roughly
/// [`TARGET_BLOCK_DATA_SHARDS`] per block up to [`MAX_BLOCKS`], scaling to
/// [`MAX_BLOCK_DATA_SHARDS`] for huge frames. A frame past [`MAX_FRAME_SHARDS`] is refused.
pub fn plan(total_shards: usize, fec: Gf16Fec) -> Result<Vec<Gf16Block>> {
    ensure!(total_shards > 0, "empty GF(2^16) frame");
    ensure!(fec.percentage <= 100, "GF(2^16) parity above 100%");
    let min_blocks = total_shards.div_ceil(MAX_BLOCK_DATA_SHARDS);
    ensure!(
        min_blocks <= MAX_BLOCKS,
        "frame of {total_shards} shards exceeds {MAX_BLOCKS} GF(2^16) blocks"
    );
    let blocks = total_shards
        .div_ceil(TARGET_BLOCK_DATA_SHARDS)
        .min(MAX_BLOCKS)
        .max(min_blocks);
    let aligned = total_shards.div_ceil(blocks);
    Ok((0..blocks)
        .map(|block| total_shards.saturating_sub(block * aligned).min(aligned))
        .filter(|&data| data > 0)
        .map(|data| Gf16Block {
            data,
            parity: fec.parity(data),
        })
        .collect())
}

thread_local! {
    /// The packetizing thread's encoder, reset for each block's shape so its work space is
    /// reused, as Punktfunk's coder keeps one.
    static ENCODER: RefCell<Option<ReedSolomonEncoder>> = const { RefCell::new(None) };
}

/// Fills the parity shards `shards[data..]` from the data shards `shards[..data]`, over each
/// shard's bytes from `offset`. Every shard is the same length, and the coded part is an even
/// number of bytes.
pub fn encode_parity(shards: &mut [Vec<u8>], data: usize, offset: usize) -> Result<()> {
    ensure!(data > 0 && data <= shards.len(), "invalid GF(2^16) block");
    let parity = shards.len() - data;
    if parity == 0 {
        return Ok(());
    }
    let length = shards[0].len();
    ensure!(
        shards.iter().all(|shard| shard.len() == length) && length > offset,
        "GF(2^16) shards differ in length"
    );
    let bytes = length - offset;
    ensure!(
        shard_bytes_ok(bytes),
        "GF(2^16) shard payload must be an even number of bytes, not {bytes}"
    );
    let failed = |e: reed_solomon_simd::Error| anyhow!("GF(2^16) parity: {e}");
    ENCODER.with(|cell| {
        let mut cell = cell.borrow_mut();
        match cell.as_mut() {
            Some(encoder) => encoder.reset(data, parity, bytes).map_err(failed)?,
            None => *cell = Some(ReedSolomonEncoder::new(data, parity, bytes).map_err(failed)?),
        }
        let encoder = cell.as_mut().context("GF(2^16) encoder")?;
        let (originals, recovery) = shards.split_at_mut(data);
        for shard in originals.iter() {
            encoder
                .add_original_shard(&shard[offset..])
                .map_err(failed)?;
        }
        let result = encoder.encode().map_err(failed)?;
        let mut produced = 0;
        for (out, bytes) in recovery.iter_mut().zip(result.recovery_iter()) {
            out[offset..].copy_from_slice(bytes);
            produced += 1;
        }
        ensure!(produced == parity, "GF(2^16) parity count");
        Ok(())
    })
}

/// [`encode_parity`] over a contiguous [`PacketSlab`] backing slice of `(data + parity) * stride`
/// bytes, coding `offset..stride` of every shard.
pub fn encode_parity_slab(
    slab: &mut [u8],
    stride: usize,
    data: usize,
    parity: usize,
    offset: usize,
) -> Result<()> {
    ensure!(
        data > 0 && stride > offset && slab.len() >= (data + parity) * stride,
        "invalid GF(2^16) slab"
    );
    if parity == 0 {
        return Ok(());
    }
    let bytes = stride - offset;
    ensure!(
        shard_bytes_ok(bytes),
        "GF(2^16) shard payload must be an even number of bytes, not {bytes}"
    );
    let failed = |e: reed_solomon_simd::Error| anyhow!("GF(2^16) parity: {e}");
    ENCODER.with(|cell| {
        let mut cell = cell.borrow_mut();
        match cell.as_mut() {
            Some(encoder) => encoder.reset(data, parity, bytes).map_err(failed)?,
            None => *cell = Some(ReedSolomonEncoder::new(data, parity, bytes).map_err(failed)?),
        }
        let encoder = cell.as_mut().context("GF(2^16) encoder")?;
        let (originals, recovery) = slab.split_at_mut(data * stride);
        for i in 0..data {
            encoder
                .add_original_shard(&originals[i * stride + offset..(i + 1) * stride])
                .map_err(failed)?;
        }
        let result = encoder.encode().map_err(failed)?;
        let mut produced = 0;
        for (i, parity_bytes) in result.recovery_iter().enumerate().take(parity) {
            recovery[i * stride + offset..(i + 1) * stride].copy_from_slice(parity_bytes);
            produced += 1;
        }
        ensure!(produced == parity, "GF(2^16) parity count");
        Ok(())
    })
}

impl VideoPacketizer {
    /// One frame framed with GF(2^16) FEC, for a stream that negotiated [`FecScheme::Gf16`]:
    /// the same RTP and Moonlight headers, sequence, frame index and encryption as
    /// [`Self::encode_recovery`], plus the [`MULTI_FEC_FLAG_GF16`] flag and a [`BlockHeader`] on
    /// every packet, and parity over the payload only. `payload` is the encoded picture, or a
    /// PyroWave container. The 8-byte frame header and the last packet's length are as Moonlight
    /// frames them.
    pub fn encode_gf16<'a>(
        &mut self,
        payload: impl Into<Payload<'a>>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
    ) -> Result<Vec<Vec<u8>>> {
        self.encode_gf16_with_options(
            payload,
            idr,
            after_invalidation,
            timestamp,
            latency_us,
            fec,
            FrameOptions::default(),
        )
    }

    /// [`Self::encode_gf16`] with [`FrameOptions`] (LTR `extra_flags` and optional ChaCha20 key).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_gf16_with_options<'a>(
        &mut self,
        payload: impl Into<Payload<'a>>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
        options: FrameOptions,
    ) -> Result<Vec<Vec<u8>>> {
        let (packet_count, _, mut next) = self.gf16_blocks_inner(
            payload.into(),
            idr,
            after_invalidation,
            timestamp,
            latency_us,
            fec,
            options,
        )?;
        let mut packets = Vec::with_capacity(packet_count);
        loop {
            let mut block = Vec::new();
            let filled = next(&mut block)?;
            if filled == 0 {
                break;
            }
            block.truncate(filled);
            packets.extend(block);
        }
        Ok(packets)
    }

    /// Build each GF(2^16) FEC block into reusable shard buffers (`shards[..filled]`),
    /// returning `(total_packets, block_plan, next_block)`. Returning `0` means the frame
    /// is finished. Existing shard buffers in `shards` are overwritten in place without
    /// per-frame allocation, matching [`Self::conventional_blocks_planned_with_options`].
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn gf16_blocks_with_options<'a>(
        &'a mut self,
        payload: impl Into<Payload<'a>>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
        options: FrameOptions,
    ) -> Result<(
        usize,
        Vec<Gf16Block>,
        impl FnMut(&mut PacketBlock) -> Result<usize> + 'a,
    )> {
        self.gf16_blocks_inner(
            payload.into(),
            idr,
            after_invalidation,
            timestamp,
            latency_us,
            fec,
            options,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn gf16_blocks_inner<'a>(
        &'a mut self,
        payload: Payload<'a>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
        options: FrameOptions,
    ) -> Result<(
        usize,
        Vec<Gf16Block>,
        impl FnMut(&mut PacketBlock) -> Result<usize> + 'a,
    )> {
        if !(256..=usize::from(rubylight_protocol::video_packet::MAX_VIDEO_PACKET))
            .contains(&self.packet_size)
        {
            bail!("invalid packetizer parameters");
        }
        let block_size = self.packet_size + 16;
        let slice = slice_bytes(self.packet_size).context("invalid packetizer parameters")?;
        ensure!(
            shard_bytes_ok(slice),
            "GF(2^16) shard payload must be an even number of bytes, not {slice}"
        );
        let header_len = crate::pyrowave::frame_header_bytes(options.capture_start_us.is_some());
        let payload_len = payload.len();
        ensure!(payload_len > 0, "encoded frame is empty");
        if payload_len > FecScheme::Gf16.max_frame_bytes_for_header(self.packet_size, header_len) {
            // As with Moonlight framing, a dropped frame still takes its index.
            self.frame = self.frame.wrapping_add(1);
            bail!("encoded frame exceeds the GF(2^16) frame limit");
        }
        let total = payload_len + header_len;
        let total_shards = total.div_ceil(slice);
        let blocks = plan(total_shards, fec)?;
        let packet_count: usize = blocks.iter().map(|b| b.data + b.parity).sum();
        let mut header_buf = [0u8; 16];
        header_buf[0] = 1;
        header_buf[1..3].copy_from_slice(&((latency_us / 100).min(65535) as u16).to_le_bytes());
        header_buf[3] = if idr {
            2
        } else if after_invalidation {
            5
        } else {
            1
        };
        let last = total % slice;
        header_buf[4..6]
            .copy_from_slice(&((if last == 0 { slice } else { last }) as u16).to_le_bytes());
        if let Some(ts) = options.capture_start_us {
            header_buf[8..16].copy_from_slice(&ts.to_le_bytes());
        }
        let sealer = self.video_sealer(options.chacha_key.as_ref());
        let envelope = if sealer.is_some() { 32 } else { 0 };
        let frame = self.frame;
        let block_count = blocks.len();
        let blocks_out = blocks.clone();
        let mut plan_iter = blocks.into_iter().enumerate();
        let mut cursor = payload.cursor();
        let mut first_shard = 0;
        let next = move |shards: &mut PacketBlock| -> Result<usize> {
            let Some((index, block)) = plan_iter.next() else {
                return Ok(0);
            };
            let count = block.data;
            let needed = count + block.parity;
            if shards.len() < needed {
                shards.resize_with(needed, Vec::new);
            }
            let active = &mut shards[..needed];
            for shard in active.iter_mut() {
                shard.resize(envelope + block_size, 0);
            }
            let header = &header_buf[..header_len];
            for (i, shard) in active.iter_mut().take(count).enumerate() {
                let s = &mut shard[envelope + PAYLOAD_OFFSET..];
                let offset = (first_shard + i) * slice;
                let h = header.len().saturating_sub(offset).min(slice);
                if h > 0 {
                    s[..h].copy_from_slice(&header[offset..offset + h]);
                }
                let begin = offset.saturating_sub(header.len());
                let n = (slice - h).min(payload_len.saturating_sub(begin));
                if n > 0 {
                    cursor.copy_to(begin, &mut s[h..h + n]);
                }
                // Clear trailing bytes left over when reusing a pooled shard buffer.
                s[h + n..].fill(0);
            }
            encode_parity(active, count, envelope + PAYLOAD_OFFSET)?;
            let base_seq = self.sequence;
            let base_iv = self.iv_counter;
            if sealer.is_some() {
                self.iv_counter = self
                    .iv_counter
                    .checked_add(needed as u64)
                    .context("video nonce exhausted")?;
            }
            let ts_bytes = timestamp.to_be_bytes();
            let frame_bytes = frame.to_le_bytes();
            let fec_field = ((fec.percentage as u32) << 4).to_le_bytes();
            let finalize_one = |i: usize, shard: &mut Vec<u8>| -> Result<()> {
                let s = &mut shard[envelope..];
                let sequence = base_seq.wrapping_add(i as u32);
                s[0] = 0x90;
                s[1] = 0;
                s[2..4].copy_from_slice(&(sequence as u16).to_be_bytes());
                s[4..8].copy_from_slice(&ts_bytes);
                s[8..16].fill(0);
                s[16..20].copy_from_slice(&(sequence << 8).to_le_bytes());
                s[20..24].copy_from_slice(&frame_bytes);
                // Picture data, the block's first and last data shard; parity carries none.
                s[24] = if i < count {
                    1 | if i == 0 { 4 } else { 0 } | if i == count - 1 { 2 } else { 0 }
                } else {
                    0
                };
                s[25] = options.extra_flags;
                s[MULTI_FEC_FLAGS_OFFSET] = 0x10 | MULTI_FEC_FLAG_GF16;
                s[27] = 0;
                s[28..32].copy_from_slice(&fec_field);
                let block_header = BlockHeader {
                    shard_index: i as u16,
                    data_shards: count as u16,
                    parity_shards: block.parity as u16,
                    block_index: index as u8,
                    block_count: block_count as u8,
                };
                s[HEADER_OFFSET..PAYLOAD_OFFSET].copy_from_slice(&block_header.encode());
                if let Some(sealer) = &sealer {
                    let mut iv = [0; 12];
                    iv[..8].copy_from_slice(&(base_iv + i as u64).to_le_bytes());
                    iv[11] = b'V';
                    let tag = sealer.seal(&iv, s)?;
                    shard[..12].copy_from_slice(&iv);
                    shard[12..16].copy_from_slice(&frame_bytes);
                    shard[16..32].copy_from_slice(&tag);
                }
                Ok(())
            };
            if sealer.is_some() && needed >= 96 {
                let chunks = (needed / 64)
                    .clamp(2, crate::packet::parallel_concurrency())
                    .min(needed);
                let per_chunk = needed.div_ceil(chunks);
                let actual = needed.div_ceil(per_chunk);
                let failed = std::sync::atomic::AtomicBool::new(false);
                let ptr = active.as_mut_ptr() as usize;
                crate::packet::parallel_for_each(actual, |c| {
                    let start_i = c * per_chunk;
                    let end_i = (start_i + per_chunk).min(needed);
                    for i in start_i..end_i {
                        // SAFETY: Disjoint `active[i]` element inside `active[..needed]`.
                        let shard = unsafe { &mut *(ptr as *mut Vec<u8>).add(i) };
                        if finalize_one(i, shard).is_err() {
                            failed.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                });
                ensure!(
                    !failed.load(std::sync::atomic::Ordering::Acquire),
                    "GF(2^16) video packet sealing failed"
                );
            } else {
                for (i, shard) in active.iter_mut().enumerate() {
                    finalize_one(i, shard)?;
                }
            }
            self.sequence = self.sequence.wrapping_add(needed as u32);
            if index == 0 {
                self.frame = self.frame.wrapping_add(1);
            }
            first_shard += count;
            Ok(needed)
        };
        Ok((packet_count, blocks_out, next))
    }

    /// Pooled iterator over GF(2^16) FEC blocks drawing reusable [`PacketBlock`]s from `pool`,
    /// mirroring [`Self::pyrowave_blocks_pooled_with_options`].
    #[allow(clippy::too_many_arguments)]
    pub fn gf16_blocks_pooled_with_options<'a>(
        &'a mut self,
        payload: impl Into<Payload<'a>>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
        pool: Option<&'a BlockPool>,
        options: FrameOptions,
    ) -> Result<(usize, impl Iterator<Item = Result<PooledBlock>> + 'a)> {
        let (packet_count, _, mut next) = self.gf16_blocks_inner(
            payload.into(),
            idr,
            after_invalidation,
            timestamp,
            latency_us,
            fec,
            options,
        )?;
        let blocks = std::iter::from_fn(move || {
            let mut packets = pool.map(BlockPool::take).unwrap_or_default();
            match next(&mut packets) {
                Ok(0) => {
                    if let Some(pool) = pool {
                        pool.unused(packets);
                    }
                    None
                }
                Ok(filled) => Some(Ok((packets, filled))),
                Err(error) => {
                    if let Some(pool) = pool {
                        pool.give(packets);
                    }
                    Some(Err(error))
                }
            }
        });
        Ok((packet_count, blocks))
    }

    /// Pooled iterator over GF(2^16) FEC blocks writing directly into contiguous [`PacketSlab`]s
    /// drawn from `pool` for zero per-packet heap allocations and single-`WSABUF` GSO.
    #[allow(clippy::too_many_arguments)]
    pub fn gf16_blocks_slab_pooled_with_options<'a>(
        &'a mut self,
        payload: impl Into<Payload<'a>>,
        idr: bool,
        after_invalidation: bool,
        timestamp: u32,
        latency_us: u64,
        fec: Gf16Fec,
        pool: Option<&'a SlabPool>,
        options: FrameOptions,
    ) -> Result<(usize, impl Iterator<Item = Result<PacketSlab>> + 'a)> {
        let payload = payload.into();
        if !(256..=usize::from(rubylight_protocol::video_packet::MAX_VIDEO_PACKET))
            .contains(&self.packet_size)
        {
            bail!("invalid packetizer parameters");
        }
        let block_size = self.packet_size + 16;
        let slice = slice_bytes(self.packet_size).context("invalid packetizer parameters")?;
        ensure!(
            shard_bytes_ok(slice),
            "GF(2^16) shard payload must be an even number of bytes, not {slice}"
        );
        let header_len = crate::pyrowave::frame_header_bytes(options.capture_start_us.is_some());
        let payload_len = payload.len();
        ensure!(payload_len > 0, "encoded frame is empty");
        if payload_len > FecScheme::Gf16.max_frame_bytes_for_header(self.packet_size, header_len) {
            self.frame = self.frame.wrapping_add(1);
            bail!("encoded frame exceeds the GF(2^16) frame limit");
        }
        let total = payload_len + header_len;
        let total_shards = total.div_ceil(slice);
        let blocks = plan(total_shards, fec)?;
        let packet_count: usize = blocks.iter().map(|b| b.data + b.parity).sum();
        let mut header_buf = [0u8; 16];
        header_buf[0] = 1;
        header_buf[1..3].copy_from_slice(&((latency_us / 100).min(65535) as u16).to_le_bytes());
        header_buf[3] = if idr {
            2
        } else if after_invalidation {
            5
        } else {
            1
        };
        let last = total % slice;
        header_buf[4..6]
            .copy_from_slice(&((if last == 0 { slice } else { last }) as u16).to_le_bytes());
        if let Some(ts) = options.capture_start_us {
            header_buf[8..16].copy_from_slice(&ts.to_le_bytes());
        }
        let sealer = self.video_sealer(options.chacha_key.as_ref());
        let envelope = if sealer.is_some() { 32 } else { 0 };
        let stride = envelope + block_size;
        let frame = self.frame;
        let block_count = blocks.len();
        let mut plan_iter = blocks.into_iter().enumerate();
        let mut cursor = payload.cursor();
        let mut first_shard = 0;
        let iter = std::iter::from_fn(move || {
            let (index, block) = plan_iter.next()?;
            let mut slab = pool.map(SlabPool::take).unwrap_or_default();
            let count = block.data;
            let needed = count + block.parity;
            slab.prepare(needed, stride);
            let raw = slab.as_bytes_mut();
            let header = &header_buf[..header_len];
            for i in 0..count {
                let s = &mut raw[i * stride + envelope + PAYLOAD_OFFSET..(i + 1) * stride];
                let offset = (first_shard + i) * slice;
                let h = header.len().saturating_sub(offset).min(slice);
                if h > 0 {
                    s[..h].copy_from_slice(&header[offset..offset + h]);
                }
                let begin = offset.saturating_sub(header.len());
                let n = (slice - h).min(payload_len.saturating_sub(begin));
                if n > 0 {
                    cursor.copy_to(begin, &mut s[h..h + n]);
                }
                s[h + n..].fill(0);
            }
            let res = (|| -> Result<()> {
                encode_parity_slab(raw, stride, count, block.parity, envelope + PAYLOAD_OFFSET)?;
                let base_seq = self.sequence;
                let base_iv = self.iv_counter;
                if sealer.is_some() {
                    self.iv_counter = self
                        .iv_counter
                        .checked_add(needed as u64)
                        .context("video nonce exhausted")?;
                }
                let ts_bytes = timestamp.to_be_bytes();
                let frame_bytes = frame.to_le_bytes();
                let fec_field = ((fec.percentage as u32) << 4).to_le_bytes();
                let finalize_one = |i: usize, shard: &mut [u8]| -> Result<()> {
                    let s = &mut shard[envelope..];
                    let sequence = base_seq.wrapping_add(i as u32);
                    s[0] = 0x90;
                    s[1] = 0;
                    s[2..4].copy_from_slice(&(sequence as u16).to_be_bytes());
                    s[4..8].copy_from_slice(&ts_bytes);
                    s[8..16].fill(0);
                    s[16..20].copy_from_slice(&(sequence << 8).to_le_bytes());
                    s[20..24].copy_from_slice(&frame_bytes);
                    s[24] = if i < count {
                        1 | if i == 0 { 4 } else { 0 } | if i == count - 1 { 2 } else { 0 }
                    } else {
                        0
                    };
                    s[25] = options.extra_flags;
                    s[MULTI_FEC_FLAGS_OFFSET] = 0x10 | MULTI_FEC_FLAG_GF16;
                    s[27] = 0;
                    s[28..32].copy_from_slice(&fec_field);
                    let block_header = BlockHeader {
                        shard_index: i as u16,
                        data_shards: count as u16,
                        parity_shards: block.parity as u16,
                        block_index: index as u8,
                        block_count: block_count as u8,
                    };
                    s[HEADER_OFFSET..PAYLOAD_OFFSET].copy_from_slice(&block_header.encode());
                    if let Some(sealer) = &sealer {
                        let mut iv = [0; 12];
                        iv[..8].copy_from_slice(&(base_iv + i as u64).to_le_bytes());
                        iv[11] = b'V';
                        let tag = sealer.seal(&iv, s)?;
                        shard[..12].copy_from_slice(&iv);
                        shard[12..16].copy_from_slice(&frame_bytes);
                        shard[16..32].copy_from_slice(&tag);
                    }
                    Ok(())
                };
                if sealer.is_some() && needed >= 96 {
                    let chunks = (needed / 64)
                        .clamp(2, crate::packet::parallel_concurrency())
                        .min(needed);
                    let per_chunk = needed.div_ceil(chunks);
                    let actual = needed.div_ceil(per_chunk);
                    let failed = std::sync::atomic::AtomicBool::new(false);
                    let ptr = raw.as_mut_ptr() as usize;
                    crate::packet::parallel_for_each(actual, |c| {
                        let start_i = c * per_chunk;
                        let end_i = (start_i + per_chunk).min(needed);
                        for i in start_i..end_i {
                            // SAFETY: Disjoint `i * stride..(i + 1) * stride` range within `raw`.
                            let shard = unsafe {
                                std::slice::from_raw_parts_mut(
                                    (ptr as *mut u8).add(i * stride),
                                    stride,
                                )
                            };
                            if finalize_one(i, shard).is_err() {
                                failed.store(true, std::sync::atomic::Ordering::Release);
                            }
                        }
                    });
                    ensure!(
                        !failed.load(std::sync::atomic::Ordering::Acquire),
                        "GF(2^16) video packet sealing failed"
                    );
                } else {
                    for i in 0..needed {
                        finalize_one(i, &mut raw[i * stride..(i + 1) * stride])?;
                    }
                }
                self.sequence = self.sequence.wrapping_add(needed as u32);
                if index == 0 {
                    self.frame = self.frame.wrapping_add(1);
                }
                first_shard += count;
                Ok(())
            })();
            match res {
                Ok(()) => Some(Ok(slab)),
                Err(error) => {
                    if let Some(pool) = pool {
                        pool.give(slab);
                    }
                    Some(Err(error))
                }
            }
        });
        Ok((packet_count, iter))
    }
}

/// The highest PyroWave bitrate a GF(2^16) stream may run at: 8 Gbit/s. Past Moonlight's
/// four blocks a frame is bounded by [`MAX_FRAME_SHARDS`] instead, which 8 Gbit/s at 30 fps
/// (33 MB a frame) fills to a fifth at 1392-byte packets.
pub const PYROWAVE_GF16_MAX_KBPS: u32 = 8_000_000;

/// The highest PyroWave bitrate for a stream's scheme: [`PYROWAVE_GF16_MAX_KBPS`] with
/// GF(2^16) framing, otherwise the negotiation's ceiling ([`crate::rtsp::MAX_BITRATE_KBPS`]).
pub fn pyrowave_max_kbps(scheme: FecScheme) -> u32 {
    match scheme {
        FecScheme::Gf8 => crate::rtsp::MAX_BITRATE_KBPS,
        FecScheme::Gf16 => PYROWAVE_GF16_MAX_KBPS,
    }
}

/// The fewest bits per pixel, in hundredths, a PyroWave quality may ask for: 0.5, Steam's
/// 500 Mbit/s ceiling at 4K120.
pub const BPP_FLOOR_X100: u16 = 50;
/// The most bits per pixel, in hundredths: 5.0, the project's clean-picture target below 1080p
/// ([`crate::pyrowave::recommended_kbps`]).
pub const BPP_MAX_X100: u16 = 500;

/// A client's asked quality in hundredths of a bit per pixel, held inside
/// [`BPP_FLOOR_X100`]..=[`BPP_MAX_X100`]; 0 asks nothing and leaves the host's own rate.
pub fn bpp_of_x100(x100: u16) -> Option<u16> {
    (x100 != 0).then(|| x100.clamp(BPP_FLOOR_X100, BPP_MAX_X100))
}

/// The PyroWave bitrate in kbit/s, rounded up, for `bpp_x100` hundredths of a bit per pixel of a
/// 4:2:0 8-bit picture of `width` x `height` at `fps_millihz`. 4:4:4 carries twice the samples
/// but costs 1.625 times, as chroma compresses better than luma; 10-bit planes add 15 %.
/// Unclamped and saturating: [`pyrowave_kbps`] bounds it.
pub fn bpp_kbps(
    width: u32,
    height: u32,
    fps_millihz: u32,
    chroma_444: bool,
    ten_bit: bool,
    bpp_x100: u16,
) -> u32 {
    let chroma: u128 = if chroma_444 { 1625 } else { 1000 };
    let depth: u128 = if ten_bit { 115 } else { 100 };
    // millihertz, hundredths of a bit, the two scales and bits per kilobit.
    let scale: u128 = 1000 * 100 * 1000 * 100 * 1000;
    [
        u128::from(height),
        u128::from(fps_millihz),
        u128::from(bpp_x100),
        chroma,
        depth,
    ]
    .into_iter()
    .try_fold(u128::from(width), u128::checked_mul)
    .map_or(u32::MAX, |product| {
        product.div_ceil(scale).min(u128::from(u32::MAX)) as u32
    })
}

/// [`bpp_kbps`] held to the stream's ceiling, [`pyrowave_max_kbps`].
pub fn pyrowave_kbps(
    width: u32,
    height: u32,
    fps_millihz: u32,
    chroma_444: bool,
    ten_bit: bool,
    bpp_x100: u16,
    scheme: FecScheme,
) -> u32 {
    bpp_kbps(width, height, fps_millihz, chroma_444, ten_bit, bpp_x100)
        .min(pyrowave_max_kbps(scheme))
}

#[cfg(test)]
mod tests;

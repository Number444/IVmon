use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const MAGIC: &[u8; 4] = b"VMON";
pub const FORMAT_VERSION: u8 = 1;

pub const CH_GPU: u32 = 1 << 0;
pub const CH_GPU_EXT: u32 = 1 << 1;
pub const CH_VRAM_PROC: u32 = 1 << 2;
pub const CH_RAM: u32 = 1 << 3;
pub const CH_CPU: u32 = 1 << 4;
pub const CH_FPS: u32 = 1 << 5;
pub const CH_ALL: u32 = CH_GPU | CH_GPU_EXT | CH_VRAM_PROC | CH_RAM | CH_CPU | CH_FPS;

const TAG_SAMPLE_BLOCK: u8 = 0x01;
const TAG_EVENT_BLOCK: u8 = 0x02;
const TAG_BLOCK_INDEX: u8 = 0x03;
const INDEX_FOOTER_MAGIC: &[u8; 4] = b"VIDX";

const MAX_META_LEN: usize = 16 * 1024 * 1024;
const MAX_PAYLOAD_LEN: usize = 64 * 1024 * 1024;
const MAX_RAW_LEN: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmonMeta {
    pub tool_version: String,
    pub start_epoch_ms: i64,
    pub start_ts: String,
    pub interval_ms: u32,
    pub slow_ms: u32,
    pub target_proc: Option<String>,
    pub target_pid: Option<u32>,
    pub gpu_name: Option<String>,
    pub card_total_mb: u32,
    pub luid: Option<String>,
    pub zstd_level: i32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Sample {
    pub t_ms: u64,
    pub dt_ms: u32,
    // CH_GPU
    pub card_used_mb: u32,
    // CH_GPU_EXT
    pub throttle_mask: u32,
    pub pcie_tx_kb: u32,
    pub pcie_rx_kb: u32,
    // CH_VRAM_PROC
    pub adapter_ded_mb: u32,
    pub target_local_mb: u32,
    pub target_shared_mb: u32,
    pub other_local_mb: u32,
    pub other_shared_mb: u32,
    // CH_RAM
    pub sys_ram_avail_mb: u32,
    pub target_ram_ws_mb: u32,
    pub target_ram_pm_mb: u32,
    pub target_handles: u32,
    // CH_FPS
    pub fps_dfps: u32,
    pub frame_ms_avg_d: u32,
    pub frame_ms_max_d: u32,
    // Compact u16/u8 fields (cuts Sample from 112 B -> 88 B, zero overflow risk)
    pub temp_c: u16,
    pub power_dw: u16,
    pub gpu_clock_mhz: u16,
    pub target_cpu_dpct: u16,
    pub present_count: u16,
    pub gpu_util_pct: u8,
    pub mem_util_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    pub t_ms: u64,
    pub kind: String,
    pub data: String,
}

#[derive(Debug, Clone)]
pub struct VmonData {
    pub channel_mask: u32,
    pub meta: VmonMeta,
    pub samples: Vec<Sample>,
    pub events: Vec<EventRecord>,
    #[allow(dead_code)]
    pub sample_blocks: usize,
    #[allow(dead_code)]
    pub event_blocks: usize,
    pub file_bytes: u64,
}

#[inline(always)]
fn le_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

#[inline(always)]
fn le_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[inline(always)]
fn le_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

#[inline]
fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline(always)]
fn decode_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let p = *pos;
    if p >= data.len() {
        return None;
    }
    let b0 = data[p];
    if b0 < 0x80 {
        *pos = p + 1;
        return Some(b0 as u64);
    }
    if p + 1 < data.len() {
        let b1 = data[p + 1];
        if b1 < 0x80 {
            *pos = p + 2;
            return Some(((b0 & 0x7F) as u64) | ((b1 as u64) << 7));
        }
    }
    let mut result = (b0 & 0x7F) as u64;
    let mut shift = 7u32;
    let mut idx = p + 1;
    while idx < data.len() {
        let b = data[idx];
        idx += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            *pos = idx;
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[inline]
fn zigzag_enc(d: i64) -> u64 {
    ((d << 1) ^ (d >> 63)) as u64
}

#[inline(always)]
fn zigzag_dec(u: u64) -> i64 {
    ((u >> 1) as i64) ^ (-((u & 1) as i64))
}

fn encode_column<F: Fn(&Sample) -> u32>(samples: &[Sample], getter: F, out: &mut Vec<u8>) {
    let mut prev: i64 = 0;
    for s in samples {
        let v = getter(s) as i64;
        let d = v - prev;
        prev = v;
        encode_varint(zigzag_enc(d), out);
    }
}

fn decode_column_into(data: &[u8], pos: &mut usize, n: usize, out: &mut Vec<u32>) -> bool {
    out.clear();
    if out.capacity() < n {
        out.reserve(n - out.capacity());
    }
    let mut p = *pos;
    let mut prev: i64 = 0;
    for _ in 0..n {
        let Some(zz) = decode_varint(data, &mut p) else {
            return false;
        };
        let v = prev.saturating_add(zigzag_dec(zz));
        prev = v;
        out.push(v.max(0) as u32);
    }
    *pos = p;
    true
}

#[inline]
fn decode_column_apply<F: FnMut(&mut Sample, u32)>(
    data: &[u8],
    pos: &mut usize,
    block: &mut [Sample],
    mut setter: F,
) -> bool {
    let mut p = *pos;
    let mut prev: i64 = 0;
    for s in block.iter_mut() {
        let Some(zz) = decode_varint(data, &mut p) else {
            return false;
        };
        let v = prev.saturating_add(zigzag_dec(zz));
        prev = v;
        setter(s, v.max(0) as u32);
    }
    *pos = p;
    true
}

#[inline]
pub(crate) fn active_column_count(channel_mask: u32) -> usize {
    let mut cols = 1usize; // dt_ms
    if channel_mask & CH_GPU != 0 {
        cols += 6;
    }
    if channel_mask & CH_GPU_EXT != 0 {
        cols += 3;
    }
    if channel_mask & CH_VRAM_PROC != 0 {
        cols += 5;
    }
    if channel_mask & CH_RAM != 0 {
        cols += 4;
    }
    if channel_mask & CH_CPU != 0 {
        cols += 1;
    }
    if channel_mask & CH_FPS != 0 {
        cols += 4;
    }
    cols
}

/// Encode a slice of samples into columnar delta + zigzag-varint bytes (also used by `bench`).
pub fn encode_samples_columnar(samples: &[Sample], channel_mask: u32, out: &mut Vec<u8>) {
    out.clear();
    let min_bytes = samples.len().saturating_mul(active_column_count(channel_mask));
    if out.capacity() < min_bytes {
        out.reserve(min_bytes - out.capacity());
    }
    let m = channel_mask;
    encode_column(samples, |s| s.dt_ms, out);
    if m & CH_GPU != 0 {
        encode_column(samples, |s| s.card_used_mb, out);
        encode_column(samples, |s| s.gpu_util_pct as u32, out);
        encode_column(samples, |s| s.mem_util_pct as u32, out);
        encode_column(samples, |s| s.temp_c as u32, out);
        encode_column(samples, |s| s.power_dw as u32, out);
        encode_column(samples, |s| s.gpu_clock_mhz as u32, out);
    }
    if m & CH_GPU_EXT != 0 {
        encode_column(samples, |s| s.throttle_mask, out);
        encode_column(samples, |s| s.pcie_tx_kb, out);
        encode_column(samples, |s| s.pcie_rx_kb, out);
    }
    if m & CH_VRAM_PROC != 0 {
        encode_column(samples, |s| s.adapter_ded_mb, out);
        encode_column(samples, |s| s.target_local_mb, out);
        encode_column(samples, |s| s.target_shared_mb, out);
        encode_column(samples, |s| s.other_local_mb, out);
        encode_column(samples, |s| s.other_shared_mb, out);
    }
    if m & CH_RAM != 0 {
        encode_column(samples, |s| s.sys_ram_avail_mb, out);
        encode_column(samples, |s| s.target_ram_ws_mb, out);
        encode_column(samples, |s| s.target_ram_pm_mb, out);
        encode_column(samples, |s| s.target_handles, out);
    }
    if m & CH_CPU != 0 {
        encode_column(samples, |s| s.target_cpu_dpct as u32, out);
    }
    if m & CH_FPS != 0 {
        encode_column(samples, |s| s.fps_dfps, out);
        encode_column(samples, |s| s.frame_ms_avg_d, out);
        encode_column(samples, |s| s.frame_ms_max_d, out);
        encode_column(samples, |s| s.present_count as u32, out);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockIndexEntry {
    pub file_offset: u64,
    pub start_t_ms: u32,
    pub end_t_ms: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct VmonInspectInfo {
    pub meta: VmonMeta,
    pub sample_count: usize,
    pub event_count: usize,
    pub block_count: usize,
    pub duration_ms: u32,
    pub file_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextBlockHeader {
    Sample {
        payload_len: usize,
    },
    Event {
        payload_len: usize,
    },
    Other {
        tag: u8,
        payload_len: usize,
    },
}

pub struct VmonWriter {
    writer: BufWriter<File>,
    channel_mask: u32,
    compressor: zstd::bulk::Compressor<'static>,
    raw_scratch: Vec<u8>,
    comp_scratch: Vec<u8>,
    bytes_written: u64,
    cur_t_ms: u64,
    block_index: Vec<BlockIndexEntry>,
    finished: bool,
    write_failed: bool,
    pub blocks_written: usize,
    pub total_samples: usize,
    pub total_events: usize,
}

impl VmonWriter {
    pub fn create(
        path: &Path,
        channel_mask: u32,
        meta: &VmonMeta,
        zstd_level: i32,
    ) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let mut writer = BufWriter::with_capacity(16 * 1024, file);

        let meta_bytes = serde_json::to_vec(meta)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        if meta_bytes.len() > MAX_META_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("meta_len {} exceeds {MAX_META_LEN} byte limit", meta_bytes.len()),
            ));
        }

        writer.write_all(MAGIC)?;
        writer.write_all(&[FORMAT_VERSION, 0u8])?;
        writer.write_all(&0u16.to_le_bytes())?;
        writer.write_all(&channel_mask.to_le_bytes())?;
        writer.write_all(&(meta_bytes.len() as u32).to_le_bytes())?;
        writer.write_all(&meta_bytes)?;
        writer.flush()?;

        // Reusable Zstd compressor with bounded 32 KB window (blocks are ~4-12 KB):
        // eliminates multi-MB CCtx alloc/free on every 10s flush with 0% ratio loss.
        let mut compressor = zstd::bulk::Compressor::new(zstd_level)?;
        let _ = compressor.set_parameter(zstd::zstd_safe::CParameter::WindowLog(15));

        Ok(Self {
            writer,
            channel_mask,
            compressor,
            raw_scratch: Vec::with_capacity(8 * 1024),
            comp_scratch: Vec::with_capacity(8 * 1024),
            bytes_written: 16 + meta_bytes.len() as u64,
            cur_t_ms: 0,
            block_index: Vec::new(),
            finished: false,
            write_failed: false,
            blocks_written: 0,
            total_samples: 0,
            total_events: 0,
        })
    }

    pub fn write_sample_block(&mut self, samples: &[Sample]) -> std::io::Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        encode_samples_columnar(samples, self.channel_mask, &mut self.raw_scratch);

        let bound = zstd::zstd_safe::compress_bound(self.raw_scratch.len());
        if self.comp_scratch.len() < bound {
            self.comp_scratch.resize(bound, 0);
        }
        let comp_len = self
            .compressor
            .compress_to_buffer(&self.raw_scratch, &mut self.comp_scratch)?;

        let file_offset = self.bytes_written;
        let start_t_ms = (self.cur_t_ms + samples[0].dt_ms as u64).min(u32::MAX as u64) as u32;
        let mut next_t_ms = self.cur_t_ms;
        for s in samples {
            next_t_ms = next_t_ms.saturating_add(s.dt_ms as u64);
        }
        let end_t_ms = next_t_ms.min(u32::MAX as u64) as u32;

        let payload_len = (8 + comp_len) as u32;
        if let Err(e) = (|| -> std::io::Result<()> {
            self.writer.write_all(&[TAG_SAMPLE_BLOCK])?;
            self.writer.write_all(&payload_len.to_le_bytes())?;
            self.writer.write_all(&(samples.len() as u32).to_le_bytes())?;
            self.writer
                .write_all(&(self.raw_scratch.len() as u32).to_le_bytes())?;
            self.writer.write_all(&self.comp_scratch[..comp_len])?;
            self.writer.flush()
        })() {
            self.write_failed = true;
            return Err(e);
        }

        self.cur_t_ms = next_t_ms;
        self.bytes_written += 5 + payload_len as u64;
        self.block_index.push(BlockIndexEntry {
            file_offset,
            start_t_ms,
            end_t_ms,
            count: samples.len() as u32,
        });
        self.blocks_written += 1;
        self.total_samples += samples.len();
        Ok(())
    }

    pub fn write_event_block(&mut self, events: &[EventRecord]) -> std::io::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.raw_scratch.clear();
        self.raw_scratch
            .extend_from_slice(&(events.len() as u32).to_le_bytes());
        for ev in events {
            let kb = ev.kind.as_bytes();
            let db = ev.data.as_bytes();
            let klen = kb.len().min(u16::MAX as usize) as u16;
            let dlen = db.len().min(u16::MAX as usize) as u16;
            self.raw_scratch.extend_from_slice(&ev.t_ms.to_le_bytes());
            self.raw_scratch.extend_from_slice(&klen.to_le_bytes());
            self.raw_scratch.extend_from_slice(&kb[..klen as usize]);
            self.raw_scratch.extend_from_slice(&dlen.to_le_bytes());
            self.raw_scratch.extend_from_slice(&db[..dlen as usize]);
        }

        let bound = zstd::zstd_safe::compress_bound(self.raw_scratch.len());
        if self.comp_scratch.len() < bound {
            self.comp_scratch.resize(bound, 0);
        }
        let comp_len = self
            .compressor
            .compress_to_buffer(&self.raw_scratch, &mut self.comp_scratch)?;

        let payload_len = (4 + comp_len) as u32;
        if let Err(e) = (|| -> std::io::Result<()> {
            self.writer.write_all(&[TAG_EVENT_BLOCK])?;
            self.writer.write_all(&payload_len.to_le_bytes())?;
            self.writer
                .write_all(&(self.raw_scratch.len() as u32).to_le_bytes())?;
            self.writer.write_all(&self.comp_scratch[..comp_len])?;
            self.writer.flush()
        })() {
            self.write_failed = true;
            return Err(e);
        }

        self.bytes_written += 5 + payload_len as u64;
        self.total_events += events.len();
        Ok(())
    }

    #[allow(dead_code)]
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }

    fn write_index_if_needed(&mut self) -> std::io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.write_failed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "skipping VIDX footer after prior write error",
            ));
        }

        let idx_offset = self.bytes_written;
        let entry_count = self.block_index.len() as u32;
        let payload_len = (4 + self.block_index.len() * 20 + 12) as u32;

        self.writer.write_all(&[TAG_BLOCK_INDEX])?;
        self.writer.write_all(&payload_len.to_le_bytes())?;
        self.writer.write_all(&entry_count.to_le_bytes())?;
        for e in &self.block_index {
            self.writer.write_all(&e.file_offset.to_le_bytes())?;
            self.writer.write_all(&e.start_t_ms.to_le_bytes())?;
            self.writer.write_all(&e.end_t_ms.to_le_bytes())?;
            self.writer.write_all(&e.count.to_le_bytes())?;
        }
        self.writer.write_all(&idx_offset.to_le_bytes())?;
        self.writer.write_all(INDEX_FOOTER_MAGIC)?;
        self.writer.flush()?;
        self.bytes_written += 5 + payload_len as u64;
        Ok(())
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        self.write_index_if_needed()
    }
}

impl Drop for VmonWriter {
    fn drop(&mut self) {
        let _ = self.write_index_if_needed();
    }
}

pub struct VmonStreamReader {
    reader: BufReader<File>,
    channel_mask: u32,
    meta: VmonMeta,
    file_bytes: u64,
    is_regular_file: bool,
    #[allow(dead_code)]
    header_end: u64,
    index: Option<Vec<BlockIndexEntry>>,
    decompressor: zstd::bulk::Decompressor<'static>,
    payload_buf: Vec<u8>,
    raw_buf: Vec<u8>,
    col_buf: Vec<u32>,
    cur_t_ms: u64,
    eof_or_truncated: bool,
}

impl VmonStreamReader {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let (is_regular_file, file_bytes) = file
            .metadata()
            .map(|m| (m.is_file(), m.len()))
            .unwrap_or((false, 0));
        let mut reader = BufReader::with_capacity(128 * 1024, file);

        let mut hdr = [0u8; 16];
        reader.read_exact(&mut hdr)?;
        if &hdr[0..4] != MAGIC {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid VMON magic bytes",
            ));
        }
        let version = hdr[4];
        if version != FORMAT_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported VMON version: {version}"),
            ));
        }
        let channel_mask = le_u32(&hdr, 8);
        let meta_len = le_u32(&hdr, 12) as usize;
        if meta_len > MAX_META_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("meta_len {meta_len} exceeds {MAX_META_LEN} byte limit"),
            ));
        }
        if is_regular_file && 16u64.saturating_add(meta_len as u64) > file_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated VMON metadata header",
            ));
        }
        let mut meta_buf = vec![0u8; meta_len];
        reader.read_exact(&mut meta_buf)?;
        let meta: VmonMeta = serde_json::from_slice(&meta_buf).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid metadata json: {e}"),
            )
        })?;
        let header_end = 16 + meta_len as u64;
        let index = Self::try_read_trailing_index(&mut reader, header_end, file_bytes)?;

        let decompressor = zstd::bulk::Decompressor::new()?;

        Ok(Self {
            reader,
            channel_mask,
            meta,
            file_bytes,
            is_regular_file,
            header_end,
            index,
            decompressor,
            payload_buf: Vec::with_capacity(16 * 1024),
            raw_buf: Vec::with_capacity(32 * 1024),
            col_buf: Vec::with_capacity(512),
            cur_t_ms: 0,
            eof_or_truncated: false,
        })
    }

    fn try_read_trailing_index(
        reader: &mut BufReader<File>,
        header_end: u64,
        file_bytes: u64,
    ) -> std::io::Result<Option<Vec<BlockIndexEntry>>> {
        // Minimum TAG_BLOCK_INDEX size: 5 (header) + 4 (count) + 12 (footer) = 21 bytes
        if file_bytes < header_end + 21 {
            return Ok(None);
        }

        let mut parsed = None;
        if reader.seek(SeekFrom::Start(file_bytes - 12)).is_ok() {
            let mut tail = [0u8; 12];
            if reader.read_exact(&mut tail).is_ok() && &tail[8..12] == INDEX_FOOTER_MAGIC {
                let idx_offset = le_u64(&tail, 0);
                if idx_offset >= header_end
                    && idx_offset.checked_add(21).is_some_and(|end| end <= file_bytes)
                    && reader.seek(SeekFrom::Start(idx_offset)).is_ok()
                {
                    let mut tag_len = [0u8; 5];
                    if reader.read_exact(&mut tag_len).is_ok() && tag_len[0] == TAG_BLOCK_INDEX {
                        let payload_len = le_u32(&tag_len, 1) as usize;
                        if payload_len >= 16
                            && payload_len <= MAX_PAYLOAD_LEN
                            && idx_offset
                                .checked_add(5 + payload_len as u64)
                                .is_some_and(|end| end == file_bytes)
                        {
                            let mut buf = vec![0u8; payload_len];
                            if reader.read_exact(&mut buf).is_ok() {
                                let count = le_u32(&buf, 0) as usize;
                                if count.saturating_mul(20).saturating_add(16) == payload_len {
                                    let mut entries = Vec::with_capacity(count);
                                    let mut pos = 4usize;
                                    let mut valid = true;
                                    let mut prev_offset = 0u64;
                                    let mut prev_end_t = 0u32;
                                    for i in 0..count {
                                        let file_offset = le_u64(&buf, pos);
                                        let start_t_ms = le_u32(&buf, pos + 8);
                                        let end_t_ms = le_u32(&buf, pos + 12);
                                        let bcount = le_u32(&buf, pos + 16);
                                        pos += 20;
                                        if file_offset < header_end
                                            || file_offset >= idx_offset
                                            || (i > 0 && file_offset <= prev_offset)
                                            || start_t_ms > end_t_ms
                                            || end_t_ms < prev_end_t
                                            || bcount as usize > MAX_RAW_LEN
                                        {
                                            valid = false;
                                            break;
                                        }
                                        prev_offset = file_offset;
                                        prev_end_t = end_t_ms;
                                        entries.push(BlockIndexEntry {
                                            file_offset,
                                            start_t_ms,
                                            end_t_ms,
                                            count: bcount,
                                        });
                                    }
                                    if valid {
                                        parsed = Some(entries);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        reader.seek(SeekFrom::Start(header_end))?;
        Ok(parsed)
    }

    #[inline]
    pub fn channel_mask(&self) -> u32 {
        self.channel_mask
    }

    #[inline]
    pub fn meta(&self) -> &VmonMeta {
        &self.meta
    }

    #[inline]
    pub fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    #[inline]
    pub fn block_index(&self) -> Option<&[BlockIndexEntry]> {
        self.index.as_deref()
    }

    #[inline]
    pub fn cur_t_ms(&self) -> u64 {
        self.cur_t_ms
    }

    /// Seek directly to the first sample block whose `end_t_ms >= target_t_ms` using the trailing index.
    /// Returns `Ok(true)` if an index was present and seek succeeded, `Ok(false)` if no index is present.
    pub fn seek_to_time_ms(&mut self, target_t_ms: u64) -> std::io::Result<bool> {
        let Some(ref idx) = self.index else {
            return Ok(false);
        };
        let block_i = idx.partition_point(|e| (e.end_t_ms as u64) < target_t_ms);
        if block_i >= idx.len() {
            self.reader.seek(SeekFrom::End(0))?;
            self.cur_t_ms = idx.last().map(|e| e.end_t_ms as u64).unwrap_or(0);
            self.eof_or_truncated = true;
            return Ok(true);
        }
        let entry = idx[block_i];
        if entry.file_offset < self.header_end || entry.file_offset >= self.file_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "block index entry offset out of bounds",
            ));
        }
        let prev_end = if block_i == 0 {
            0
        } else {
            idx[block_i - 1].end_t_ms as u64
        };
        self.reader.seek(SeekFrom::Start(entry.file_offset))?;
        self.cur_t_ms = prev_end;
        self.eof_or_truncated = false;
        Ok(true)
    }

    /// Reset cursor to the beginning of the block stream.
    #[allow(dead_code)]
    pub fn rewind(&mut self) -> std::io::Result<()> {
        self.reader.seek(SeekFrom::Start(self.header_end))?;
        self.cur_t_ms = 0;
        self.eof_or_truncated = false;
        Ok(())
    }

    pub fn next_block_header(&mut self) -> std::io::Result<Option<NextBlockHeader>> {
        if self.eof_or_truncated {
            return Ok(None);
        }
        let mut tag_len = [0u8; 5];
        match self.reader.read_exact(&mut tag_len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.eof_or_truncated = true;
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let tag = tag_len[0];
        let payload_len = le_u32(&tag_len, 1) as usize;
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("block payload_len {payload_len} exceeds {MAX_PAYLOAD_LEN} byte limit"),
            ));
        }
        let hdr = match tag {
            TAG_SAMPLE_BLOCK => NextBlockHeader::Sample { payload_len },
            TAG_EVENT_BLOCK => NextBlockHeader::Event { payload_len },
            _ => NextBlockHeader::Other { tag, payload_len },
        };
        Ok(Some(hdr))
    }

    pub fn skip_payload(&mut self, payload_len: usize) -> std::io::Result<()> {
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("block payload_len {payload_len} exceeds {MAX_PAYLOAD_LEN} byte limit"),
            ));
        }
        self.reader.seek_relative(payload_len as i64)
    }

    pub fn read_payload(&mut self, payload_len: usize) -> std::io::Result<bool> {
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("block payload_len {payload_len} exceeds {MAX_PAYLOAD_LEN} byte limit"),
            ));
        }
        if self.is_regular_file && payload_len > 64 * 1024 {
            let pos = self.reader.stream_position()?;
            if pos.saturating_add(payload_len as u64) > self.file_bytes {
                self.eof_or_truncated = true;
                return Ok(false);
            }
        }
        self.payload_buf.resize(payload_len, 0);
        match self.reader.read_exact(&mut self.payload_buf) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.eof_or_truncated = true;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn decompress_payload_into_raw(&mut self, header_bytes: usize, raw_len: usize) -> std::io::Result<usize> {
        if raw_len > MAX_RAW_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("block raw_len {raw_len} exceeds {MAX_RAW_LEN} byte limit"),
            ));
        }
        if self.payload_buf.len() <= header_bytes {
            self.eof_or_truncated = true;
            return Ok(usize::MAX);
        }
        let comp = &self.payload_buf[header_bytes..];
        if raw_len > 128 * 1024 {
            if let Ok(Some(content_size)) = zstd::zstd_safe::get_frame_content_size(comp) {
                if content_size > MAX_RAW_LEN as u64 || content_size > raw_len as u64 {
                    self.eof_or_truncated = true;
                    return Ok(usize::MAX);
                }
            }
        }
        if self.raw_buf.len() < raw_len {
            self.raw_buf.resize(raw_len, 0);
        }
        match self
            .decompressor
            .decompress_to_buffer(comp, &mut self.raw_buf[..raw_len])
        {
            Ok(written) => Ok(written),
            Err(_) => {
                self.eof_or_truncated = true;
                Ok(usize::MAX)
            }
        }
    }

    /// Decode the currently loaded `TAG_SAMPLE_BLOCK` payload and append samples to `out`.
    /// Returns `Ok(false)` on truncated/corrupt zstd payload (crash recovery).
    #[allow(dead_code)]
    pub fn decode_sample_block_append(&mut self, out: &mut Vec<Sample>) -> std::io::Result<bool> {
        self.decode_sample_block_inner(None, out).map(|(_, ok)| ok)
    }

    /// Clear `out` and decode the currently loaded `TAG_SAMPLE_BLOCK` payload into `out`.
    pub fn decode_sample_block_into(&mut self, out: &mut Vec<Sample>) -> std::io::Result<bool> {
        out.clear();
        self.decode_sample_block_inner(None, out).map(|(_, ok)| ok)
    }

    /// Clear `out` and decode the currently loaded `TAG_SAMPLE_BLOCK` payload only if its
    /// time range reaches `min_t_ms`; otherwise advances `cur_t_ms` using only `dt_ms`.
    pub fn decode_sample_block_if_reaches(
        &mut self,
        min_t_ms: u64,
        out: &mut Vec<Sample>,
    ) -> std::io::Result<bool> {
        out.clear();
        self.decode_sample_block_inner(Some(min_t_ms), out).map(|(_, ok)| ok)
    }

    /// Variant of `decode_sample_block_if_reaches` that also returns the block's sample count `n`
    /// even when the block falls completely before `min_t_ms` and is skipped without full column decode.
    pub fn decode_sample_block_if_reaches_counted(
        &mut self,
        min_t_ms: u64,
        out: &mut Vec<Sample>,
    ) -> std::io::Result<(usize, bool)> {
        out.clear();
        self.decode_sample_block_inner(Some(min_t_ms), out)
    }

    /// Decode only the `dt_ms` column of the currently loaded `TAG_SAMPLE_BLOCK` payload,
    /// advancing `cur_t_ms` and returning `(sample_count, true)` (or `(0, false)` if truncated).
    pub fn skip_sample_block_dt_only(&mut self) -> std::io::Result<(usize, bool)> {
        if self.payload_buf.len() < 8 {
            self.eof_or_truncated = true;
            return Ok((0, false));
        }
        let n = le_u32(&self.payload_buf, 0) as usize;
        let raw_len = le_u32(&self.payload_buf, 4) as usize;
        let min_raw = n.saturating_mul(active_column_count(self.channel_mask));
        if raw_len > MAX_RAW_LEN || min_raw > raw_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid sample block header bounds",
            ));
        }
        let written = self.decompress_payload_into_raw(8, raw_len)?;
        if written == usize::MAX {
            return Ok((0, false));
        }
        let raw = &self.raw_buf[..written];
        let mut pos = 0usize;
        if !decode_column_into(raw, &mut pos, n, &mut self.col_buf) {
            self.eof_or_truncated = true;
            return Ok((0, false));
        }
        for &dt in &self.col_buf {
            self.cur_t_ms = self.cur_t_ms.saturating_add(dt as u64);
        }
        Ok((n, true))
    }

    fn decode_sample_block_inner(
        &mut self,
        min_t_ms: Option<u64>,
        out: &mut Vec<Sample>,
    ) -> std::io::Result<(usize, bool)> {
        if self.payload_buf.len() < 8 {
            self.eof_or_truncated = true;
            return Ok((0, false));
        }
        let n = le_u32(&self.payload_buf, 0) as usize;
        let raw_len = le_u32(&self.payload_buf, 4) as usize;
        let min_raw = n.saturating_mul(active_column_count(self.channel_mask));
        if raw_len > MAX_RAW_LEN || min_raw > raw_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid sample block header bounds",
            ));
        }
        let written = self.decompress_payload_into_raw(8, raw_len)?;
        if written == usize::MAX {
            return Ok((0, false));
        }
        let raw = &self.raw_buf[..written];
        let mut pos = 0usize;
        if !decode_column_into(raw, &mut pos, n, &mut self.col_buf) {
            self.eof_or_truncated = true;
            return Ok((0, false));
        }

        if let Some(min_ms) = min_t_ms {
            let sum_dt: u64 = self.col_buf.iter().map(|&dt| dt as u64).sum();
            if self.cur_t_ms.saturating_add(sum_dt) < min_ms {
                self.cur_t_ms = self.cur_t_ms.saturating_add(sum_dt);
                return Ok((n, true));
            }
        }

        let base_idx = out.len();
        out.resize(base_idx + n, Sample::default());
        let block = &mut out[base_idx..];
        for (s, &dt) in block.iter_mut().zip(&self.col_buf) {
            self.cur_t_ms = self.cur_t_ms.saturating_add(dt as u64);
            s.t_ms = self.cur_t_ms;
            s.dt_ms = dt;
        }

        macro_rules! read_col {
            ($field:ident) => {
                if !decode_column_apply(raw, &mut pos, block, |s, v| s.$field = v) {
                    out.truncate(base_idx);
                    self.eof_or_truncated = true;
                    return Ok((0, false));
                }
            };
            ($field:ident as $ty:ty) => {
                if !decode_column_apply(raw, &mut pos, block, |s, v| s.$field = v as $ty) {
                    out.truncate(base_idx);
                    self.eof_or_truncated = true;
                    return Ok((0, false));
                }
            };
        }

        let m = self.channel_mask;
        if m & CH_GPU != 0 {
            read_col!(card_used_mb);
            read_col!(gpu_util_pct as u8);
            read_col!(mem_util_pct as u8);
            read_col!(temp_c as u16);
            read_col!(power_dw as u16);
            read_col!(gpu_clock_mhz as u16);
        }
        if m & CH_GPU_EXT != 0 {
            read_col!(throttle_mask);
            read_col!(pcie_tx_kb);
            read_col!(pcie_rx_kb);
        }
        if m & CH_VRAM_PROC != 0 {
            read_col!(adapter_ded_mb);
            read_col!(target_local_mb);
            read_col!(target_shared_mb);
            read_col!(other_local_mb);
            read_col!(other_shared_mb);
        }
        if m & CH_RAM != 0 {
            read_col!(sys_ram_avail_mb);
            read_col!(target_ram_ws_mb);
            read_col!(target_ram_pm_mb);
            read_col!(target_handles);
        }
        if m & CH_CPU != 0 {
            read_col!(target_cpu_dpct as u16);
        }
        if m & CH_FPS != 0 {
            read_col!(fps_dfps);
            read_col!(frame_ms_avg_d);
            read_col!(frame_ms_max_d);
            read_col!(present_count as u16);
        }

        Ok((n, true))
    }

    pub fn decode_event_block_into<E: Extend<EventRecord>>(
        &mut self,
        out: &mut E,
    ) -> std::io::Result<bool> {
        if self.payload_buf.len() < 4 {
            self.eof_or_truncated = true;
            return Ok(false);
        }
        let raw_len = le_u32(&self.payload_buf, 0) as usize;
        let written = self.decompress_payload_into_raw(4, raw_len)?;
        if written == usize::MAX {
            return Ok(false);
        }
        let raw = &self.raw_buf[..written];
        if raw.len() < 4 {
            return Ok(true);
        }
        let count = le_u32(raw, 0) as usize;
        let mut pos = 4usize;
        for _ in 0..count {
            if pos + 10 > raw.len() {
                break;
            }
            let t_ms = le_u64(raw, pos);
            pos += 8;
            let klen = le_u16(raw, pos) as usize;
            pos += 2;
            if pos + klen + 2 > raw.len() {
                break;
            }
            let kind = String::from_utf8_lossy(&raw[pos..pos + klen]).into_owned();
            pos += klen;
            let dlen = le_u16(raw, pos) as usize;
            pos += 2;
            if pos + dlen > raw.len() {
                break;
            }
            let data = String::from_utf8_lossy(&raw[pos..pos + dlen]).into_owned();
            pos += dlen;
            out.extend(std::iter::once(EventRecord { t_ms, kind, data }));
        }
        Ok(true)
    }

    pub fn count_event_block(&mut self) -> std::io::Result<(usize, bool)> {
        if self.payload_buf.len() < 4 {
            self.eof_or_truncated = true;
            return Ok((0, false));
        }
        let raw_len = le_u32(&self.payload_buf, 0) as usize;
        let written = self.decompress_payload_into_raw(4, raw_len)?;
        if written == usize::MAX {
            return Ok((0, false));
        }
        let raw = &self.raw_buf[..written];
        if raw.len() < 4 {
            return Ok((0, true));
        }
        let declared = le_u32(raw, 0) as usize;
        let mut pos = 4usize;
        let mut valid = 0usize;
        for _ in 0..declared {
            if pos + 10 > raw.len() {
                break;
            }
            pos += 8;
            let klen = le_u16(raw, pos) as usize;
            pos += 2;
            if pos + klen + 2 > raw.len() {
                break;
            }
            pos += klen;
            let dlen = le_u16(raw, pos) as usize;
            pos += 2;
            if pos + dlen > raw.len() {
                break;
            }
            pos += dlen;
            valid += 1;
        }
        Ok((valid, true))
    }
}

pub fn inspect_vmon_streaming(path: &Path) -> std::io::Result<VmonInspectInfo> {
    let mut r = VmonStreamReader::open(path)?;
    let file_bytes = r.file_bytes();
    let meta = r.meta().clone();

    if let Some(idx) = r.block_index() {
        let block_count = idx.len();
        let sample_count: usize = idx
            .iter()
            .fold(0usize, |acc, e| acc.saturating_add(e.count as usize));
        let duration_ms = idx.last().map(|e| e.end_t_ms).unwrap_or(0);
        let mut event_count = 0usize;

        while let Some(hdr) = r.next_block_header()? {
            match hdr {
                NextBlockHeader::Event { payload_len } => {
                    if !r.read_payload(payload_len)? {
                        break;
                    }
                    let (cnt, ok) = r.count_event_block()?;
                    event_count += cnt;
                    if !ok {
                        break;
                    }
                }
                NextBlockHeader::Sample { payload_len }
                | NextBlockHeader::Other { payload_len, .. } => {
                    r.skip_payload(payload_len)?;
                }
            }
        }

        return Ok(VmonInspectInfo {
            meta,
            sample_count,
            event_count,
            block_count,
            duration_ms,
            file_bytes,
        });
    }

    let mut sample_count = 0usize;
    let mut event_count = 0usize;
    let mut block_count = 0usize;

    while let Some(hdr) = r.next_block_header()? {
        match hdr {
            NextBlockHeader::Sample { payload_len } => {
                if !r.read_payload(payload_len)? {
                    break;
                }
                let (n, ok) = r.skip_sample_block_dt_only()?;
                if !ok {
                    break;
                }
                sample_count += n;
                block_count += 1;
            }
            NextBlockHeader::Event { payload_len } => {
                if !r.read_payload(payload_len)? {
                    break;
                }
                let (cnt, ok) = r.count_event_block()?;
                event_count += cnt;
                if !ok {
                    break;
                }
            }
            NextBlockHeader::Other { payload_len, .. } => {
                r.skip_payload(payload_len)?;
            }
        }
    }

    Ok(VmonInspectInfo {
        meta,
        sample_count,
        event_count,
        block_count,
        duration_ms: r.cur_t_ms().min(u32::MAX as u64) as u32,
        file_bytes,
    })
}

#[allow(dead_code)]
pub fn read_vmon(path: &Path) -> Result<VmonData, String> {
    let mut r = VmonStreamReader::open(path).map_err(|e| format!("failed to open {:?}: {e}", path))?;
    let channel_mask = r.channel_mask();
    let file_bytes = r.file_bytes();
    let meta = r.meta().clone();

    let mut samples = Vec::new();
    let mut events = Vec::new();
    let mut sample_blocks = 0usize;
    let mut event_blocks = 0usize;

    loop {
        let hdr = r
            .next_block_header()
            .map_err(|e| format!("read error: {e}"))?;
        let Some(hdr) = hdr else {
            break;
        };
        match hdr {
            NextBlockHeader::Sample { payload_len } => {
                let ok = r
                    .read_payload(payload_len)
                    .map_err(|e| format!("read error: {e}"))?;
                if !ok {
                    break;
                }
                let decoded = r
                    .decode_sample_block_append(&mut samples)
                    .map_err(|e| format!("decode error: {e}"))?;
                if !decoded {
                    break;
                }
                sample_blocks += 1;
            }
            NextBlockHeader::Event { payload_len } => {
                let ok = r
                    .read_payload(payload_len)
                    .map_err(|e| format!("read error: {e}"))?;
                if !ok {
                    break;
                }
                let decoded = r
                    .decode_event_block_into(&mut events)
                    .map_err(|e| format!("decode error: {e}"))?;
                if !decoded {
                    break;
                }
                event_blocks += 1;
            }
            NextBlockHeader::Other { payload_len, .. } => {
                r.skip_payload(payload_len)
                    .map_err(|e| format!("seek error: {e}"))?;
            }
        }
    }

    Ok(VmonData {
        channel_mask,
        meta,
        samples,
        events,
        sample_blocks,
        event_blocks,
        file_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_with_and_without_ch_fps() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.2.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: "2026-12-23 16:00:00.000".to_string(),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(42),
            gpu_name: Some("RTX 4060".to_string()),
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };

        let sample = Sample {
            t_ms: 100,
            dt_ms: 100,
            card_used_mb: 4200,
            fps_dfps: 602,
            frame_ms_avg_d: 166,
            frame_ms_max_d: 215,
            present_count: 6,
            ..Default::default()
        };

        // 1. With CH_FPS enabled
        let p_fps = dir.join(format!("ivmon_test_ch_fps_{}.vmon", std::process::id()));
        {
            let mut w = VmonWriter::create(&p_fps, CH_GPU | CH_FPS, &meta, 3).unwrap();
            w.write_sample_block(&[sample]).unwrap();
        }
        let d_fps = read_vmon(&p_fps).unwrap();
        assert_eq!(d_fps.samples.len(), 1);
        assert_eq!(d_fps.samples[0].fps_dfps, 602);
        assert_eq!(d_fps.samples[0].frame_ms_avg_d, 166);
        assert_eq!(d_fps.samples[0].frame_ms_max_d, 215);
        assert_eq!(d_fps.samples[0].present_count, 6);
        let _ = std::fs::remove_file(&p_fps);

        // 2. Without CH_FPS (v0.1.0 compatibility)
        let p_nofps = dir.join(format!("ivmon_test_no_fps_{}.vmon", std::process::id()));
        {
            let mut w = VmonWriter::create(&p_nofps, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&[sample]).unwrap();
        }
        let d_nofps = read_vmon(&p_nofps).unwrap();
        assert_eq!(d_nofps.samples.len(), 1);
        assert_eq!(d_nofps.samples[0].card_used_mb, 4200);
        assert_eq!(d_nofps.samples[0].fps_dfps, 0);
        let _ = std::fs::remove_file(&p_nofps);
    }

    #[test]
    fn block_index_seek_and_inspect_streaming() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        let meta = VmonMeta {
            tool_version: "0.2.1".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: "2026-12-25 12:00:00.000".to_string(),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game".to_string()),
            target_pid: Some(7),
            gpu_name: None,
            card_total_mb: 8192,
            luid: None,
            zstd_level: 3,
        };

        let p = dir.join(format!("ivmon_test_index_stream_{}.vmon", std::process::id()));
        {
            let mut w = VmonWriter::create(&p, CH_GPU, &meta, 3).unwrap();
            let b1: Vec<Sample> = (1..=5)
                .map(|i| Sample {
                    t_ms: i * 100,
                    dt_ms: 100,
                    card_used_mb: 1000 + i as u32,
                    ..Default::default()
                })
                .collect();
            let b2: Vec<Sample> = (6..=10)
                .map(|i| Sample {
                    t_ms: i * 100,
                    dt_ms: 100,
                    card_used_mb: 2000 + i as u32,
                    ..Default::default()
                })
                .collect();
            w.write_sample_block(&b1).unwrap();
            w.write_event_block(&[EventRecord {
                t_ms: 500,
                kind: "top_others".to_string(),
                data: "dwm:50MB".to_string(),
            }])
            .unwrap();
            w.write_sample_block(&b2).unwrap();
            w.finish().unwrap();
        }

        let info = inspect_vmon_streaming(&p).unwrap();
        assert_eq!(info.sample_count, 10);
        assert_eq!(info.event_count, 1);
        assert_eq!(info.block_count, 2);
        assert_eq!(info.duration_ms, 1000);

        let mut sr = VmonStreamReader::open(&p).unwrap();
        assert_eq!(sr.block_index().unwrap().len(), 2);
        assert!(sr.seek_to_time_ms(750).unwrap());
        let mut out = Vec::new();
        match sr.next_block_header().unwrap().unwrap() {
            NextBlockHeader::Sample { payload_len } => {
                assert!(sr.read_payload(payload_len).unwrap());
                assert!(sr.decode_sample_block_into(&mut out).unwrap());
            }
            _ => panic!("expected sample block"),
        }
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].t_ms, 600);
        assert_eq!(out[0].card_used_mb, 2006);

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn varint_fast_and_multibyte_roundtrip() {
        let vals = [0u64, 1, 127, 128, 16383, 16384, u32::MAX as u64];
        let mut buf = Vec::new();
        for &v in &vals {
            encode_varint(v, &mut buf);
        }
        let mut pos = 0usize;
        for &v in &vals {
            assert_eq!(decode_varint(&buf, &mut pos), Some(v));
        }
        assert_eq!(pos, buf.len());
    }

    fn test_meta() -> VmonMeta {
        VmonMeta {
            tool_version: "0.3.0".to_string(),
            start_epoch_ms: 1_700_000_000_000,
            start_ts: "2026-12-26 12:00:00.000".to_string(),
            interval_ms: 100,
            slow_ms: 1000,
            target_proc: Some("game.exe".to_string()),
            target_pid: Some(42),
            gpu_name: Some("RTX 4090".to_string()),
            card_total_mb: 24576,
            luid: None,
            zstd_level: 3,
        }
    }

    fn test_tmp_path(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test_tmp");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("ivmon_codec_{}_{name}", std::process::id()))
    }

    #[test]
    fn empty_recording_with_and_without_index_cleanly_handled() {
        let meta = test_meta();
        let p = test_tmp_path("empty.vmon");
        {
            let w = VmonWriter::create(&p, CH_ALL, &meta, 3).unwrap();
            w.finish().unwrap();
        }
        let info = inspect_vmon_streaming(&p).unwrap();
        assert_eq!(info.sample_count, 0);
        assert_eq!(info.event_count, 0);
        assert_eq!(info.block_count, 0);
        assert_eq!(info.duration_ms, 0);

        let data = read_vmon(&p).unwrap();
        assert!(data.samples.is_empty());
        assert!(data.events.is_empty());

        // Strip trailing empty TAG_BLOCK_INDEX (21 bytes) to simulate unindexed empty file
        let bytes = std::fs::read(&p).unwrap();
        assert!(bytes.len() > 21);
        std::fs::write(&p, &bytes[..bytes.len() - 21]).unwrap();
        let sr = VmonStreamReader::open(&p).unwrap();
        assert!(sr.block_index().is_none());
        let info2 = inspect_vmon_streaming(&p).unwrap();
        assert_eq!(info2.sample_count, 0);
        assert_eq!(info2.duration_ms, 0);

        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn varint_saturating_and_overlong_safety() {
        // 11 bytes with continuation bit set should fail cleanly without shift overflow
        let overlong = [0x80u8; 11];
        let mut pos = 0usize;
        assert_eq!(decode_varint(&overlong, &mut pos), None);

        // Extreme zigzag u64::MAX must saturate cleanly without arithmetic overflow panic
        let mut extreme = Vec::new();
        encode_varint(u64::MAX, &mut extreme);
        encode_varint(u64::MAX, &mut extreme);
        let mut col = Vec::new();
        let mut p = 0usize;
        assert!(decode_column_into(&extreme, &mut p, 2, &mut col));
        assert_eq!(col.len(), 2);
    }

    #[test]
    fn corrupt_and_truncated_vmon_never_panics_or_ooms() {
        let meta = test_meta();

        // 1. Empty 0-byte & short truncated header
        let p_zero = test_tmp_path("zero.vmon");
        std::fs::write(&p_zero, &[]).unwrap();
        assert!(VmonStreamReader::open(&p_zero).is_err());
        std::fs::write(&p_zero, b"VMON").unwrap();
        assert!(VmonStreamReader::open(&p_zero).is_err());

        // 2. Bad magic and bad version
        let mut bad_magic = [0u8; 16];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        std::fs::write(&p_zero, &bad_magic).unwrap();
        assert!(VmonStreamReader::open(&p_zero).is_err());

        bad_magic[0..4].copy_from_slice(MAGIC);
        bad_magic[4] = 99;
        std::fs::write(&p_zero, &bad_magic).unwrap();
        assert!(VmonStreamReader::open(&p_zero).is_err());

        // 3. Forged huge meta_len (16 MB) on 24-byte file must fail fast without 16 MB alloc
        let mut huge_meta = [0u8; 24];
        huge_meta[0..4].copy_from_slice(MAGIC);
        huge_meta[4] = FORMAT_VERSION;
        huge_meta[12..16].copy_from_slice(&(MAX_META_LEN as u32).to_le_bytes());
        std::fs::write(&p_zero, &huge_meta).unwrap();
        let err = VmonStreamReader::open(&p_zero).err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        let _ = std::fs::remove_file(&p_zero);

        // 4. Crash recovery: block 1 intact, block 2 truncated mid-payload
        let p_trunc = test_tmp_path("trunc_mid.vmon");
        let b1 = vec![
            Sample { t_ms: 100, dt_ms: 100, card_used_mb: 1111, ..Default::default() },
            Sample { t_ms: 200, dt_ms: 100, card_used_mb: 2222, ..Default::default() },
        ];
        let b2 = vec![
            Sample { t_ms: 300, dt_ms: 100, card_used_mb: 3333, ..Default::default() },
        ];
        let after_b1_bytes: usize;
        {
            let mut w = VmonWriter::create(&p_trunc, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&b1).unwrap();
            after_b1_bytes = w.bytes_written as usize;
            w.write_sample_block(&b2).unwrap();
            w.finish().unwrap();
        }
        let mut raw = std::fs::read(&p_trunc).unwrap();
        assert!(raw.len() > after_b1_bytes + 10);
        // Truncate inside block 2 payload
        raw.truncate(after_b1_bytes + 10);
        std::fs::write(&p_trunc, &raw).unwrap();
        let recovered = read_vmon(&p_trunc).unwrap();
        assert_eq!(recovered.samples.len(), 2);
        assert_eq!(recovered.samples[1].card_used_mb, 2222);

        // 5. Append forged huge payload_len (50 MB) after valid block -> read_payload returns Ok(false) cleanly
        let mut forged_payload = raw.clone();
        forged_payload.push(TAG_SAMPLE_BLOCK);
        forged_payload.extend_from_slice(&(50_000_000u32).to_le_bytes());
        forged_payload.extend_from_slice(&[0u8; 8]);
        std::fs::write(&p_trunc, &forged_payload).unwrap();
        let recovered2 = read_vmon(&p_trunc).unwrap();
        assert_eq!(recovered2.samples.len(), 2);
        let _ = std::fs::remove_file(&p_trunc);

        // 6. Corrupt sample block claiming n > raw_len (n=1000, raw_len=10)
        let p_bad_blk = test_tmp_path("bad_blk.vmon");
        {
            let w = VmonWriter::create(&p_bad_blk, CH_GPU, &meta, 3).unwrap();
            w.finish().unwrap();
        }
        let base = std::fs::read(&p_bad_blk).unwrap();
        let header_only = &base[..base.len() - 21];
        let mut bad_blk = header_only.to_vec();
        bad_blk.push(TAG_SAMPLE_BLOCK);
        bad_blk.extend_from_slice(&12u32.to_le_bytes()); // payload_len
        bad_blk.extend_from_slice(&1000u32.to_le_bytes()); // n
        bad_blk.extend_from_slice(&10u32.to_le_bytes()); // raw_len
        bad_blk.extend_from_slice(&[0u8; 4]);
        std::fs::write(&p_bad_blk, &bad_blk).unwrap();
        assert!(read_vmon(&p_bad_blk).is_err());

        // 7. Corrupt event block with forged count = u32::MAX in small zstd frame
        let mut ev_raw = Vec::new();
        ev_raw.extend_from_slice(&u32::MAX.to_le_bytes());
        ev_raw.extend_from_slice(&[0u8; 8]);
        let ev_comp = zstd::bulk::compress(&ev_raw, 3).unwrap();
        let mut bad_ev = header_only.to_vec();
        bad_ev.push(TAG_EVENT_BLOCK);
        bad_ev.extend_from_slice(&((4 + ev_comp.len()) as u32).to_le_bytes());
        bad_ev.extend_from_slice(&(ev_raw.len() as u32).to_le_bytes());
        bad_ev.extend_from_slice(&ev_comp);
        std::fs::write(&p_bad_blk, &bad_ev).unwrap();
        let info_ev = inspect_vmon_streaming(&p_bad_blk).unwrap();
        assert_eq!(info_ev.event_count, 0);
        let data_ev = read_vmon(&p_bad_blk).unwrap();
        assert!(data_ev.events.is_empty());

        // 8. Forged trailing VIDX index with out-of-bounds offset must be ignored (fallback to sequential)
        let mut forged_idx = header_only.to_vec();
        let idx_offset = forged_idx.len() as u64;
        forged_idx.push(TAG_BLOCK_INDEX);
        forged_idx.extend_from_slice(&(4u32 + 20 + 12).to_le_bytes());
        forged_idx.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
        forged_idx.extend_from_slice(&0u64.to_le_bytes()); // invalid file_offset (< header_end)
        forged_idx.extend_from_slice(&100u32.to_le_bytes());
        forged_idx.extend_from_slice(&200u32.to_le_bytes());
        forged_idx.extend_from_slice(&u32::MAX.to_le_bytes()); // bogus count
        forged_idx.extend_from_slice(&idx_offset.to_le_bytes());
        forged_idx.extend_from_slice(INDEX_FOOTER_MAGIC);
        std::fs::write(&p_bad_blk, &forged_idx).unwrap();
        let sr = VmonStreamReader::open(&p_bad_blk).unwrap();
        assert!(sr.block_index().is_none());

        let _ = std::fs::remove_file(&p_bad_blk);
    }

    #[test]
    fn vmon_writer_vidx_consistency_zero_one_block_and_write_failure() {
        let meta = test_meta();

        // 0-block VIDX consistency
        let p0 = test_tmp_path("vidx_0blk.vmon");
        {
            let w = VmonWriter::create(&p0, CH_GPU, &meta, 3).unwrap();
            w.finish().unwrap();
        }
        let mut sr0 = VmonStreamReader::open(&p0).unwrap();
        assert_eq!(sr0.block_index().unwrap().len(), 0);
        assert!(sr0.seek_to_time_ms(100).unwrap());
        assert!(sr0.next_block_header().unwrap().is_none());
        let _ = std::fs::remove_file(&p0);

        // 1-block (1-sample) VIDX consistency
        let p1 = test_tmp_path("vidx_1blk.vmon");
        {
            let mut w = VmonWriter::create(&p1, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&[Sample {
                t_ms: 100,
                dt_ms: 100,
                card_used_mb: 512,
                ..Default::default()
            }])
            .unwrap();
            w.finish().unwrap();
        }
        let mut sr1 = VmonStreamReader::open(&p1).unwrap();
        let idx1 = sr1.block_index().unwrap();
        assert_eq!(idx1.len(), 1);
        assert_eq!(idx1[0].count, 1);
        assert_eq!(idx1[0].start_t_ms, 100);
        assert_eq!(idx1[0].end_t_ms, 100);
        assert!(sr1.seek_to_time_ms(100).unwrap());
        let mut out = Vec::new();
        match sr1.next_block_header().unwrap().unwrap() {
            NextBlockHeader::Sample { payload_len } => {
                assert!(sr1.read_payload(payload_len).unwrap());
                assert!(sr1.decode_sample_block_into(&mut out).unwrap());
            }
            _ => panic!("expected sample block"),
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].card_used_mb, 512);
        let _ = std::fs::remove_file(&p1);

        // Write failure simulation: `write_failed` prevents corrupt VIDX footer on drop/finish
        let p_fail = test_tmp_path("vidx_fail.vmon");
        {
            let mut w = VmonWriter::create(&p_fail, CH_GPU, &meta, 3).unwrap();
            w.write_sample_block(&[Sample {
                t_ms: 100,
                dt_ms: 100,
                card_used_mb: 777,
                ..Default::default()
            }])
            .unwrap();
            w.write_failed = true;
            assert!(w.finish().is_err());
        }
        let sr_fail = VmonStreamReader::open(&p_fail).unwrap();
        assert!(sr_fail.block_index().is_none());
        let recovered = read_vmon(&p_fail).unwrap();
        assert_eq!(recovered.samples.len(), 1);
        assert_eq!(recovered.samples[0].card_used_mb, 777);
        let _ = std::fs::remove_file(&p_fail);
    }
}

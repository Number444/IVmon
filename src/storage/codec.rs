use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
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
    pub sample_blocks: usize,
    pub event_blocks: usize,
    pub file_bytes: u64,
}

#[inline]
fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn decode_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() {
        let b = data[*pos];
        *pos += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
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

#[inline]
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
    let mut prev: i64 = 0;
    for _ in 0..n {
        let Some(zz) = decode_varint(data, pos) else {
            return false;
        };
        let v = prev + zigzag_dec(zz);
        prev = v;
        out.push(v.max(0) as u32);
    }
    true
}

/// Encode a slice of samples into columnar delta + zigzag-varint bytes (also used by `bench`).
pub fn encode_samples_columnar(samples: &[Sample], channel_mask: u32, out: &mut Vec<u8>) {
    out.clear();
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

pub struct VmonWriter {
    writer: BufWriter<File>,
    channel_mask: u32,
    compressor: zstd::bulk::Compressor<'static>,
    raw_scratch: Vec<u8>,
    comp_scratch: Vec<u8>,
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

        let payload_len = (8 + comp_len) as u32;
        self.writer.write_all(&[TAG_SAMPLE_BLOCK])?;
        self.writer.write_all(&payload_len.to_le_bytes())?;
        self.writer.write_all(&(samples.len() as u32).to_le_bytes())?;
        self.writer
            .write_all(&(self.raw_scratch.len() as u32).to_le_bytes())?;
        self.writer.write_all(&self.comp_scratch[..comp_len])?;
        self.writer.flush()?;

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
        self.writer.write_all(&[TAG_EVENT_BLOCK])?;
        self.writer.write_all(&payload_len.to_le_bytes())?;
        self.writer
            .write_all(&(self.raw_scratch.len() as u32).to_le_bytes())?;
        self.writer.write_all(&self.comp_scratch[..comp_len])?;
        self.writer.flush()?;

        self.total_events += events.len();
        Ok(())
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

pub fn read_vmon(path: &Path) -> Result<VmonData, String> {
    let file_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let file = File::open(path).map_err(|e| format!("failed to open {:?}: {e}", path))?;
    let mut r = BufReader::with_capacity(64 * 1024, file);

    let mut hdr = [0u8; 16];
    r.read_exact(&mut hdr)
        .map_err(|e| format!("failed to read header: {e}"))?;
    if &hdr[0..4] != MAGIC {
        return Err("invalid VMON magic bytes".to_string());
    }
    let version = hdr[4];
    if version != FORMAT_VERSION {
        return Err(format!("unsupported VMON version: {version}"));
    }
    let channel_mask = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    let meta_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
    let mut meta_buf = vec![0u8; meta_len];
    r.read_exact(&mut meta_buf)
        .map_err(|e| format!("failed to read metadata: {e}"))?;
    let meta: VmonMeta =
        serde_json::from_slice(&meta_buf).map_err(|e| format!("invalid metadata json: {e}"))?;

    let mut samples = Vec::new();
    let mut events = Vec::new();
    let mut sample_blocks = 0usize;
    let mut event_blocks = 0usize;
    let mut cur_t_ms = 0u64;
    let mut decompressor = zstd::bulk::Decompressor::new()
        .map_err(|e| format!("failed to init zstd decompressor: {e}"))?;
    let mut payload = Vec::with_capacity(16 * 1024);
    let mut col_buf: Vec<u32> = Vec::with_capacity(512);

    loop {
        let mut tag_len = [0u8; 5];
        match r.read_exact(&mut tag_len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(format!("read error: {e}")),
        }
        let tag = tag_len[0];
        let payload_len = u32::from_le_bytes(tag_len[1..5].try_into().unwrap()) as usize;
        payload.resize(payload_len, 0);
        if r.read_exact(&mut payload).is_err() {
            // Gracefully ignore truncated final block (crash recovery)
            break;
        }

        if tag == TAG_SAMPLE_BLOCK && payload.len() >= 8 {
            let n = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let raw_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
            let Ok(raw) = decompressor.decompress(&payload[8..], raw_len) else {
                break;
            };
            let mut pos = 0usize;
            if !decode_column_into(&raw, &mut pos, n, &mut col_buf) {
                break;
            }

            let base_idx = samples.len();
            samples.reserve(n);
            for &dt in &col_buf {
                cur_t_ms += dt as u64;
                samples.push(Sample {
                    t_ms: cur_t_ms,
                    dt_ms: dt,
                    ..Default::default()
                });
            }
            let block = &mut samples[base_idx..];

            macro_rules! read_col {
                ($field:ident) => {
                    if !decode_column_into(&raw, &mut pos, n, &mut col_buf) {
                        samples.truncate(base_idx);
                        break;
                    }
                    for (s, &v) in block.iter_mut().zip(col_buf.iter()) {
                        s.$field = v;
                    }
                };
                ($field:ident as $ty:ty) => {
                    if !decode_column_into(&raw, &mut pos, n, &mut col_buf) {
                        samples.truncate(base_idx);
                        break;
                    }
                    for (s, &v) in block.iter_mut().zip(col_buf.iter()) {
                        s.$field = v as $ty;
                    }
                };
            }

            if channel_mask & CH_GPU != 0 {
                read_col!(card_used_mb);
                read_col!(gpu_util_pct as u8);
                read_col!(mem_util_pct as u8);
                read_col!(temp_c as u16);
                read_col!(power_dw as u16);
                read_col!(gpu_clock_mhz as u16);
            }
            if channel_mask & CH_GPU_EXT != 0 {
                read_col!(throttle_mask);
                read_col!(pcie_tx_kb);
                read_col!(pcie_rx_kb);
            }
            if channel_mask & CH_VRAM_PROC != 0 {
                read_col!(adapter_ded_mb);
                read_col!(target_local_mb);
                read_col!(target_shared_mb);
                read_col!(other_local_mb);
                read_col!(other_shared_mb);
            }
            if channel_mask & CH_RAM != 0 {
                read_col!(sys_ram_avail_mb);
                read_col!(target_ram_ws_mb);
                read_col!(target_ram_pm_mb);
                read_col!(target_handles);
            }
            if channel_mask & CH_CPU != 0 {
                read_col!(target_cpu_dpct as u16);
            }
            if channel_mask & CH_FPS != 0 {
                read_col!(fps_dfps);
                read_col!(frame_ms_avg_d);
                read_col!(frame_ms_max_d);
                read_col!(present_count as u16);
            }

            sample_blocks += 1;
        } else if tag == TAG_EVENT_BLOCK && payload.len() >= 4 {
            let raw_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
            let Ok(raw) = decompressor.decompress(&payload[4..], raw_len) else {
                break;
            };
            if raw.len() < 4 {
                continue;
            }
            let count = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let mut pos = 4usize;
            for _ in 0..count {
                if pos + 10 > raw.len() {
                    break;
                }
                let t_ms = u64::from_le_bytes(raw[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let klen = u16::from_le_bytes(raw[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + klen + 2 > raw.len() {
                    break;
                }
                let kind = String::from_utf8_lossy(&raw[pos..pos + klen]).to_string();
                pos += klen;
                let dlen = u16::from_le_bytes(raw[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + dlen > raw.len() {
                    break;
                }
                let data = String::from_utf8_lossy(&raw[pos..pos + dlen]).to_string();
                pos += dlen;
                events.push(EventRecord { t_ms, kind, data });
            }
            event_blocks += 1;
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
        let p_fps = dir.join("ivmon_test_ch_fps.vmon");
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
        let p_nofps = dir.join("ivmon_test_no_fps.vmon");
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
}

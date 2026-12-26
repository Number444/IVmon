use regex_lite::Regex;
use std::borrow::Cow;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

const MAX_PARTIAL_BYTES: usize = 64 * 1024;
const MAX_READ_CHUNK: usize = 256 * 1024;

/// UTF-8-safe character truncation (never slices inside a multi-byte character).
pub(crate) fn truncate_utf8(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => format!("{}...", &s[..byte_idx]),
        None => s.to_string(),
    }
}

pub struct LogRule {
    pub tag: String,
    pub regex: Regex,
}

pub struct LogTailer {
    path: PathBuf,
    offset: u64,
    file_id: Option<(u32, u32, u32)>,
    read_buf: Vec<u8>,
    partial_bytes: Vec<u8>,
    skip_until_newline: bool,
    rules: Vec<LogRule>,
    vodka_mode: bool,
    vodka_hitch_re: Option<Regex>,
    vodka_cardmem_re: Option<Regex>,
}

fn query_file_id(file: &std::fs::File) -> Option<(u32, u32, u32)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok != 0 {
        Some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    } else {
        None
    }
}

fn open_shared_read(path: &PathBuf) -> Option<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
        .ok()
}

impl LogTailer {
    pub fn new(
        path: PathBuf,
        vodka_preset: bool,
        custom_rules: &[(String, String)],
    ) -> Result<Self, String> {
        let mut rules = Vec::new();
        for (tag, pat) in custom_rules {
            let re = Regex::new(pat).map_err(|e| format!("invalid regex for '{tag}': {e}"))?;
            rules.push(LogRule {
                tag: tag.clone(),
                regex: re,
            });
        }
        // Start at current EOF so we only record new events during this session
        let (offset, file_id) = match open_shared_read(&path) {
            Some(f) => {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                (len, query_file_id(&f))
            }
            None => (
                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                None,
            ),
        };
        let vodka_hitch_re = if vodka_preset {
            Some(
                Regex::new(r"hitch:.*?(?:dt_ms=|\b)([0-9]+(?:\.[0-9]+)?)(?:\s*ms|\b)")
                    .map_err(|e| format!("internal vodka hitch regex error: {e}"))?,
            )
        } else {
            None
        };
        let vodka_cardmem_re = if vodka_preset {
            Some(
                Regex::new(r"cardmem.*?(?:\bL|level=)([34])\b")
                    .map_err(|e| format!("internal vodka cardmem regex error: {e}"))?,
            )
        } else {
            None
        };

        Ok(Self {
            path,
            offset,
            file_id,
            read_buf: Vec::new(),
            partial_bytes: Vec::new(),
            skip_until_newline: false,
            rules,
            vodka_mode: vodka_preset,
            vodka_hitch_re,
            vodka_cardmem_re,
        })
    }

    fn process_complete_lines(&self, buf: &[u8], out: &mut Vec<(String, String)>) -> usize {
        let mut consumed = 0usize;
        while let Some(rel_pos) = buf[consumed..].iter().position(|&b| b == b'\n') {
            let line_end = consumed + rel_pos;
            let mut line_bytes = &buf[consumed..line_end];
            consumed = line_end + 1;
            while line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            if let Some(stripped) = line_bytes.strip_prefix(b"\xEF\xBB\xBF") {
                line_bytes = stripped;
            }
            if line_bytes.is_empty() {
                continue;
            }
            let line: Cow<'_, str> = match std::str::from_utf8(line_bytes) {
                Ok(s) => Cow::Borrowed(s),
                Err(_) => String::from_utf8_lossy(line_bytes),
            };
            if self.vodka_mode {
                if let Some(re) = &self.vodka_hitch_re {
                    if line.contains("hitch:") {
                        if let Some(cap) = re.captures(&line) {
                            if let Some(ms_str) = cap.get(1).map(|m| m.as_str()) {
                                if let Ok(ms) = ms_str.parse::<f64>() {
                                    if ms >= 100.0 {
                                        out.push((
                                            "vodka_hitch".to_string(),
                                            truncate_utf8(&line, 180),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(re) = &self.vodka_cardmem_re {
                    if line.contains("cardmem") {
                        if let Some(cap) = re.captures(&line) {
                            if let Some(lvl) = cap.get(1).map(|m| m.as_str()) {
                                out.push((format!("vodka_L{lvl}"), truncate_utf8(&line, 180)));
                            }
                        }
                    }
                }
            }
            for r in &self.rules {
                if r.regex.is_match(&line) {
                    out.push((r.tag.clone(), truncate_utf8(&line, 180)));
                }
            }
        }
        consumed
    }

    /// Non-blocking shared-read poll; returns matched `(tag, summary_line)` events.
    pub fn poll(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return out;
        };
        let mut len = meta.len();
        if len < self.offset {
            // Log rotated or truncated in-place
            self.offset = 0;
            self.partial_bytes.clear();
            self.skip_until_newline = false;
        }
        if len == self.offset {
            return out;
        }
        let Some(mut f) = open_shared_read(&self.path) else {
            return out;
        };
        // Detect Windows log rotation/recreation even when new file length >= previous offset
        if let Some(fid) = query_file_id(&f) {
            if self.file_id.is_some() && self.file_id != Some(fid) {
                self.offset = 0;
                self.partial_bytes.clear();
                self.skip_until_newline = false;
                if let Ok(m) = f.metadata() {
                    len = m.len();
                }
            }
            self.file_id = Some(fid);
        }
        if len <= self.offset {
            return out;
        }
        let to_read = (len - self.offset).min(MAX_READ_CHUNK as u64) as usize;
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return out;
        }
        if self.read_buf.len() < to_read {
            self.read_buf.resize(to_read, 0);
        }
        let Ok(n) = f.read(&mut self.read_buf[..to_read]) else {
            return out;
        };
        if n == 0 {
            return out;
        }
        self.offset += n as u64;

        let mut slice = &self.read_buf[..n];
        if self.skip_until_newline {
            if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                self.skip_until_newline = false;
                slice = &slice[nl_pos + 1..];
            } else {
                return out;
            }
        }

        if !self.partial_bytes.is_empty() {
            if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
                let first_seg = &slice[..=nl_pos];
                if self.partial_bytes.len() + first_seg.len() <= MAX_PARTIAL_BYTES {
                    self.partial_bytes.extend_from_slice(first_seg);
                    self.process_complete_lines(&self.partial_bytes, &mut out);
                }
                self.partial_bytes.clear();
                slice = &slice[nl_pos + 1..];
            } else {
                if self.partial_bytes.len() + slice.len() <= MAX_PARTIAL_BYTES {
                    self.partial_bytes.extend_from_slice(slice);
                } else {
                    self.partial_bytes.clear();
                    self.skip_until_newline = true;
                }
                return out;
            }
        }

        if !slice.is_empty() {
            let consumed = self.process_complete_lines(slice, &mut out);
            let rem = slice.len() - consumed;
            if rem > 0 {
                if rem <= MAX_PARTIAL_BYTES {
                    self.partial_bytes.extend_from_slice(&slice[consumed..]);
                } else {
                    self.skip_until_newline = true;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn truncate_utf8_handles_multibyte_chinese_without_panic() {
        let s = "路径包含中文测试字符：".repeat(30);
        let t = truncate_utf8(&s, 180);
        assert!(t.ends_with("..."));
        assert!(t.chars().count() == 183);
    }

    #[test]
    fn vodka_regexes_match_v09x_and_legacy_formats() {
        let hitch_re =
            Regex::new(r"hitch:.*?(?:dt_ms=|\b)([0-9]+(?:\.[0-9]+)?)(?:\s*ms|\b)").unwrap();
        let l_new = "[stderr] WARN larp_gpu::host: hitch: frame interval exceeded threshold dt_ms=112.4 present_ms=6.8";
        let l_old = "hitch: 145.2 ms";
        assert_eq!(&hitch_re.captures(l_new).unwrap()[1], "112.4");
        assert_eq!(&hitch_re.captures(l_old).unwrap()[1], "145.2");

        let cm_re = Regex::new(r"cardmem.*?(?:\bL|level=)([34])\b").unwrap();
        let cm_new3 = "INFO larp_gpu::cardmem: card memory summary refused=0 level=3 pipelines=15004";
        let cm_new4 = "INFO larp_gpu::cardmem: card memory summary refused=2 level=4 pipelines=15004";
        let cm_new0 = "INFO larp_gpu::cardmem: card memory summary refused=0 level=0 pipelines=15004";
        let cm_old = "cardmem pressure L4 active";
        assert_eq!(&cm_re.captures(cm_new3).unwrap()[1], "3");
        assert_eq!(&cm_re.captures(cm_new4).unwrap()[1], "4");
        assert!(cm_re.captures(cm_new0).is_none());
        assert_eq!(&cm_re.captures(cm_old).unwrap()[1], "4");
    }

    #[test]
    fn poll_handles_utf8_multibyte_split_across_256kb_boundary() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_utf8_{}_{}.log",
            std::process::id(),
            MAX_READ_CHUNK
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        let mut tailer = LogTailer::new(path.clone(), true, &[]).unwrap();

        // Fill up to 256 KB boundary with a 3-byte UTF-8 char ('中' = E4 B8 AD) straddling byte 262144.
        let mut payload = Vec::with_capacity(MAX_READ_CHUNK + 64);
        let pad_line = b"INFO normal log line without markers\n";
        let prefix = b"hitch: 150.0 ms ";
        while payload.len() + pad_line.len() + prefix.len() + 1 <= MAX_READ_CHUNK {
            payload.extend_from_slice(pad_line);
        }
        while payload.len() + prefix.len() + 1 < MAX_READ_CHUNK {
            payload.push(b'x');
        }
        if !payload.is_empty() && !payload.ends_with(b"\n") {
            let last_idx = payload.len() - 1;
            payload[last_idx] = b'\n';
        }
        while payload.len() + prefix.len() + 1 < MAX_READ_CHUNK {
            payload.push(b' ');
        }
        payload.extend_from_slice(prefix);
        // Byte at index MAX_READ_CHUNK - 1 is the first byte of '中'; remaining 2 bytes cross into chunk 2.
        payload.extend_from_slice("中文边界测试\n".as_bytes());
        assert!(payload.len() > MAX_READ_CHUNK);

        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        let first = tailer.poll();
        assert!(first.is_empty(), "incomplete split line should not emit yet");
        let second = tailer.poll();
        let _ = std::fs::remove_file(&path);

        assert_eq!(second.len(), 1);
        assert_eq!(second[0].0, "vodka_hitch");
        assert!(second[0].1.contains("中文边界测试"));
        assert!(!second[0].1.contains('\u{FFFD}'));
    }

    #[test]
    fn poll_handles_256kb_burst_multiple_chunks() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_burst_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        let mut tailer = LogTailer::new(path.clone(), true, &[]).unwrap();

        let mut payload = Vec::with_capacity(MAX_READ_CHUNK + 64 * 1024);
        payload.extend_from_slice(b"WARN hitch: 120.5 ms first\r\n");
        let filler = b"DEBUG noise line 0123456789abcdef0123456789abcdef\n";
        while payload.len() < MAX_READ_CHUNK + 16 * 1024 {
            payload.extend_from_slice(filler);
        }
        payload.extend_from_slice(b"INFO cardmem summary level=4\n");
        payload.extend_from_slice(b"WARN hitch: 40.0 ms below threshold\n");

        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        let mut events = tailer.poll();
        events.extend(tailer.poll());
        let _ = std::fs::remove_file(&path);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "vodka_hitch");
        assert_eq!(events[1].0, "vodka_L4");
    }

    #[test]
    fn custom_log_pattern_supports_regex_lite_syntax() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_syntax_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        let rules = vec![(
            "shader_warn".to_string(),
            r"(?i)(?:shader|pso)\s+compile\s+\d+(?:\.\d+)?\s*ms".to_string(),
        )];
        let mut tailer = LogTailer::new(path.clone(), false, &rules).unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"WARN PSO compile 42.5 ms\nINFO ok\n")
                .unwrap();
        }
        let events = tailer.poll();
        let _ = std::fs::remove_file(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "shader_warn");
    }

    #[test]
    fn poll_handles_log_truncation_and_rotation() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_rotate_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"INFO initial header line 1234567890\n").unwrap();
        let mut tailer = LogTailer::new(path.clone(), true, &[]).unwrap();

        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"INFO incomplete trailing").unwrap();
        }
        assert!(tailer.poll().is_empty());

        // Truncate/rotate file smaller than previous offset and write new event
        std::fs::write(&path, b"WARN hitch: 140.0 ms after rotate\n").unwrap();
        let events = tailer.poll();
        let _ = std::fs::remove_file(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "vodka_hitch");
        assert!(events[0].1.starts_with("WARN hitch:"));
    }

    #[test]
    fn poll_skips_overlong_line_without_false_tail_match() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_overlong_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        let mut tailer = LogTailer::new(path.clone(), true, &[]).unwrap();

        // Overlong line without '\n' in chunk 1 (> MAX_READ_CHUNK), with a marker in its tail in chunk 2
        let mut payload = vec![b'a'; MAX_READ_CHUNK + 128];
        payload.extend_from_slice(b" hitch: 200.0 ms\n");
        payload.extend_from_slice(b"INFO cardmem level=4\n");
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        assert!(tailer.poll().is_empty());
        let events = tailer.poll();
        let _ = std::fs::remove_file(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "vodka_L4");
    }

    #[test]
    fn poll_handles_crlf_split_across_256kb_boundary() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!(
            "ivmon_log_tail_crlf_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        let mut tailer = LogTailer::new(path.clone(), true, &[]).unwrap();

        let filler = b"INFO normal filler line 0123456789abcdef\n";
        let target_line = b"WARN hitch: 133.0 ms tail\r";
        let mut payload = Vec::with_capacity(MAX_READ_CHUNK + 64);
        while payload.len() + filler.len() + target_line.len() <= MAX_READ_CHUNK {
            payload.extend_from_slice(filler);
        }
        while payload.len() + target_line.len() < MAX_READ_CHUNK {
            let last = payload.len() - 1;
            payload.insert(last, b' ');
        }
        payload.extend_from_slice(target_line);
        assert_eq!(payload.len(), MAX_READ_CHUNK);
        // '\r' is the last byte of chunk 1; '\n' is the first byte of chunk 2
        payload.push(b'\n');

        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&payload).unwrap();
        }

        assert!(tailer.poll().is_empty());
        let events = tailer.poll();
        let _ = std::fs::remove_file(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "vodka_hitch");
        assert!(!events[0].1.ends_with('\r'));
    }

    #[test]
    fn poll_strips_utf8_bom_and_detects_rename_rotation_even_when_larger() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        let pid = std::process::id();
        let path = dir.join(format!("ivmon_log_tail_bom_rot_{pid}.log"));
        let rotated = dir.join(format!("ivmon_log_tail_bom_rot_{pid}.log.1"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);

        // Initial small file (30 bytes)
        std::fs::write(&path, b"INFO initial small log line\r\n").unwrap();
        let rules = vec![("anchored".to_string(), r"^WARN\s+hitch:".to_string())];
        let mut tailer = LogTailer::new(path.clone(), true, &rules).unwrap();

        // Simulate Windows rename-rotation + new file with UTF-8 BOM and larger size (> 30 bytes)
        std::fs::rename(&path, &rotated).unwrap();
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.write_all(b"\xEF\xBB\xBFWARN hitch: 155.0 ms bom line\r\n")
                .unwrap();
            f.write_all(b"INFO second line after rotation padding\r\n")
                .unwrap();
        }

        let events = tailer.poll();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "vodka_hitch");
        assert_eq!(events[1].0, "anchored");
        assert!(!events[0].1.starts_with('\u{FEFF}'));
        assert!(!events[0].1.ends_with('\r'));
    }
}

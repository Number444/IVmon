use regex::Regex;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const MAX_PARTIAL_BYTES: usize = 64 * 1024;

/// UTF-8-safe character truncation (never slices inside a multi-byte character).
pub(crate) fn truncate_utf8(s: &str, max_chars: usize) -> String {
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
    partial: String,
    rules: Vec<LogRule>,
    vodka_mode: bool,
    vodka_hitch_re: Option<Regex>,
    vodka_cardmem_re: Option<Regex>,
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
        let offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let vodka_hitch_re = if vodka_preset {
            Some(
                Regex::new(r"hitch:.*?(?:dt_ms=|\b)([0-9]+(?:\.[0-9]+)?)(?:\s*ms|\b)").unwrap(),
            )
        } else {
            None
        };
        let vodka_cardmem_re = if vodka_preset {
            Some(Regex::new(r"cardmem.*?(?:\bL|level=)([34])\b").unwrap())
        } else {
            None
        };

        Ok(Self {
            path,
            offset,
            partial: String::new(),
            rules,
            vodka_mode: vodka_preset,
            vodka_hitch_re,
            vodka_cardmem_re,
        })
    }

    /// Non-blocking shared-read poll; returns matched `(tag, summary_line)` events.
    pub fn poll(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return out;
        };
        let len = meta.len();
        if len < self.offset {
            // Log rotated or truncated
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return out;
        }
        let to_read = (len - self.offset).min(256 * 1024) as usize;
        let Ok(mut f) = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&self.path)
        else {
            return out;
        };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return out;
        }
        let mut buf = vec![0u8; to_read];
        let Ok(n) = f.read(&mut buf) else {
            return out;
        };
        if n == 0 {
            return out;
        }
        self.offset += n as u64;
        self.partial.push_str(&String::from_utf8_lossy(&buf[..n]));

        while let Some(pos) = self.partial.find('\n') {
            let line = self.partial[..pos].trim_end_matches('\r').to_string();
            self.partial.drain(..=pos);
            if line.is_empty() {
                continue;
            }
            if self.vodka_mode {
                if let Some(re) = &self.vodka_hitch_re {
                    if let Some(cap) = re.captures(&line) {
                        if let Ok(ms) = cap[1].parse::<f64>() {
                            if ms >= 100.0 {
                                out.push(("vodka_hitch".to_string(), truncate_utf8(&line, 180)));
                            }
                        }
                    }
                }
                if let Some(re) = &self.vodka_cardmem_re {
                    if let Some(cap) = re.captures(&line) {
                        let lvl = &cap[1];
                        out.push((format!("vodka_L{lvl}"), truncate_utf8(&line, 180)));
                    }
                }
            }
            for r in &self.rules {
                if r.regex.is_match(&line) {
                    out.push((r.tag.clone(), truncate_utf8(&line, 180)));
                }
            }
        }
        if self.partial.len() > MAX_PARTIAL_BYTES {
            self.partial.clear();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

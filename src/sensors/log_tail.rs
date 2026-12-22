use regex::Regex;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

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
            Some(Regex::new(r"hitch:\s+([0-9]+(?:\.[0-9]+)?)\s*ms").unwrap())
        } else {
            None
        };
        let vodka_cardmem_re = if vodka_preset {
            Some(Regex::new(r"cardmem.*?\bL([34])\b").unwrap())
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
                                let trimmed = if line.len() > 180 {
                                    format!("{}...", &line[..180])
                                } else {
                                    line.clone()
                                };
                                out.push(("vodka_hitch".to_string(), trimmed));
                            }
                        }
                    }
                }
                if let Some(re) = &self.vodka_cardmem_re {
                    if let Some(cap) = re.captures(&line) {
                        let lvl = &cap[1];
                        let trimmed = if line.len() > 180 {
                            format!("{}...", &line[..180])
                        } else {
                            line.clone()
                        };
                        out.push((format!("vodka_L{lvl}"), trimmed));
                    }
                }
            }
            for r in &self.rules {
                if r.regex.is_match(&line) {
                    let trimmed = if line.len() > 180 {
                        format!("{}...", &line[..180])
                    } else {
                        line.clone()
                    };
                    out.push((r.tag.clone(), trimmed));
                }
            }
        }
        out
    }
}

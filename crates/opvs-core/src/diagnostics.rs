use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub uptime_sec: f64,
    pub level: String,
    pub target: String,
    pub message: String,
}

struct LogBufferInner {
    started_at: Instant,
    max_entries: usize,
    version: u64,
    entries: VecDeque<LogEntry>,
}

#[derive(Clone)]
pub struct LogBuffer {
    inner: Arc<Mutex<LogBufferInner>>,
}

impl LogBuffer {
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LogBufferInner {
                started_at: Instant::now(),
                max_entries: max_entries.max(32),
                version: 0,
                entries: VecDeque::with_capacity(max_entries.max(32)),
            })),
        }
    }

    pub fn push(&self, level: &str, target: &str, message: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let uptime_sec = inner.started_at.elapsed().as_secs_f64();
        if inner.entries.len() >= inner.max_entries {
            inner.entries.pop_front();
        }
        inner.entries.push_back(LogEntry {
            uptime_sec,
            level: level.to_string(),
            target: target.to_string(),
            message,
        });
        inner.version = inner.version.wrapping_add(1);
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).version
    }

    pub fn uptime_sec(&self) -> f64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .started_at
            .elapsed()
            .as_secs_f64()
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.version = inner.version.wrapping_add(1);
    }

    pub fn format_dump(&self, header: &str) -> String {
        let entries = self.snapshot();
        let mut out = String::with_capacity(header.len() + entries.len() * 96);
        out.push_str(header);
        out.push_str("\n--- LOGS (");
        out.push_str(&entries.len().to_string());
        out.push_str(") ---\n");
        for e in entries {
            out.push_str(&format!(
                "[+{:07.2}s] [{:<5}] {}: {}\n",
                e.uptime_sec, e.level, e.target, e.message
            ));
        }
        out
    }
}

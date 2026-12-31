use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const MAX_IPC_PAYLOAD_BYTES: usize = 64 * 1024;
const IPC_COALESCE_QUIET_MS: u64 = 240;
const IPC_COALESCE_MAX_WAIT_MS: u64 = 1200;

/// Разобранные аргументы командной строки при запуске `opvs.exe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliLaunchOptions {
    pub force_portable: bool,
    pub start_minimized: bool,
    pub new_window: bool,
    pub paths: Vec<PathBuf>,
    pub urls: Vec<String>,
}

impl CliLaunchOptions {
    pub fn has_targets(&self) -> bool {
        !self.paths.is_empty() || !self.urls.is_empty()
    }

    pub fn from_env() -> Self {
        let cwd = std::env::current_dir().ok();
        let raw: Vec<String> = std::env::args().skip(1).collect();
        Self::parse(&raw, cwd.as_deref())
    }

    pub fn parse(args: &[String], cwd: Option<&Path>) -> Self {
        let mut opts = Self::default();
        let mut only_positional = false;

        for raw in args {
            let trimmed = raw.trim().trim_matches('"');
            if trimmed.is_empty() {
                continue;
            }
            if !only_positional {
                if trimmed == "--" {
                    only_positional = true;
                    continue;
                }
                if trimmed.eq_ignore_ascii_case("--portable") {
                    opts.force_portable = true;
                    continue;
                }
                if trimmed.eq_ignore_ascii_case("--minimized") {
                    opts.start_minimized = true;
                    continue;
                }
                if trimmed.eq_ignore_ascii_case("--new-window") {
                    opts.new_window = true;
                    continue;
                }
                if trimmed.starts_with("--") && !Path::new(trimmed).exists() {
                    continue;
                }
            }

            let low = trimmed.to_ascii_lowercase();
            if low.starts_with("http://") || low.starts_with("https://") {
                opts.urls.push(trimmed.to_string());
                continue;
            }

            let candidate = PathBuf::from(trimmed);
            let resolved = if candidate.is_absolute() {
                candidate
            } else if let Some(base) = cwd {
                base.join(candidate)
            } else {
                candidate
            };
            opts.paths.push(resolved);
        }

        opts
    }

    pub fn to_ipc_payload(&self) -> InstancePayload {
        InstancePayload {
            paths: self
                .paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            urls: self.urls.clone(),
            show_window: !self.start_minimized || self.has_targets(),
        }
    }
}

/// Сообщение, передаваемое от вторичного процесса в уже запущенный экземпляр OPVS.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstancePayload {
    pub paths: Vec<String>,
    pub urls: Vec<String>,
    pub show_window: bool,
}

impl InstancePayload {
    pub fn into_paths(self) -> (Vec<PathBuf>, Vec<String>, bool) {
        let paths = self
            .paths
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        let urls = self
            .urls
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        (paths, urls, self.show_window)
    }

    fn encode_json(&self) -> Option<Vec<u8>> {
        let bytes = serde_json::to_vec(self).ok()?;
        if bytes.len() <= MAX_IPC_PAYLOAD_BYTES {
            Some(bytes)
        } else {
            None
        }
    }

    fn decode_json(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_IPC_PAYLOAD_BYTES {
            return None;
        }
        serde_json::from_slice::<Self>(bytes).ok()
    }
}

/// Накапливает входящие пути/URL от серии IPC-пакетов (например, мультивыбор в Проводнике)
/// в единый батч с окном тишины 240 мс и защитой от бесконечного ожидания.
#[derive(Default)]
pub struct IpcTargetCoalescer {
    paths: Vec<PathBuf>,
    urls: Vec<String>,
    seen_paths: HashSet<String>,
    seen_urls: HashSet<String>,
    first_added_at: Option<Instant>,
    last_added_at: Option<Instant>,
}

impl IpcTargetCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    fn path_key(path: &Path) -> String {
        let raw = path.to_string_lossy();
        #[cfg(target_os = "windows")]
        {
            raw.to_ascii_lowercase()
        }
        #[cfg(not(target_os = "windows"))]
        {
            raw.into_owned()
        }
    }

    pub fn push(&mut self, paths: Vec<PathBuf>, urls: Vec<String>, now: Instant) {
        let mut added = false;
        for p in paths {
            if self.seen_paths.insert(Self::path_key(&p)) {
                self.paths.push(p);
                added = true;
            }
        }
        for u in urls {
            if self.seen_urls.insert(u.clone()) {
                self.urls.push(u);
                added = true;
            }
        }
        if added {
            if self.first_added_at.is_none() {
                self.first_added_at = Some(now);
            }
            self.last_added_at = Some(now);
        }
    }

    pub fn take_ready(&mut self, now: Instant) -> Option<(Vec<PathBuf>, Vec<String>)> {
        let last = self.last_added_at?;
        let first = self.first_added_at.unwrap_or(last);
        let quiet_elapsed =
            now.saturating_duration_since(last) >= Duration::from_millis(IPC_COALESCE_QUIET_MS);
        let max_elapsed =
            now.saturating_duration_since(first) >= Duration::from_millis(IPC_COALESCE_MAX_WAIT_MS);

        if !quiet_elapsed && !max_elapsed {
            return None;
        }

        self.first_added_at = None;
        self.last_added_at = None;
        self.seen_paths.clear();
        self.seen_urls.clear();
        let paths = std::mem::take(&mut self.paths);
        let urls = std::mem::take(&mut self.urls);
        Some((paths, urls))
    }
}

/// Результат согласования Single Instance на старте процесса.
pub enum SingleInstanceOutcome {
    /// Мы — главный экземпляр; сервер Named Pipe слушает входящие передачи.
    Primary(SingleInstanceServer),
    /// Аргументы успешно переданы в уже запущенный OPVS — текущий процесс должен выйти.
    ForwardedToExisting,
    /// Запуск независимого окна (`--new-window`) или IPC недоступен.
    Independent,
}

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use tracing::{info, warn};

    use super::{InstancePayload, SingleInstanceOutcome, MAX_IPC_PAYLOAD_BYTES};

    const INVALID_HANDLE_VALUE: isize = -1;
    const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;

    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_IO_PENDING: u32 = 997;

    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const CLIENT_READ_TIMEOUT_MS: u32 = 2_000;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    impl Overlapped {
        fn with_event(h_event: isize) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event,
            }
        }
    }

    struct OwnedHandle(isize);

    impl OwnedHandle {
        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
        fn GetLastError() -> u32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn SetEvent(h_event: isize) -> i32;
        fn ResetEvent(h_event: isize) -> i32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const isize,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn CancelIo(h_file: isize) -> i32;
        fn GetOverlappedResult(
            h_file: isize,
            lp_overlapped: *mut c_void,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const c_void,
        ) -> isize;
        fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn ReadFile(
            h_file: isize,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            h_file: isize,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn FlushFileBuffers(h_file: isize) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn session_pipe_name() -> String {
        let mut session_id: u32 = 0;
        unsafe {
            let pid = GetCurrentProcessId();
            let _ = ProcessIdToSessionId(pid, &mut session_id);
        }
        format!(r"\\.\pipe\OPVS_SingleInstance_v1_s{session_id}")
    }

    fn create_manual_event() -> Option<OwnedHandle> {
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h == 0 {
            None
        } else {
            Some(OwnedHandle(h))
        }
    }

    fn cancel_and_drain_io(hpipe: isize, ov: &mut Overlapped) {
        let mut transferred: u32 = 0;
        unsafe {
            let _ = CancelIo(hpipe);
            let _ = GetOverlappedResult(
                hpipe,
                (ov as *mut Overlapped).cast::<c_void>(),
                &mut transferred,
                1,
            );
        }
    }

    fn try_send_payload(pipe_name: &str, data: &[u8], max_attempts: usize) -> bool {
        let wide = to_wide_nul(pipe_name);
        for _ in 0..max_attempts {
            unsafe {
                let handle = CreateFileW(
                    wide.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    0,
                );
                if handle != INVALID_HANDLE_VALUE {
                    let mut total = 0usize;
                    let mut ok = true;
                    while total < data.len() {
                        let mut written: u32 = 0;
                        let chunk = &data[total..];
                        if WriteFile(
                            handle,
                            chunk.as_ptr(),
                            chunk.len() as u32,
                            &mut written,
                            std::ptr::null_mut(),
                        ) == 0
                        {
                            ok = false;
                            break;
                        }
                        if written == 0 {
                            break;
                        }
                        total += written as usize;
                    }
                    if ok && total == data.len() {
                        let _ = FlushFileBuffers(handle);
                    }
                    let _ = CloseHandle(handle);
                    return ok && total == data.len();
                }

                let err = GetLastError();
                if err == ERROR_PIPE_BUSY {
                    let _ = WaitNamedPipeW(wide.as_ptr(), 250);
                    continue;
                }
                if err == ERROR_FILE_NOT_FOUND {
                    return false;
                }
                thread::sleep(Duration::from_millis(30));
            }
        }
        false
    }

    enum ConnectState {
        Connected,
        Stop,
        Retry,
    }

    fn wait_for_client_overlapped(
        hpipe: isize,
        io_event: isize,
        stop_event: isize,
    ) -> ConnectState {
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut ov = Overlapped::with_event(io_event);
        let ok = unsafe { ConnectNamedPipe(hpipe, (&mut ov as *mut Overlapped).cast::<c_void>()) };
        if ok != 0 {
            return ConnectState::Connected;
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            return ConnectState::Connected;
        }
        if err != ERROR_IO_PENDING {
            return ConnectState::Retry;
        }

        let handles = [stop_event, io_event];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 {
            cancel_and_drain_io(hpipe, &mut ov);
            return ConnectState::Stop;
        }
        if wait == WAIT_OBJECT_0 + 1 {
            let mut transferred: u32 = 0;
            let done = unsafe {
                GetOverlappedResult(
                    hpipe,
                    (&mut ov as *mut Overlapped).cast::<c_void>(),
                    &mut transferred,
                    1,
                )
            };
            if done != 0 {
                return ConnectState::Connected;
            }
            return ConnectState::Retry;
        }

        cancel_and_drain_io(hpipe, &mut ov);
        ConnectState::Retry
    }

    /// Читает сообщение из `OVERLAPPED` Named Pipe с ограничением размера и таймаутом на каждый чанк.
    /// Возвращает `None`, если поступил сигнал остановки сервера или клиент завис по таймауту.
    fn read_all_bounded_overlapped(
        hpipe: isize,
        io_event: isize,
        stop_event: isize,
    ) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];

        loop {
            if out.len() >= MAX_IPC_PAYLOAD_BYTES {
                break;
            }

            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = Overlapped::with_event(io_event);
            let mut n_read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    hpipe,
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    &mut n_read,
                    (&mut ov as *mut Overlapped).cast::<c_void>(),
                )
            };

            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    let handles = [stop_event, io_event];
                    let wait = unsafe {
                        WaitForMultipleObjects(2, handles.as_ptr(), 0, CLIENT_READ_TIMEOUT_MS)
                    };
                    if wait == WAIT_OBJECT_0 + 1 {
                        let done = unsafe {
                            GetOverlappedResult(
                                hpipe,
                                (&mut ov as *mut Overlapped).cast::<c_void>(),
                                &mut n_read,
                                1,
                            )
                        };
                        if done == 0 {
                            let res_err = unsafe { GetLastError() };
                            if res_err == ERROR_BROKEN_PIPE {
                                break;
                            }
                            return None;
                        }
                    } else {
                        cancel_and_drain_io(hpipe, &mut ov);
                        return None;
                    }
                } else {
                    break;
                }
            }

            if n_read == 0 {
                break;
            }
            let take = (n_read as usize).min(MAX_IPC_PAYLOAD_BYTES.saturating_sub(out.len()));
            out.extend_from_slice(&chunk[..take]);
        }

        Some(out)
    }

    pub struct SingleInstanceServer {
        stopping: Arc<AtomicBool>,
        stop_event: Arc<OwnedHandle>,
        worker: Option<JoinHandle<()>>,
    }

    impl SingleInstanceServer {
        pub fn shutdown(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            if self.stopping.swap(true, Ordering::AcqRel) {
                return;
            }
            unsafe {
                let _ = SetEvent(self.stop_event.raw());
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for SingleInstanceServer {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    pub(super) fn acquire_or_forward_named<F>(
        pipe_name: &str,
        payload: &InstancePayload,
        on_incoming: F,
    ) -> SingleInstanceOutcome
    where
        F: Fn(InstancePayload) + Send + 'static,
    {
        let wide_name = to_wide_nul(pipe_name);
        let encoded = payload.encode_json().unwrap_or_else(|| b"{}".to_vec());

        // Пробуем создать единственный серверный канал (`FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED`).
        // При одновременном запуске нескольких копий из Проводника ровно одна получит хендл,
        // а остальные получат ERROR_ACCESS_DENIED и передадут свои файлы победителю.
        let hpipe_raw = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                MAX_IPC_PAYLOAD_BYTES as u32,
                0,
                std::ptr::null(),
            )
        };

        if hpipe_raw == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED || err == ERROR_PIPE_BUSY {
                if try_send_payload(pipe_name, &encoded, 12) {
                    info!("Forwarded launch arguments to existing OPVS instance");
                    return SingleInstanceOutcome::ForwardedToExisting;
                }
                warn!(
                    err,
                    "Existing OPVS pipe did not accept handoff; continuing as independent instance"
                );
            } else {
                warn!(err, "Failed to create single-instance Named Pipe");
            }
            return SingleInstanceOutcome::Independent;
        }

        let hpipe = OwnedHandle(hpipe_raw);
        let Some(stop_event) = create_manual_event() else {
            warn!("Failed to create stop event for single-instance Named Pipe");
            return SingleInstanceOutcome::Independent;
        };
        let Some(io_event) = create_manual_event() else {
            warn!("Failed to create IO event for single-instance Named Pipe");
            return SingleInstanceOutcome::Independent;
        };

        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let stop_event = Arc::new(stop_event);
        let worker_stop_event = Arc::clone(&stop_event);
        let pipe_log = pipe_name.to_string();

        let worker = thread::Builder::new()
            .name("opvs-single-instance".into())
            .spawn(move || {
                info!(pipe = %pipe_log, "Single-instance Named Pipe server listening");
                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }

                    match wait_for_client_overlapped(
                        hpipe.raw(),
                        io_event.raw(),
                        worker_stop_event.raw(),
                    ) {
                        ConnectState::Stop => break,
                        ConnectState::Retry => {
                            let wait = unsafe { WaitForSingleObject(worker_stop_event.raw(), 25) };
                            if wait == WAIT_OBJECT_0 || stop_flag.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        ConnectState::Connected => {
                            if stop_flag.load(Ordering::Acquire) {
                                unsafe {
                                    let _ = DisconnectNamedPipe(hpipe.raw());
                                }
                                break;
                            }
                            let raw_opt = read_all_bounded_overlapped(
                                hpipe.raw(),
                                io_event.raw(),
                                worker_stop_event.raw(),
                            );
                            unsafe {
                                let _ = DisconnectNamedPipe(hpipe.raw());
                            }
                            if stop_flag.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some(raw) = raw_opt {
                                if let Some(msg) = InstancePayload::decode_json(&raw) {
                                    on_incoming(msg);
                                }
                            }
                        }
                    }
                }
            })
            .ok();

        if worker.is_none() {
            return SingleInstanceOutcome::Independent;
        }

        SingleInstanceOutcome::Primary(SingleInstanceServer {
            stopping,
            stop_event,
            worker,
        })
    }

    /// Атомарно захватывает роль главного экземпляра OPVS через Windows Named Pipe
    /// или пересылает `payload` в уже работающее окно.
    pub fn acquire_or_forward<F>(payload: &InstancePayload, on_incoming: F) -> SingleInstanceOutcome
    where
        F: Fn(InstancePayload) + Send + 'static,
    {
        let pipe_name = session_pipe_name();
        acquire_or_forward_named(&pipe_name, payload, on_incoming)
    }
}

#[cfg(target_os = "windows")]
pub use imp::{acquire_or_forward, SingleInstanceServer};

#[cfg(not(target_os = "windows"))]
pub struct SingleInstanceServer;

#[cfg(not(target_os = "windows"))]
impl SingleInstanceServer {
    pub fn shutdown(self) {}
}

#[cfg(not(target_os = "windows"))]
pub fn acquire_or_forward<F>(_payload: &InstancePayload, _on_incoming: F) -> SingleInstanceOutcome
where
    F: Fn(InstancePayload) + Send + 'static,
{
    SingleInstanceOutcome::Independent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_extracts_flags_urls_and_resolves_relative_paths() {
        let cwd = Path::new(r"D:\Downloads");
        let args = vec![
            "--portable".to_string(),
            "--MINIMIZED".to_string(),
            "--new-window".to_string(),
            "--unknown-flag".to_string(),
            "episode 01.mkv".to_string(),
            r"C:\Music\track.flac".to_string(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
            "--".to_string(),
            "--weird-file.mp3".to_string(),
        ];

        let parsed = CliLaunchOptions::parse(&args, Some(cwd));
        assert!(parsed.force_portable);
        assert!(parsed.start_minimized);
        assert!(parsed.new_window);
        assert!(parsed.has_targets());
        assert_eq!(
            parsed.paths,
            vec![
                PathBuf::from(r"D:\Downloads").join("episode 01.mkv"),
                PathBuf::from(r"C:\Music\track.flac"),
                PathBuf::from(r"D:\Downloads").join("--weird-file.mp3"),
            ]
        );
        assert_eq!(
            parsed.urls,
            vec!["https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string()]
        );
    }

    #[test]
    fn ipc_payload_roundtrips_and_enforces_size_limit() {
        let payload = InstancePayload {
            paths: vec![r"F:\Music\01.flac".into()],
            urls: vec!["https://open.spotify.com/".into()],
            show_window: true,
        };
        let encoded = payload.encode_json().unwrap();
        let decoded = InstancePayload::decode_json(&encoded).unwrap();
        assert_eq!(decoded, payload);

        assert_eq!(InstancePayload::decode_json(&[]), None);
        let huge = vec![b'a'; MAX_IPC_PAYLOAD_BYTES + 1];
        assert_eq!(InstancePayload::decode_json(&huge), None);
    }

    #[test]
    fn coalescer_batches_explorer_multiselect_dedups_and_respects_max_wait() {
        let mut c = IpcTargetCoalescer::new();
        let t0 = Instant::now();

        c.push(vec![PathBuf::from(r"F:\Music\01.flac")], vec![], t0);
        assert!(c.take_ready(t0 + Duration::from_millis(120)).is_none());

        c.push(
            vec![
                PathBuf::from(r"F:\Music\02.flac"),
                PathBuf::from(r"F:\Music\01.flac"),
            ],
            vec![],
            t0 + Duration::from_millis(140),
        );
        assert!(c.take_ready(t0 + Duration::from_millis(300)).is_none());

        let (paths, urls) = c
            .take_ready(t0 + Duration::from_millis(140 + IPC_COALESCE_QUIET_MS))
            .expect("batch ready after quiet window");
        assert_eq!(
            paths,
            vec![
                PathBuf::from(r"F:\Music\01.flac"),
                PathBuf::from(r"F:\Music\02.flac"),
            ]
        );
        assert!(urls.is_empty());

        // Постоянный поток файлов принудительно сбрасывается по IPC_COALESCE_MAX_WAIT_MS
        let base = t0 + Duration::from_secs(5);
        for i in 0..8u64 {
            c.push(
                vec![PathBuf::from(format!(r"F:\Music\{i:02}.flac"))],
                vec![],
                base + Duration::from_millis(i * 150),
            );
        }
        let (flushed, _) = c
            .take_ready(base + Duration::from_millis(IPC_COALESCE_MAX_WAIT_MS))
            .expect("batch forced after max wait");
        assert_eq!(flushed.len(), 8);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn overlapped_named_pipe_forwards_payload_and_shuts_down_without_hanging() {
        let pipe = format!(r"\\.\pipe\OPVS_SingleInstance_Test_{}", std::process::id());
        let (tx, rx) = std::sync::mpsc::channel::<InstancePayload>();

        let primary =
            match imp::acquire_or_forward_named(&pipe, &InstancePayload::default(), move |msg| {
                let _ = tx.send(msg);
            }) {
                SingleInstanceOutcome::Primary(srv) => srv,
                _ => panic!("expected primary single-instance server"),
            };

        let forwarded_payload = InstancePayload {
            paths: vec![r"F:\Music\test.flac".to_string()],
            urls: vec![],
            show_window: true,
        };
        assert!(matches!(
            imp::acquire_or_forward_named(&pipe, &forwarded_payload, |_| {}),
            SingleInstanceOutcome::ForwardedToExisting
        ));

        let received = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("primary must receive forwarded payload");
        assert_eq!(received, forwarded_payload);

        let t0 = Instant::now();
        primary.shutdown();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "overlapped Named Pipe shutdown must be immediate"
        );

        // После shutdown канал освобождён и может быть захвачен снова
        let rebound =
            match imp::acquire_or_forward_named(&pipe, &InstancePayload::default(), |_| {}) {
                SingleInstanceOutcome::Primary(srv) => srv,
                _ => panic!("pipe handle must be released after shutdown"),
            };
        rebound.shutdown();
    }
}

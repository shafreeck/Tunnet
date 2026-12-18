use crate::manager::CoreManager;
use log::{debug, error, info, warn};
use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::io::{BufRead, BufReader};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, Runtime};


use crate::libbox;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[derive(serde::Serialize, Clone, Debug)]
pub struct ProxyStatus {
    pub is_running: bool,
    pub node: Option<crate::profile::Node>, // Keep for compatibility, might be a virtual node for group
    pub target_id: Option<String>,
    pub target_name: Option<String>,
    pub target_type: Option<String>, // "node" or "group"
    pub tun_mode: bool,
    pub routing_mode: String,
    pub clash_api_port: Option<u16>,
    pub helper_api_port: Option<u16>,
    pub running_settings: Option<crate::settings::AppSettings>,
    pub starting: bool,
}
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct ProxyNodeStatus {
    pub name: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub alive: bool,
    pub udp: bool,
    pub xudp: bool,
    pub tfo: bool,
    pub delay: Option<u16>,
    pub now: Option<String>, // currently selected node name for selector
}
#[derive(serde::Serialize, Clone, Debug)]
pub struct LogEvent {
    pub source: String, // "local" or "helper"
    pub message: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ConnectionMetadata {
    pub network: String,
    #[serde(rename = "type")]
    pub c_type: String,
    #[serde(rename = "sourceIP")]
    pub source_ip: String,
    #[serde(rename = "destinationIP")]
    pub destination_ip: String,
    #[serde(rename = "sourcePort")]
    pub source_port: String,
    #[serde(rename = "destinationPort")]
    pub destination_port: String,
    pub host: String,
    pub process: Option<String>,
    #[serde(rename = "processPath")]
    pub process_path: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Connection {
    pub id: String,
    pub metadata: ConnectionMetadata,
    pub upload: u64,
    pub download: u64,
    pub start: String,
    pub chains: Vec<String>,
    pub rule: String,
    #[serde(rename = "rulePayload")]
    pub rule_payload: String,
    pub source: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ConnectionsResponse {
    #[serde(rename = "downloadTotal")]
    pub download_total: u64,
    #[serde(rename = "uploadTotal")]
    pub upload_total: u64,
    pub connections: Vec<Connection>,
}

pub struct ProxyService<R: Runtime> {
    app: AppHandle<R>,
    manager: CoreManager<R>,
    local_proxy_running: Mutex<bool>,
    tun_mode: Mutex<bool>,

    latest_node: Mutex<Option<crate::profile::Node>>,
    latest_routing_mode: Mutex<String>,
    clash_api_port: Mutex<Option<u16>>,
    helper_api_port: Mutex<Option<u16>>,
    start_lock: tokio::sync::Mutex<()>, // Ensure serialized start operations
    internal_client: reqwest::Client,
    active_network_services: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    local_log_fd: Mutex<Option<i64>>,
    log_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    traffic_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    running_settings: Mutex<Option<crate::settings::AppSettings>>,
    is_starting: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last_wake_up_time: std::sync::Arc<std::sync::atomic::AtomicI64>,
    latest_traffic: std::sync::Arc<std::sync::Mutex<(u64, u64)>>,
    latest_logs: std::sync::Arc<std::sync::Mutex<VecDeque<LogEvent>>>,
}

impl<R: Runtime> ProxyService<R> {
    pub fn new(app: AppHandle<R>) -> Self {
        let manager = CoreManager::new(app.clone());
        let internal_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap_or_default();

        let initial_tun_mode = manager.load_settings().map(|s| s.tun_mode).unwrap_or(false);

        Self {
            app: app.clone(),
            local_proxy_running: Mutex::new(false),
            tun_mode: Mutex::new(initial_tun_mode),
            latest_node: Mutex::new(None),
            latest_routing_mode: Mutex::new("rule".to_string()),
            clash_api_port: Mutex::new(None),
            helper_api_port: Mutex::new(None),
            start_lock: tokio::sync::Mutex::new(()),
            manager,
            internal_client,
            active_network_services: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            local_log_fd: Mutex::new(None),
            log_running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            traffic_running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            running_settings: Mutex::new(None),
            is_starting: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_wake_up_time: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            latest_traffic: std::sync::Arc::new(std::sync::Mutex::new((0, 0))),
            latest_logs: std::sync::Arc::new(std::sync::Mutex::new(VecDeque::with_capacity(200))),
        }
    }

    pub fn get_latest_traffic(&self) -> (u64, u64) {
        if let Ok(traffic) = self.latest_traffic.lock() {
            *traffic
        } else {
            (0, 0)
        }
    }

    pub fn poll_logs(&self) -> Vec<LogEvent> {
        if let Ok(mut logs) = self.latest_logs.lock() {
            logs.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub fn trigger_wake_up(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        self.last_wake_up_time.store(now, std::sync::atomic::Ordering::SeqCst);
        debug!("ProxyService: System wake-up triggered at {}ms. Buffering logs/traffic...", now);
    }

    pub fn init(&self) {
        // Synchronize initial log level
        if let Ok(settings) = self.manager.load_settings() {
            self.apply_log_level(&settings.log_level);
        }

        // Ensure helper cleans up too (in case of previous crash/TUN mode residue)
        // Spawn a thread to avoid blocking the main UI thread if the helper is hung
        std::thread::spawn(|| {
            crate::helper_client::HelperClient::new().stop_proxy().ok();
        });
        
        self.warmup_network_cache();
    }

    pub async fn maybe_auto_connect(&self) {
        info!("Checking auto-connect settings...");
        let settings = match self.manager.load_settings() {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to load settings for auto-connect: {}", e);
                return;
            }
        };

        if !settings.auto_connect {
            info!("Auto-connect disabled.");
            return;
        }

        info!("Auto-connect enabled. Checking for active target...");
        if let Some(target_id) = settings.active_target_id {
            // Set starting state
            self.is_starting.store(true, std::sync::atomic::Ordering::SeqCst);

            // Emit connecting state to frontend
            self.app.emit("proxy-transition", serde_json::json!({ "state": "connecting" })).ok();

            // Find the active node from all available nodes
            let nodes = match self.get_nodes() {
                Ok(n) => n,
                Err(e) => {
                    error!("Failed to load nodes for auto-connect: {}", e);
                    self.is_starting.store(false, std::sync::atomic::Ordering::SeqCst);
                    self.app.emit("proxy-transition", serde_json::json!({ "state": "idle" })).ok();
                    return;
                }
            };

            let node = nodes.into_iter().find(|n| n.id == target_id);
            
            // Wait a bit to ensure system network is ready?
            tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

            info!("Triggering auto-connect with target_id: {}", target_id);
            let mode = settings.routing_mode.clone().unwrap_or("rule".to_string());
            if let Err(e) = self.start_proxy(node, settings.tun_mode, mode).await {
                error!("Auto-connect failed: {}", e);
            } else {
                info!("Auto-connect successful.");
            }
            
            // Reset starting state
            self.is_starting.store(false, std::sync::atomic::Ordering::SeqCst);
            
            // Emit idle state to frontend (success or fail, loading is done)
            self.app.emit("proxy-transition", serde_json::json!({ "state": "idle" })).ok();
        } else {
            warn!("Auto-connect enabled but no active target selected.");
        }
    }

    pub async fn start_proxy(
        &self,
        node_opt: Option<crate::profile::Node>,
        tun_mode: bool,
        // mode: "global" | "rule" | "direct"
        routing_mode: String,
    ) -> Result<(), String> {
        info!("start_proxy: acquiring lock...");
        let _lock = self.start_lock.lock().await;
        info!("start_proxy: lock acquired, checking download...");
        // Mark as starting so frontend shows loading state even during restart
        self.is_starting.store(true, std::sync::atomic::Ordering::SeqCst);

        info!("start_proxy: download check done, ensuring DBs...");
        self.manager.ensure_databases().await?;
        let core_path = std::path::PathBuf::new();
        let routing_mode = routing_mode.to_lowercase();
        let node_name = node_opt.as_ref().map(|n| n.name.as_str()).unwrap_or("None");

        info!(
            "start_proxy: tun={}, mode={}, node={}, current_internal_mode={:?}",
            tun_mode,
            routing_mode,
            node_name,
            self.latest_routing_mode.lock().unwrap()
        );
        let is_running = self.is_proxy_running();
        let prev_tun = *self.tun_mode.lock().unwrap();

        // Update state
        *self.latest_node.lock().unwrap() = node_opt.clone();
        *self.tun_mode.lock().unwrap() = tun_mode;
        *self.latest_routing_mode.lock().unwrap() = routing_mode.clone();

        // 4. Generate & Write Config
        self.stage_databases()?;

        // Generate Config
        // Note: We need settings for port allocation and system proxy retention checks
        let mut settings = match self.manager.load_settings() {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to load settings: {}", e);
                crate::settings::AppSettings::default()
            }
        };

        // Sync tun_mode to settings if different (and persist if needed, but usually we just use the runtime arg)
        // Actually, start_proxy is the source of truth for "active" mode, so we should update settings to match request.
        if settings.tun_mode != tun_mode {
            info!("start_proxy: updating persisted tun_mode to {}", tun_mode);
            settings.tun_mode = tun_mode;
            if let Err(e) = self.manager.save_settings(&settings) {
                error!("Failed to persist tun_mode update: {}", e);
            }
        }
        
        let mode_val = Some(routing_mode.clone());
        if settings.routing_mode != mode_val {
            info!("start_proxy: updating persisted routing_mode to {}", routing_mode);
            settings.routing_mode = mode_val;
            if let Err(e) = self.manager.save_settings(&settings) {
                error!("Failed to persist routing_mode update: {}", e);
            }
        }

        // Synchronize log level
        self.apply_log_level(&settings.log_level);

        // Decision: Retain System Proxy?
        // We retain if:
        // 1. Proxy was running
        // 2. TUN mode matches previous state (switching modes might need clean slate)
        // 3. Mixed Port matches previous state (technically we can overwrite, but let's be safe)
        // Note: For now, we assume if is_running is true, we can retain.
        // enable_system_proxy will overwrite settings anyway if they changed.
        // The important part is avoiding 'disable'.
        // Retain only if tun_mode hasn't changed severely.
        let retain_system_proxy = is_running && (prev_tun == tun_mode);

        if is_running {
            info!(
                "Restarting proxy (retain_system_proxy={})...",
                retain_system_proxy
            );
        }

        // Full restart required (e.g., switched TUN mode or not running)
        info!("start_proxy: calling stop_proxy_internal...");
        // Broadcast stop event so frontend knows we are restarting (starting=true in status)
        self.stop_proxy_internal(true, retain_system_proxy).await;
        info!("start_proxy: stop_proxy_internal returned.");
        // Add a small delay to ensure ports are released (especially for Libbox FFI)
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

        // Give OS a small grace period to release TUN interface resources
        // Reduced from 200ms to 50ms for optimization
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Allocate a dynamic port for Clash API with retries
        let mut clash_port = None;
        for _ in 0..3 {
            if let Ok(l) = std::net::TcpListener::bind("127.0.0.1:0") {
                if let Ok(addr) = l.local_addr() {
                    clash_port = Some(addr.port());
                    break;
                }
            }
        }

        if clash_port.is_none() {
            warn!(
                "Failed to allocate Clash API port using dynamic bind, using default fallback 9090"
            );
            clash_port = Some(9090);
        }

        if let Some(port) = clash_port {
            info!("Allocated Clash API port: {}", port);
        } else {
            warn!("Failed to allocate Clash API port");
        }

        *self.clash_api_port.lock().unwrap() = clash_port;

        // In Dual-Instance mode, we might need multiple configs.
        // For simplicity, we'll write the "helper" config if tun is requested,
        // and always write the "local" config.

        let config_file_path = self
            .app
            .path()
            .app_local_data_dir()
            .unwrap()
            .join("config.json");
        let helper_config_path = self
            .app
            .path()
            .app_local_data_dir()
            .unwrap()
            .join("helper_config.json");

        // All platforms: Dual Instance (Privileged Helper for TUN)
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables, unused_assignments))]
        let mut tun_ipv6_enabled = false;
        if tun_mode {
            // Allocate a separate port for Helper API
            let mut helper_port = None;
            for _ in 0..3 {
                if let Ok(l) = std::net::TcpListener::bind("127.0.0.1:0") {
                    if let Ok(addr) = l.local_addr() {
                        helper_port = Some(addr.port());
                        break;
                    }
                }
            }
            if helper_port.is_none() {
                // Fallback to clash_port + 1 (safe guess)
                helper_port = clash_port.map(|p| p + 1);
            }

            info!("Allocated Helper API port: {:?}", helper_port);

            // CRITICAL FIX: In TUN mode, the frontend needs to connect to the HELPER's API port
            // to see traffic stats. We must update the shared state to reflect this.
            if let Some(hp) = helper_port {
                *self.helper_api_port.lock().unwrap() = Some(hp);
            }

            tun_ipv6_enabled = self.write_config(
                node_opt.as_ref(),
                crate::config::ConfigMode::TunOnly,
                &routing_mode,
                &settings,
                helper_port,
            )?;
            std::fs::rename(&config_file_path, &helper_config_path)
                .map_err(|e| e.to_string())?;
        }

        let _ = self.write_config(
            node_opt.as_ref(),
            crate::config::ConfigMode::SystemProxyOnly,
            &routing_mode,
            &settings,
            clash_port,
        )?;

        // Loop for retrying startup if port is temporarily held (TIME_WAIT race)
        let max_retries = 60;
        let mut last_error = String::new();

        for attempt in 1..=max_retries {
            if attempt > 1 {
                debug!("Retry attempt {} for proxy startup...", attempt);
            }

            let startup_result = async {
                // 1. Prepare local log pipe
                let (reader, writer) = os_pipe::pipe().map_err(|e| e.to_string())?;

                #[cfg(unix)]
                let log_fd = {
                    use std::os::unix::io::IntoRawFd;
                    writer.into_raw_fd() as i64
                };
                #[cfg(windows)]
                let log_fd = {
                    use std::os::windows::io::IntoRawHandle;
                    writer.into_raw_handle() as i64
                };

                // Store FD for reference (Go owns it now, we don't close it)
                *self.local_log_fd.lock().unwrap() = Some(log_fd);
                self.log_running
                    .store(true, std::sync::atomic::Ordering::SeqCst);

                // Spawn local log forwarder with backpressure protection
                let log_running_clone = self.log_running.clone();
                let last_wake_clone = self.last_wake_up_time.clone();
                let latest_logs_clone = self.latest_logs.clone();
                std::thread::spawn(move || {
                    let reader = BufReader::new(reader);
                    // Experiment: Slight delay to prevent IPC flooding during boot/wake bursts
                    let mut log_batch = Vec::with_capacity(10);
                    let mut last_emit = std::time::Instant::now();

                    for line in reader.lines() {
                        if !log_running_clone.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        if let Ok(l) = line {
                            log_batch.push(l);
                            
                            // Emit every 5 lines or every 100ms
                            if log_batch.len() >= 5 || last_emit.elapsed().as_millis() > 100 {
                                // Wake-up Silence Barrier: Avoid saturating IPC while WebKit/GPU is re-initializing
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as i64;
                                let last_wake = last_wake_clone.load(std::sync::atomic::Ordering::SeqCst);
                                
                                if (now - last_wake) < 1500 && last_wake > 0 {
                                    // Slow down during silence period
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                } else {
                                    for msg in log_batch.drain(..) {
                                        // REFACTOR: Instead of pushing via IPC (emit_to), we buffer for polling
                                        if let Ok(mut logs_guard) = latest_logs_clone.lock() {
                                            let logs: &mut VecDeque<LogEvent> = &mut *logs_guard;
                                            if logs.len() >= 200 {
                                                logs.pop_front();
                                            }
                                            logs.push_back(LogEvent {
                                                source: "local".to_string(),
                                                message: msg,
                                            });
                                        }
                                    }
                                    last_emit = std::time::Instant::now();
                                }
                            }
                        }
                    }
                    debug!("Local log forwarder terminated.");
                });

                // 2. Start Main App Proxy (Port Listener)
                info!("Starting local proxy instance (attempt {})...", attempt);
                let config_str =
                    std::fs::read_to_string(&config_file_path).map_err(|e| e.to_string())?;
                let c_config = CString::new(config_str).map_err(|_| "Config holds null bytes")?;

                unsafe {
                    let err_ptr = libbox::LibboxStart(c_config.as_ptr(), log_fd);
                    if !err_ptr.is_null() {
                        let err_msg = CStr::from_ptr(err_ptr).to_string_lossy().into_owned();
                        error!("Local LibboxStart failed: {}", err_msg);
                        return Err(err_msg);
                    }
                }
                *self.local_proxy_running.lock().unwrap() = true;

                // Make sure writer stays alive as long as Libbox needs it?
                // Actually Libbox Start returns, but the Go instance stays running.
                // Go's os.NewFile(fd) will keep the FD alive.
                // But Rust's `writer` will be dropped here.
                // We should probably leak the writer or keep it in the ProxyService.
                // Or Go's os.NewFile might duplicate the FD?
                // In Go, os.NewFile doesn't dup. It just wraps.
                // So if we drop `writer` in Rust, the FD is closed.
                // We must keep it alive.
                // Let's drop it explicitly after Stop.
                // But for now, let's just leak it or or put it in a global.

                // 3. Start TUN Instance (Specialized Port-less config) if requested
                if tun_mode {
                    // Windows: Check if Helper Service is installed, install if not
                    #[cfg(target_os = "windows")]
                    {
                        use crate::installer::HelperInstaller;
                        let installer = HelperInstaller::new(self.app.clone());
                        
                        if !installer.is_installed() {
                            info!("Windows Helper Service not installed, installing...");
                            installer.install().map_err(|e| {
                                format!("Failed to install Windows Helper Service: {}. Please run the application as administrator.", e)
                            })?;
                            info!("Windows Helper Service installed successfully");
                        }
                        
                        // Ensure Helper Service is running
                        self.ensure_windows_helper()?;
                    }
                    
                    info!(
                        "Starting specialized TUN instance via Helper (attempt {})...",
                        attempt
                    );
                    let client = crate::helper_client::HelperClient::new();
                    let helper_config_str =
                        std::fs::read_to_string(&helper_config_path).map_err(|e| e.to_string())?;

                    let helper_log_path = self
                        .app
                        .path()
                        .app_local_data_dir()
                        .unwrap()
                        .join("logs")
                        .join("helper.log");

                    // Ensure logs dir exists
                    if let Some(p) = helper_log_path.parent() {
                        let _ = std::fs::create_dir_all(p);
                    }

                    // Tailing Helper Log
                    let log_path_clone = helper_log_path.clone();
                    let log_running_clone = self.log_running.clone();
                    let latest_logs_clone = self.latest_logs.clone();
                    tauri::async_runtime::spawn(async move {
                        info!("Helper log tailer started for {:?}", log_path_clone);
                        
                        let mut file = None;
                        for i in 0..20 {
                            if !log_running_clone.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            match tokio::fs::File::open(&log_path_clone).await {
                                Ok(f) => {
                                    file = Some(f);
                                    break;
                                }
                                Err(e) => {
                                    if i % 5 == 0 {
                                        debug!("Waiting for helper log file (attempt {}): {}. Path: {:?}", i, e, log_path_clone);
                                    }
                                }
                            }
                            tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
                        }

                        if let Some(mut file) = file {
                            use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader as AsyncBufReader, SeekFrom};
                            let mut pos = file.seek(SeekFrom::End(0)).await.unwrap_or(0);
                            #[cfg(unix)]
                            let mut current_ino = {
                                use std::os::unix::fs::MetadataExt;
                                file.metadata().await.ok().map(|m| m.ino())
                            };
                            let mut reader = AsyncBufReader::new(file);
                            loop {
                                if !log_running_clone.load(std::sync::atomic::Ordering::SeqCst) {
                                    break;
                                }
                                let mut line = String::new();
                                match reader.read_line(&mut line).await {
                                    Ok(0) => {
                                        tokio::time::sleep(tokio::time::Duration::from_millis(200))
                                            .await;
                                        if let Ok(meta) = tokio::fs::metadata(&log_path_clone).await {
                                            let rotated = {
                                                #[cfg(unix)]
                                                {
                                                    use std::os::unix::fs::MetadataExt;
                                                    meta.len() < pos
                                                        || current_ino
                                                            .map(|ino| meta.ino() != ino)
                                                            .unwrap_or(false)
                                                }
                                                #[cfg(not(unix))]
                                                {
                                                    meta.len() < pos
                                                }
                                            };
                                            if rotated {
                                                if let Ok(new_file) =
                                                    tokio::fs::File::open(&log_path_clone).await
                                                {
                                                    #[cfg(unix)]
                                                    {
                                                        use std::os::unix::fs::MetadataExt;
                                                        current_ino =
                                                            new_file.metadata().await.ok().map(|m| m.ino());
                                                    }
                                                    pos = 0;
                                                    reader = AsyncBufReader::new(new_file);
                                                }
                                            }
                                        }
                                    }
                                    Ok(n) => {
                                        pos += n as u64;
                                        let message = line.trim();
                                        if !message.is_empty() {
                                            // REFACTOR: Instead of pushing via IPC (emit_to), we buffer for polling
                                            if let Ok(mut logs_guard) = latest_logs_clone.lock() {
                                                let logs: &mut VecDeque<LogEvent> = &mut *logs_guard;
                                                if logs.len() >= 200 {
                                                    logs.pop_front();
                                                }
                                                logs.push_back(LogEvent {
                                                    source: "helper".to_string(),
                                                    message: message.to_string(),
                                                });
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        error!("Error reading helper log: {}", e);
                                        break;
                                    }
                                }
                            }
                        } else {
                            error!("Failed to open helper log file after 20 attempts. Path: {:?}", log_path_clone);
                        }
                        info!("Helper log tailer terminated.");
                    });

                    let result = client
                        .start_proxy(
                            helper_config_str,
                            core_path.to_string_lossy().to_string(),
                            self.app
                                .path()
                                .app_local_data_dir()
                                .unwrap()
                                .to_string_lossy()
                                .to_string(),
                            helper_log_path.to_string_lossy().to_string(),
                        )
                        .map_err(|e| e.to_string());

                    if let Err(e) = result {
                        error!("TUN Helpber start failed: {}", e);
                        // Clean up local proxy before retrying
                        unsafe {
                            libbox::LibboxStop();
                        }
                        *self.local_proxy_running.lock().unwrap() = false;
                        return Err(e);
                    }
                }

                if tun_mode && settings.dns_hijack {
                    #[cfg(target_os = "macos")]
                    {
                        info!("TUN mode active: Steering DNS to ensure interception...");
                        if let Ok(output) = std::process::Command::new("/usr/sbin/networksetup")
                            .arg("-listallnetworkservices")
                            .output()
                        {
                            let stdout = String::from_utf8_lossy(&output.stdout);
                            for service in stdout.lines() {
                                if service.contains('*') || service.is_empty() {
                                    continue;
                                }
                                let s = service.trim();
                                let mut args = vec!["-setdnsservers", s, "8.8.8.8", "223.5.5.5"];
                                if tun_ipv6_enabled {
                                    args.push("2001:4860:4860::8888");
                                }
                                let _ = std::process::Command::new("/usr/sbin/networksetup")
                                    .args(&args)
                                    .output();
                            }
                        }
                    }
                }

                if settings.system_proxy {
                    self.enable_system_proxy(settings.mixed_port);
                }

                // Wait for services to be ready
                if !self.wait_for_port(settings.mixed_port, 2000).await {
                    error!(
                        "Proxy port {} is not responding after startup.",
                        settings.mixed_port
                    );
                    self.stop_proxy_internal(false, retain_system_proxy).await;
                    return Err(format!("Proxy port {} not responding", settings.mixed_port));
                }

                if let Some(p) = clash_port {
                    if !self.wait_for_port(p, 2000).await {
                        error!("Clash API port {} is not responding.", p);
                        self.stop_proxy_internal(false, retain_system_proxy).await;
                        return Err(format!("Clash API port {} not responding", p));
                    }
                }

                *self.running_settings.lock().unwrap() = Some(settings.clone());
                let _ = self.app.emit("proxy-status-change", self.get_status());

                if let Some(node) = node_opt.as_ref() {
                    let node_id = node.id.clone();
                    let handle = self.app.clone();
                    tokio::spawn(async move {
                        if let Some(service) = handle.try_state::<ProxyService<R>>() {
                            let _ = service.probe_nodes_location(vec![node_id]).await;
                        }
                    });
                }

                Ok(())
            }
            .await;

            match startup_result {
                Ok(_) => {
                    self.start_traffic_monitor();
                    // Reset starting state BEFORE broadcasting success, so get_status() returns starting=false
                    self.is_starting.store(false, std::sync::atomic::Ordering::SeqCst);
                    // Emit status change so frontend knows we are running and doesn't double-start
                    self.app.emit("proxy-status-change", self.get_status()).ok();
                    return Ok(());
                }
                Err(e) => {
                    last_error = e.clone();
                    if e.contains("address already in use")
                        || e.contains("bind: address already in use")
                    {
                        warn!(
                            "Startup attempt {} failed: {}. Retrying in 500ms...",
                            attempt, e
                        );
                        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                        continue;
                    }
                    self.is_starting.store(false, std::sync::atomic::Ordering::SeqCst);
                    return Err(e);
                }
            }
        }

        self.is_starting.store(false, std::sync::atomic::Ordering::SeqCst);
        Err(format!(
            "Failed to start dual-instance proxy after {} attempts. Last error: {}",
            max_retries, last_error
        ))
    }

    pub async fn get_group_nodes(&self, group_id: &str) -> Result<Vec<ProxyNodeStatus>, String> {
        let _lock = self.start_lock.lock().await;
        if !self.is_proxy_running() {
            // Fallback: Calculate members from config without live status
            let groups = self.manager.load_groups().map_err(|e| e.to_string())?;
            let group = groups
                .iter()
                .find(|g| g.id == group_id)
                .ok_or("Group not found")?;

            let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
            let mut all_nodes = Vec::new();
            for p in profiles {
                all_nodes.extend(p.nodes);
            }

            let member_ids = match &group.source {
                crate::profile::GroupSource::Static { node_ids } => node_ids.clone(),
                crate::profile::GroupSource::Filter { criteria } => {
                    let keywords = criteria.keywords.as_deref().unwrap_or(&[]);
                    all_nodes
                        .iter()
                        .filter(|n| {
                            if keywords.is_empty() {
                                return true;
                            }
                            keywords.iter().any(|k| n.name.contains(k))
                        })
                        .map(|n| n.id.clone())
                        .collect()
                }
            };

            let status_list = member_ids
                .into_iter()
                .filter_map(|id| {
                    // Try to find node to get name/type
                    all_nodes
                        .iter()
                        .find(|n| n.id == id)
                        .map(|n| ProxyNodeStatus {
                            name: n.id.clone(), // ID is used as name in backend status logic usually?
                            // Wait, previous logic uses `all_resp` keys which are IDs (from config generation).
                            // In `generate_singbox_config`, nodes are keyed by their IDs (uuid or generated).
                            // So name here should be ID.
                            node_type: n.protocol.clone(),
                            alive: false,
                            udp: true, // assumption
                            xudp: false,
                            tfo: false,
                            delay: None,
                            now: None,
                        })
                })
                .collect();
            return Ok(status_list);
        }

        let port = self
            .ensure_clash_port()
            .ok_or("Clash API port not available")?;

        // Optimization: Just get all proxies once to map statuses
        let all_url = format!("http://127.0.0.1:{}/proxies", port);
        let all_resp = self
            .internal_client
            .get(&all_url)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch group nodes from Clash API: {}", e))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| format!("Failed to parse Clash API response: {}", e))?;

        let proxies = all_resp
            .get("proxies")
            .and_then(|v| v.as_object())
            .ok_or("Invalid response")?;

        let group_info = proxies.get(group_id).ok_or("Group not found")?;
        let all_members = group_info
            .get("all")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let current_selected = group_info.get("now").and_then(|v| v.as_str()).unwrap_or("");

        let mut status_list = Vec::new();
        for member_name in all_members {
            if let Some(node_info) = proxies.get(&member_name) {
                // Try to parse delay history or last delay
                let history = node_info.get("history").and_then(|v| v.as_array());
                let last_delay = history
                    .and_then(|h| h.last())
                    .and_then(|entry| entry.get("delay").and_then(|d| d.as_u64()))
                    .map(|d| d as u16);

                status_list.push(ProxyNodeStatus {
                    name: member_name.clone(),
                    node_type: node_info
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown")
                        .to_string(),
                    alive: last_delay.map(|_| true).unwrap_or(false), // Rough estimation
                    udp: node_info
                        .get("udp")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    xudp: node_info
                        .get("xudp")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    tfo: node_info
                        .get("tfo")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    delay: last_delay,
                    now: if member_name == current_selected {
                        Some(member_name.clone())
                    } else {
                        None
                    },
                });
            }
        }

        Ok(status_list)
    }

    pub async fn select_group_node(&self, group_id: &str, node_name: &str) -> Result<(), String> {
        let _lock = self.start_lock.lock().await;
        if !self.is_proxy_running() {
            return Err("Proxy is not running. Start proxy to select nodes.".to_string());
        }
        let port = self
            .ensure_clash_port()
            .ok_or("Clash API port not available")?;

        let payload = serde_json::json!({
            "name": node_name
        });

        let mut last_err = String::new();
        for _ in 0..3 {
            let url = format!(
                "http://127.0.0.1:{}/proxies/{}",
                port,
                urlencoding::encode(group_id)
            );
            let resp = self.internal_client.put(&url).json(&payload).send().await;

            match resp {
                Ok(res) if res.status().is_success() => {
                    // Persistence Logic: Update 'selected' field for ANY group.
                    // We load persisted groups first.
                    let mut groups = self.manager.load_groups().unwrap_or_default();

                    if let Some(g) = groups.iter_mut().find(|g| g.id == group_id) {
                        // Case A: User-defined group or already persisted implicit group
                        g.selected = Some(node_name.to_string());
                        if let Err(e) = self.manager.save_groups(&groups) {
                            warn!("Failed to persist group selection: {}", e);
                        } else {
                            info!(
                                "Persisted selection '{}' for group '{}'",
                                node_name, group_id
                            );
                        }
                    } else {
                        // Case B: Implicit group not yet persisted (first time selection)
                        // We need to fetch the full group definition from get_groups() which generates implicit ones
                        if let Ok(all_groups) = self.get_groups() {
                            if let Some(implicit_g) =
                                all_groups.into_iter().find(|g| g.id == group_id)
                            {
                                // Add to persisted list with new selection
                                let mut new_g = implicit_g.clone();
                                new_g.selected = Some(node_name.to_string());

                                // We only really need to save strict fields for implicit groups if we want to support overriding them fully?
                                // But saving the whole object is fine, get_groups merges it later or we just trust the saved one if it exists?
                                // Our get_groups logic:
                                // 1. Loads persisted.
                                // 2. Generates implicit.
                                // 3. Merges selected FROM persisted TO implicit.
                                // Wait, if we save it to groups.json, get_groups will load it as "persisted".
                                // But get_groups ALSO generates it as "implicit".
                                // We need to make sure we don't duplicate it in get_groups output.
                                //
                                // Let's check get_groups again.
                                // It loads groups (unwrap_or_default).
                                // Then it inserts Global/Sub/Region.
                                // If the ID already exists in loaded groups (because we saved it here),
                                // then we have a Duplicate ID problem unless get_groups handles it.
                                //
                                // Correct approach for Implicit Persist:
                                // We should probably NOT save the whole group to groups.json if it is implicit system group,
                                // OR we update get_groups to NOT generate implicit group if it exists in persisted list.
                                //
                                // Let's modify get_groups to dedup:
                                // implicit groups are added via push/insert.
                                //
                                // Ideally, valid groups.json should only contain User Defined groups + "Overlay" state for system groups.
                                // But our Group persistence is simple list.
                                //
                                // Let's stick to the current "Overlay" plan:
                                // 1. We SAVE the implicit group to groups.json (effectively converting it to persisted).
                                // 2. We MUST Fix get_groups to favor the persisted version or avoiding dupes.

                                groups.push(new_g);
                                if let Err(e) = self.manager.save_groups(&groups) {
                                    warn!("Failed to persist implicit group selection: {}", e);
                                } else {
                                    info!(
                                        "Persisted implicit group '{}' with selection '{}'",
                                        group_id, node_name
                                    );
                                }
                            }
                        }
                    }
                    return Ok(());
                }
                Ok(res) => {
                    last_err = format!(
                        "Failed to select node (HTTP {}): {:?}",
                        res.status(),
                        res.text().await.ok()
                    );
                }
                Err(e) => {
                    last_err = format!("Network error connecting to Clash API: {}", e);
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        Err(last_err)
    }

    pub async fn get_group_status(&self, group_id: &str) -> Result<String, String> {
        let _lock = self.start_lock.lock().await;
        let port = self
            .ensure_clash_port()
            .ok_or("Clash API port not available")?;

        // URL encode the group_id (tag)
        let url = format!(
            "http://127.0.0.1:{}/proxies/{}",
            port,
            urlencoding::encode(group_id)
        );

        let mut last_err = String::new();
        for _ in 0..3 {
            let resp = self.internal_client.get(&url).send().await;
            match resp {
                Ok(res) if res.status().is_success() => {
                    if let Ok(json) = res.json::<serde_json::Value>().await {
                        if let Some(now) = json.get("now").and_then(|v| v.as_str()) {
                            return Ok(now.to_string());
                        }
                    }
                    last_err = "Status missing 'now' field".to_string();
                }
                Ok(res) => {
                    last_err = format!(
                        "Failed to get status (HTTP {}): {:?}",
                        res.status(),
                        res.text().await.ok()
                    );
                }
                Err(e) => {
                    last_err = format!("Network error: {}", e);
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        Err(last_err)
    }

    pub fn export_node_link(&self, node_id: String) -> Result<String, String> {
        // 1. Load profiles to find the node
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        
        for p in profiles {
            if let Some(node) = p.nodes.iter().find(|n| n.id == node_id) {
                return Ok(node.to_link());
            }
        }
        
        Err("Node not found".to_string())
    }

    pub fn export_all_nodes(&self, format: String) -> Result<String, String> {
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        let mut all_nodes = Vec::new();
        for p in profiles {
            all_nodes.extend(p.nodes);
        }

        self.export_nodes_content(all_nodes, format)
    }

    pub fn export_profile_content(&self, profile_id: String, format: String) -> Result<String, String> {
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        let profile = profiles.iter().find(|p| p.id == profile_id).ok_or("Profile not found")?;

        self.export_nodes_content(profile.nodes.clone(), format)
    }

    pub fn export_node_content(&self, node_id: String, format: String) -> Result<String, String> {
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        let node = profiles.iter()
            .flat_map(|p| &p.nodes)
            .find(|n| n.id == node_id)
            .ok_or("Node not found")?;

        self.export_nodes_content(vec![node.clone()], format)
    }

    fn export_nodes_content(&self, nodes: Vec<crate::profile::Node>, format: String) -> Result<String, String> {
        match format.as_str() {
            "sip002" | "base64" => {
                let mut links = String::new();
                for node in nodes {
                    let link = node.to_link();
                    if !link.is_empty() {
                        links.push_str(&link);
                        links.push('\n');
                    }
                }
                 use base64::{engine::general_purpose, Engine as _};
                 let b64 = general_purpose::STANDARD.encode(links);
                 Ok(b64)
            }
            "tunnet" => {
                let mut links = String::new();
                for node in nodes {
                    let link = node.to_tunnet_link();
                    links.push_str(&link);
                    links.push('\n');
                }
                Ok(links)
            }
            "json" | "sing-box" => {
                // Generate standard Sing-box config using helper function
                self.build_singbox_config_from_nodes(nodes)
            }
            _ => Err("Unknown format".to_string())
        }
    }

    // Helper function to build Sing-box config from a list of nodes
    // Reuses the same ID-to-tag mapping logic as export_singbox_config
    fn build_singbox_config_from_nodes(&self, nodes: Vec<crate::profile::Node>) -> Result<String, String> {
        // Build ID to tag mapping with collision handling
        let mut id_to_tag = std::collections::HashMap::new();
        let mut used_tags = std::collections::HashSet::new();
        
        // Reserve system tags
        used_tags.insert("direct".to_string());
        used_tags.insert("block".to_string());

        // Map node IDs to unique tags
        for node in &nodes {
            let base_name = if node.name.is_empty() { 
                "unnamed".to_string() 
            } else { 
                node.name.clone() 
            };
            let mut tag = base_name.clone();
            let mut counter = 1;
            while used_tags.contains(&tag) {
                tag = format!("{} ({})", base_name, counter);
                counter += 1;
            }
            id_to_tag.insert(node.id.clone(), tag.clone());
            used_tags.insert(tag);
        }

        // Build outbounds - only actual nodes, no system outbounds
        let mut outbounds = Vec::new();

        // Convert nodes to outbounds with mapped tags
        for node in &nodes {
            let mut outbound = self.node_to_outbound(node);
            if let Some(tag) = id_to_tag.get(&node.id) {
                outbound.tag = tag.clone();
            }
            outbounds.push(outbound);
        }

        // Don't auto-generate proxy selector - let the importing client decide
        // This avoids creating useless groups when reimporting

        // Create the most minimal Sing-box config for node sharing
        // Only outbounds field - maximum compatibility and clarity
        let config = crate::config::SingBoxConfig {
            log: None,
            dns: None,
            inbounds: vec![],
            outbounds,
            route: None,
            experimental: None,
        };

        serde_json::to_string_pretty(&config).map_err(|e| e.to_string())
    }

    pub fn export_group_content(&self, group_id: String, format: String) -> Result<String, String> {
        let nodes = self.resolve_group_nodes(&group_id)?;
        self.export_nodes_content(nodes, format)
    }

    // New Helper: Resolve all nodes for a group (System or User-defined)
    fn resolve_group_nodes(&self, group_id: &str) -> Result<Vec<crate::profile::Node>, String> {
        // 1. Get Group Definition (try persisted, then generate implicit/system ones if missing)
        let groups = self.get_groups()?; 
        let group = groups.iter().find(|g| g.id == group_id).ok_or("Group not found")?;

        // 2. Get All Available Nodes
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        let mut all_nodes = Vec::new();
        for p in profiles {
            all_nodes.extend(p.nodes);
        }

        // 3. Filter Nodes based on Source
        let member_nodes = match &group.source {
            crate::profile::GroupSource::Static { node_ids } => {
                all_nodes.into_iter().filter(|n| node_ids.contains(&n.id)).collect()
            }
            crate::profile::GroupSource::Filter { criteria } => {
                let keywords = criteria.keywords.as_deref().unwrap_or(&[]);
                all_nodes.into_iter().filter(|n| {
                    if keywords.is_empty() { return true; }
                     keywords.iter().any(|k| n.name.contains(k))
                }).collect()
            }
        };

        Ok(member_nodes)
    }

    pub fn export_singbox_config(&self) -> Result<String, String> {
        let settings = self.manager.load_settings().unwrap_or_default();
        let mode = if settings.tun_mode {
            crate::config::ConfigMode::Combined
        } else {
            crate::config::ConfigMode::SystemProxyOnly
        };
        
        let mut cfg = crate::config::SingBoxConfig::new(None, mode, &settings.dns_servers, &settings.dns_strategy, "proxy");
        
        // Use remote rule-sets for portability
        if let Some(route) = &mut cfg.route {
            route.rule_set = Some(vec![
                crate::config::RuleSet {
                    rule_set_type: "remote".to_string(),
                    tag: "geoip-cn".to_string(),
                    format: "binary".to_string(),
                    path: None,
                    url: Some("https://raw.githubusercontent.com/SagerNet/sing-geoip/rule-set/geoip-cn.srs".to_string()),
                    download_detour: Some("direct".to_string()),
                    update_interval: Some("1d".to_string()),
                },
                crate::config::RuleSet {
                    rule_set_type: "remote".to_string(),
                    tag: "geosite-cn".to_string(),
                    format: "binary".to_string(),
                    path: None,
                    url: Some("https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-cn.srs".to_string()),
                    download_detour: Some("direct".to_string()),
                    update_interval: Some("1d".to_string()),
                },
                crate::config::RuleSet {
                    rule_set_type: "remote".to_string(),
                    tag: "geosite-ads".to_string(),
                    format: "binary".to_string(),
                    path: None,
                    url: Some("https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-category-ads-all.srs".to_string()),
                    download_detour: Some("direct".to_string()),
                    update_interval: Some("1d".to_string()),
                },
            ]);
        }

        // Add outbounds (Nodes & Groups)
        let profiles = self.manager.load_profiles().unwrap_or_default();
        let groups = self.get_groups().unwrap_or_default();
        // 1. Map IDs to readable Tags and handle collisions
        let mut id_to_tag = std::collections::HashMap::new();
        let mut used_tags = std::collections::HashSet::new();
        used_tags.insert("direct".to_string());
        used_tags.insert("block".to_string());
        used_tags.insert("dns".to_string());
        used_tags.insert("geoip-cn".to_string());
        used_tags.insert("geosite-cn".to_string());
        used_tags.insert("geosite-ads".to_string());

        // Node tags
        for profile in &profiles {
            for node in &profile.nodes {
                let base_name = if node.name.is_empty() { "unnamed".to_string() } else { node.name.clone() };
                let mut tag = base_name.clone();
                let mut counter = 1;
                while used_tags.contains(&tag) {
                    tag = format!("{} ({})", base_name, counter);
                    counter += 1;
                }
                id_to_tag.insert(node.id.clone(), tag.clone());
                used_tags.insert(tag);
            }
        }

        // Group tags
        for group in &groups {
            let base_name = if group.name.is_empty() { "unnamed-group".to_string() } else { group.name.clone() };
            let mut tag = base_name.clone();
            let mut counter = 1;
            while used_tags.contains(&tag) {
                tag = format!("{} ({})", base_name, counter);
                counter += 1;
            }
            id_to_tag.insert(group.id.clone(), tag.clone());
            used_tags.insert(tag);
        }

        // 2. Build Outbounds
        cfg = cfg.with_direct().with_block();

        // Nodes
        for profile in &profiles {
            for node in &profile.nodes {
                let mut outbound = self.node_to_outbound(node);
                if let Some(tag) = id_to_tag.get(&node.id) {
                    outbound.tag = tag.clone();
                }
                cfg.outbounds.push(outbound);
            }
        }

        // Groups
        for group in &groups {
            let mut members = Vec::new();
            match &group.source {
                crate::profile::GroupSource::Static { node_ids } => {
                    for id in node_ids {
                        if let Some(tag) = id_to_tag.get(id) {
                            members.push(tag.clone());
                        }
                    }
                }
                crate::profile::GroupSource::Filter { criteria } => {
                    let keywords = criteria.keywords.as_deref().unwrap_or(&[]);
                    for profile in &profiles {
                        for node in &profile.nodes {
                            if keywords.is_empty() || keywords.iter().any(|k| node.name.contains(k)) {
                                if let Some(tag) = id_to_tag.get(&node.id) {
                                    members.push(tag.clone());
                                }
                            }
                        }
                    }
                }
            }

            if !members.is_empty() {
                let outbound_type = match group.group_type {
                    crate::profile::GroupType::Selector => "selector",
                    crate::profile::GroupType::UrlTest { .. } => "urltest",
                };

                let tag = id_to_tag.get(&group.id).cloned().unwrap_or_else(|| group.id.clone());
                let mut outbound = crate::config::Outbound {
                    outbound_type: outbound_type.to_string(),
                    tag,
                    outbounds: Some(members),
                    ..Default::default()
                };

                if let crate::profile::GroupType::UrlTest { interval, tolerance } = group.group_type {
                    outbound.url = Some("https://www.gstatic.com/generate_204".to_string());
                    outbound.interval = Some(format!("{}s", interval));
                    outbound.tolerance = Some(tolerance as u16);
                }

                cfg.outbounds.push(outbound);
            }
        }

        // 5. Add MAIN 'proxy' outbound
        // Collect all proxy-capable outbounds (excluding direct/block)
        let mut proxy_members = Vec::new();
        for profile in &profiles {
            for node in &profile.nodes {
                if let Some(tag) = id_to_tag.get(&node.id) {
                     proxy_members.push(tag.clone());
                }
            }
        }
        for group in &groups {
             if let Some(tag) = id_to_tag.get(&group.id) {
                 proxy_members.push(tag.clone());
             }
        }

        if proxy_members.is_empty() {
             proxy_members.push("direct".to_string());
        }

        // Create 'proxy' selector
        cfg = cfg.with_selector_outbound("proxy", proxy_members);
        used_tags.insert("proxy".to_string());

        // 3. Add Rules
        let rules = self.manager.load_rules().unwrap_or_default();
        if let Some(route) = &mut cfg.route {
            use std::collections::HashSet;
            let used_tags_set: HashSet<_> = used_tags.into_iter().collect();
            for rule in rules {
                if !rule.enabled { continue; }
                let mut route_rule = crate::config::RouteRule::default();
                
                // Normalize policy: Tunnet uses uppercase DIRECT/REJECT, sing-box uses direct/block
                let policy_lower = rule.policy.to_lowercase();
                let policy_tag = if policy_lower == "direct" {
                    "direct".to_string()
                } else if policy_lower == "reject" {
                    "block".to_string()
                } else {
                     // Check mapped tags first, then used tags, fallback to proxy
                     id_to_tag.get(&rule.policy).cloned().unwrap_or_else(|| {
                        if used_tags_set.contains(&rule.policy) { rule.policy.clone() } else { "proxy".to_string() }
                     })
                };

                route_rule.outbound = Some(policy_tag);
                
                match rule.rule_type.as_str() {
                    "DOMAIN" => route_rule.domain = Some(vec![rule.value]),
                    "DOMAIN-SUFFIX" | "DOMAIN_SUFFIX" => route_rule.domain_suffix = Some(vec![rule.value]),
                    "DOMAIN-KEYWORD" | "DOMAIN_KEYWORD" => route_rule.domain_keyword = Some(vec![rule.value]),
                    "IP-CIDR" | "IP_CIDR" => route_rule.ip_cidr = Some(vec![rule.value]),
                    // Fix: rule.value (e.g. "geoip-cn") matches the remote rule-set tag, no need to prepend "geoip-"
                    "GEOIP" => route_rule.rule_set = Some(vec![rule.value.to_lowercase()]),
                    _ => continue,
                }
                // Fix: Push to end to preserve order (was insert(0) which reversed it)
                route.rules.push(route_rule);
            }
        }

        serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())
    }

    pub fn export_tunnet_backup(&self) -> Result<String, String> {
        let profiles = self.manager.load_profiles().map_err(|e| e.to_string())?;
        let groups = self.manager.load_groups().map_err(|e| e.to_string())?;
        let rules = self.manager.load_rules().map_err(|e| e.to_string())?;
        let settings = self.manager.load_settings().map_err(|e| e.to_string())?;

        let backup = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "profiles": profiles,
            "groups": groups,
            "rules": rules,
            "settings": settings,
        });

        serde_json::to_string_pretty(&backup).map_err(|e| e.to_string())
    }

    pub async fn import_tunnet_backup(&self, json: String) -> Result<(), String> {
        let v: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        
        if let Some(profiles) = v.get("profiles") {
            let p: Vec<crate::profile::Profile> = serde_json::from_value(profiles.clone()).map_err(|e| e.to_string())?;
            self.manager.save_profiles(&p).map_err(|e| e.to_string())?;
        }
        
        if let Some(groups) = v.get("groups") {
            let g: Vec<crate::profile::Group> = serde_json::from_value(groups.clone()).map_err(|e| e.to_string())?;
            self.manager.save_groups(&g).map_err(|e| e.to_string())?;
        }
        
        if let Some(rules) = v.get("rules") {
            let r: Vec<crate::profile::Rule> = serde_json::from_value(rules.clone()).map_err(|e| e.to_string())?;
            self.manager.save_rules(&r).map_err(|e| e.to_string())?;
        }
        
        if let Some(settings) = v.get("settings") {
            let s: crate::settings::AppSettings = serde_json::from_value(settings.clone()).map_err(|e| e.to_string())?;
            self.manager.save_settings(&s).map_err(|e| e.to_string())?;
        }

        // Trigger updates
        self.app.emit("profiles-update", ()).ok();
        self.app.emit("groups-updated", ()).ok();
        self.app.emit("rules-updated", ()).ok();
        self.app.emit("settings-update", self.manager.load_settings().unwrap_or_default()).ok();
        
        Ok(())
    }

    pub async fn get_connections(&self) -> Result<ConnectionsResponse, String> {
        let _lock = self.start_lock.lock().await; // Ensure we don't query while restarting
        if !self.is_proxy_running() {
            return Err("Proxy is not running".to_string());
        }

        let mut ports = Vec::new();
        // 1. Main Local Port
        if let Some(port) = *self.clash_api_port.lock().unwrap() {
            ports.push((port, "System Proxy"));
        }
        // 2. Helper Port
        if let Some(port) = *self.helper_api_port.lock().unwrap() {
            ports.push((port, "TUN"));
        }

        if ports.is_empty() {
             return Err("Clash API port not available".to_string());
        }

        let mut combined_connections = Vec::new();
        let mut total_upload = 0;
        let mut total_download = 0;

        for (port, label) in ports {
            let url = format!("http://127.0.0.1:{}/connections", port);
            match self.internal_client.get(&url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        if let Ok(mut data) = resp.json::<ConnectionsResponse>().await {
                            total_upload += data.upload_total;
                            total_download += data.download_total;
                            
                            // Mark them to identify source
                            for conn in &mut data.connections {
                                conn.source = Some(label.to_string());
                            }
                            combined_connections.append(&mut data.connections);
                        }
                    }
                }
                Err(e) => {
                    log::warn!("Failed to fetch connections from port {} ({}): {}", port, label, e);
                }
            }
        }

        let mut final_response = ConnectionsResponse {
            upload_total: total_upload,
            download_total: total_download,
            connections: combined_connections,
        };
        
        // Enhance chains with node names
        // 1. Build a map of ID -> Name from profiles and groups
        let mut id_map = std::collections::HashMap::new();
        if let Ok(profiles) = self.manager.load_profiles() {
            for profile in profiles {
                 for node in profile.nodes {
                     id_map.insert(node.id, node.name);
                 }
            }
        }
        if let Ok(groups) = self.manager.load_groups() {
            for group in groups {
                id_map.insert(group.id, group.name);
            }
        }

        // 2. Replace IDs in chains
        for conn in &mut final_response.connections {
            for chain_item in &mut conn.chains {
                if let Some(name) = id_map.get(chain_item) {
                     *chain_item = name.clone();
                }
            }
        }
        
        Ok(final_response)
    }

    pub async fn close_connection(&self, id: &str) -> Result<(), String> {
        let _lock = self.start_lock.lock().await;

        if !self.is_proxy_running() {
             return Err("Proxy is not running".to_string());
        }

        let mut ports = Vec::new();
        if let Some(port) = *self.clash_api_port.lock().unwrap() {
            ports.push(port);
        }
        if let Some(port) = *self.helper_api_port.lock().unwrap() {
            ports.push(port);
        }

        if ports.is_empty() {
            return Err("Clash API port not available".to_string());
        }

        let mut last_error = String::from("Connection not found");
        let mut closed = false;

        for port in ports {
            let url = format!("http://127.0.0.1:{}/connections/{}", port, id);
            match self.internal_client.delete(&url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() || resp.status() == reqwest::StatusCode::NO_CONTENT {
                        closed = true;
                        // Don't break immediately? IDs might collide in theory but unlikely.
                        // Actually if we closed it, we're good.
                        break;
                    } else if resp.status() == reqwest::StatusCode::NOT_FOUND {
                        // Not here, try next
                        continue;
                    } else {
                        last_error = format!("API Error {}: {}", port, resp.status());
                    }
                }
                Err(e) => {
                    last_error = format!("Request failed {}: {}", port, e);
                }
            }
        }

        if closed {
            Ok(())
        } else {
            Err(last_error)
        }
    }

    pub async fn close_all_connections(&self) -> Result<(), String> {
        let _lock = self.start_lock.lock().await;

        if !self.is_proxy_running() {
             return Err("Proxy is not running".to_string());
        }

        let mut ports = Vec::new();
        if let Some(port) = *self.clash_api_port.lock().unwrap() {
            ports.push(port);
        }
        if let Some(port) = *self.helper_api_port.lock().unwrap() {
            ports.push(port);
        }

        if ports.is_empty() {
             return Err("Clash API port not available".to_string());
        }

        let mut combined_error = String::new();

        for port in ports {
            let url = format!("http://127.0.0.1:{}/connections", port);
            match self.internal_client.delete(&url).send().await {
                Ok(resp) => {
                    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NO_CONTENT {
                         combined_error.push_str(&format!("Port {}: API Error {}; ", port, resp.status()));
                    }
                }
                Err(e) => {
                    combined_error.push_str(&format!("Port {}: {}; ", port, e));
                }
            }
        }
        
        if combined_error.is_empty() {
            Ok(())
        } else {
            Err(combined_error)
        }
    }

    fn ensure_clash_port(&self) -> Option<u16> {
        let mut port_lock = self.clash_api_port.lock().unwrap();
        if let Some(port) = *port_lock {
            return Some(port);
        }

        // Try to recover from config.json if the proxy is actually running
        if !self.is_proxy_running() {
            debug!("ensure_clash_port: proxy not running, cannot recover port");
            return None;
        }

        let mut config_file_path = self
            .app
            .path()
            .app_local_data_dir()
            .unwrap()
            .join("config.json");

        if *self.tun_mode.lock().unwrap() {
            // In TUN mode, prefer the helper config which has the traffic-monitoring API port
            let helper_path = self
                .app
                .path()
                .app_local_data_dir()
                .unwrap()
                .join("helper_config.json");
            if helper_path.exists() {
                config_file_path = helper_path;
                debug!("ensure_clash_port: checking helper_config.json for API port");
            }
        }

        if let Ok(content) = std::fs::read_to_string(&config_file_path) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(controller) = json
                    .get("experimental")
                    .and_then(|e| e.get("clash_api"))
                    .and_then(|c| c.get("external_controller"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(port_str) = controller.split(':').last() {
                        if let Ok(port) = port_str.parse::<u16>() {
                            debug!("ensure_clash_port: recovered port {} from config", port);
                            *port_lock = Some(port);
                            return Some(port);
                        }
                    }
                } else {
                    debug!("ensure_clash_port: 'experimental.clash_api.external_controller' not found in config.json");
                }
            } else {
                debug!("ensure_clash_port: failed to parse config.json as JSON");
            }
        } else {
            debug!(
                "ensure_clash_port: failed to read config.json at {:?}",
                config_file_path
            );
        }
        None
    }

    async fn wait_for_port(&self, port: u16, timeout_ms: u64) -> bool {
        let addr = format!("127.0.0.1:{}", port);
        debug!(
            "wait_for_port: waiting for {} to be ready (timeout {}ms)",
            addr, timeout_ms
        );
        let start = std::time::Instant::now();
        while start.elapsed().as_millis() < timeout_ms as u128 {
            match tokio::net::TcpStream::connect(&addr).await {
                Ok(_) => {
                    debug!(
                        "wait_for_port: {} is ready after {}ms",
                        addr,
                        start.elapsed().as_millis()
                    );
                    return true;
                }
                Err(_) => {
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                }
            }
        }
        debug!(
            "wait_for_port: timeout waiting for {} after {}ms",
            addr, timeout_ms
        );
        false
    }

    /// Ensure the Windows Helper Service is running.
    /// Checks if the TunnetHelper service exists and is running, starts it if necessary.
    #[cfg(target_os = "windows")]
    fn ensure_windows_helper(&self) -> Result<(), String> {
        info!("Checking Windows Helper Service status...");
        
        // 1. Check if service exists and get its status
        let output = std::process::Command::new("sc.exe")
            .args(["query", "TunnetHelper"])
            .output()
            .map_err(|e| format!("Failed to query service: {}", e))?;
        
        let output_str = String::from_utf8_lossy(&output.stdout);
        
        // 2. If service doesn't exist, return error (user needs to install it)
        if !output.status.success() || !output_str.contains("TunnetHelper") {
            return Err("TunnetHelper service is not installed. Please reinstall the application.".to_string());
        }
        
        // 3. Check if service is running
        if output_str.contains("RUNNING") {
            info!("TunnetHelper service is already running");
            
            // Verify Named Pipe is accessible
            let client = crate::helper_client::HelperClient::new();
            match client.check_status() {
                Ok(_) => {
                    info!("Service is responsive");
                    
                    // Version Check
                    if let Ok(v) = client.get_version() {
                         let expected = env!("CARGO_PKG_VERSION");
                         if v != expected {
                             info!("Helper version mismatch: running={}, expected={}. Triggering update...", v, expected);
                             // Call installer to update (it handles stop/service-update)
                             let installer = crate::installer::HelperInstaller::new(self.app.clone());
                             if let Err(e) = installer.install() {
                                 error!("Failed to update helper service: {}", e);
                                 // Return error or warn? 
                                 // Ideally fail the start so logic works
                                 return Err(format!("Failed to update helper service: {}", e));
                             }
                             info!("Helper service updated successfully.");
                             return Ok(());
                         }
                    }

                    return Ok(());
                }
                Err(e) => {
                    warn!("Service is running but not responsive: {}. Will try to restart.", e);
                    // Fall through to restart logic
                }
            }
        }
        
        // 4. Service exists but not running, or not responsive - start it
        info!("Starting TunnetHelper service...");
        let output = std::process::Command::new("sc.exe")
            .args(["start", "TunnetHelper"])
            .output()
            .map_err(|e| format!("Failed to start service: {}", e))?;
        
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Check if already started
            if stderr.contains("already been started") {
                info!("Service was already started");
            } else {
                return Err(format!("Failed to start service: {}", stderr));
            }
        }
        
        info!("Waiting for service to be ready...");
        
        // 5. Wait for service to be ready and responsive
        let client = crate::helper_client::HelperClient::new();
        for i in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            match client.check_status() {
                Ok(_) => {
                    info!("TunnetHelper service is ready after {}ms", (i + 1) * 500);
                    return Ok(());
                }
                Err(_) => continue,
            }
        }
        
        Err("Service started but not responding within timeout (10s)".to_string())
    }
    
    /// Find the helper executable and DLL directory paths
    /// CRITICAL: Helper and DLLs MUST be in the same directory for Windows DLL loading to work
    /// NOTE: This function is kept for potential future use (e.g., development mode)
    #[cfg(target_os = "windows")]
    #[allow(dead_code)]
    fn find_helper_and_dll_paths(&self) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
        // Use Tauri's resource_dir which points to:
        // - Dev mode: target/debug
        // - Release/bundled mode: app_dir
        // We need to add "resources/bin" to get to the helper location
        let resource_dir = self.app.path().resource_dir()
            .map_err(|e| format!("Failed to get resource_dir: {}", e))?;
        
        let bin_dir = resource_dir.join("resources").join("bin");
        let helper = bin_dir.join("tunnet-helper.exe");
        let dll = bin_dir.join("libbox.dll");
        
        info!("Resource dir: {:?}", resource_dir);
        info!("Looking for helper: {:?} (exists: {})", helper, helper.exists());
        info!("Looking for DLL: {:?} (exists: {})", dll, dll.exists());
        
        if !helper.exists() {
            return Err(format!("tunnet-helper.exe not found at {:?}", helper));
        }
        if !dll.exists() {
            return Err(format!("libbox.dll not found at {:?}", dll));
        }
        
        Ok((helper, bin_dir))
    }

    fn write_config(
        &self,
        node_opt: Option<&crate::profile::Node>,
        mode: crate::config::ConfigMode,
        _routing_mode: &str,
        settings: &crate::settings::AppSettings,
        clash_api_port: Option<u16>,
    ) -> Result<bool, String> {
        let tun_mode = mode == crate::config::ConfigMode::TunOnly
            || mode == crate::config::ConfigMode::Combined;
        let app_local_data = self.app.path().app_local_data_dir().unwrap();
        let mut cfg = crate::config::SingBoxConfig::new(clash_api_port, mode, &settings.dns_servers, &settings.dns_strategy, "proxy");


        // Synchronize log level with app settings
        if let Some(log) = &mut cfg.log {
            let level = settings.log_level.to_lowercase();
            info!("Configuring SingBox log level: {}", level);
            log.level = Some(level);
        }

        // Synchronize DNS strategy with app settings
        if let Some(dns) = &mut cfg.dns {
            let strategy = match settings.dns_strategy.as_str() {
                "ipv4" => "prefer_ipv4".to_string(),
                "ipv6" => "prefer_ipv6".to_string(),
                "only4" => "ipv4_only".to_string(),
                "only6" => "ipv6_only".to_string(),
                s => s.to_string(),
            };
            dns.strategy = Some(strategy);

            // Enable Split DNS for CN domains in Rule mode to improve domestic access speed
            if _routing_mode != "global" && _routing_mode != "direct" {
                dns.rules.insert(
                    0,
                    crate::config::DnsRule {
                        rule_set: Some(vec!["geosite-cn".to_string()]),
                        server: Some("local".to_string()),
                        inbound: None,
                        outbound: None,
                        domain: None,
                        domain_suffix: None,
                        domain_keyword: None,
                        ip_cidr: None,
                    },
                );
            }
        }

        let mut tun_ipv6_enabled = false;
        if tun_mode {
            let host_has_ipv6 = has_physical_global_ipv6();
            tun_ipv6_enabled = should_enable_tun_ipv6(&settings.dns_strategy, host_has_ipv6);
            info!(
                "TUN IPv6 enabled: {} (dns_strategy={}, host_has_global_ipv6={})",
                tun_ipv6_enabled, settings.dns_strategy, host_has_ipv6
            );
            // Force a safe MTU for maximum compatibility, especially with DoH/CDN nodes
            let mut mtu = settings.tun_mtu;
            if mtu > 1500 || mtu == 0 {
                mtu = 1500;
            }
            cfg = cfg.with_tun_inbound(mtu, settings.tun_stack.clone(), tun_ipv6_enabled, settings.strict_route);
        }

        let listen = if settings.allow_lan {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };

        if mode != crate::config::ConfigMode::TunOnly {
            cfg = cfg.with_mixed_inbound(settings.mixed_port, "mixed-in", false);
            if let Some(inbound) = cfg.inbounds.last_mut() {
                inbound.listen = Some(listen.to_string());
                inbound.reuse_addr = Some(true);
            }
        }

        // 1. Add required system outbounds and database paths
        cfg = cfg.with_direct().with_block();

        if let Some(route) = &mut cfg.route {
            let app_local_data = self.app.path().app_local_data_dir().unwrap();
            let resource_dir = self.app.path().resource_dir().unwrap().join("resources");

            // Check order: 1. app_local_data (manual updates), 2. resources (bundled)
            let geoip_path = if app_local_data.join("geoip-cn.srs").exists() {
                Some(app_local_data.join("geoip-cn.srs"))
            } else if resource_dir.join("geoip-cn.srs").exists() {
                Some(resource_dir.join("geoip-cn.srs"))
            } else {
                None
            };

            let geosite_path = if app_local_data.join("geosite-cn.srs").exists() {
                Some(app_local_data.join("geosite-cn.srs"))
            } else if resource_dir.join("geosite-cn.srs").exists() {
                Some(resource_dir.join("geosite-cn.srs"))
            } else {
                None
            };
            let geosite_ads_path = if app_local_data.join("geosite-category-ads-all.srs").exists() {
                Some(app_local_data.join("geosite-category-ads-all.srs"))
            } else if resource_dir.join("geosite-category-ads-all.srs").exists() {
                Some(resource_dir.join("geosite-category-ads-all.srs"))
            } else {
                None
            };

            route.rule_set = Some(vec![
                if let Some(path) = geoip_path {
                    crate::config::RuleSet {
                        rule_set_type: "local".to_string(),
                        tag: "geoip-cn".to_string(),
                        format: "binary".to_string(),
                        path: Some(path.to_string_lossy().to_string()),
                        url: None,
                        download_detour: None,
                        update_interval: None,
                    }
                } else {
                    crate::config::RuleSet {
                        rule_set_type: "remote".to_string(),
                        tag: "geoip-cn".to_string(),
                        format: "binary".to_string(),
                        path: None,
                        url: Some("https://raw.githubusercontent.com/SagerNet/sing-geoip/rule-set/geoip-cn.srs".to_string()),
                        download_detour: Some("direct".to_string()),
                        update_interval: Some("1d".to_string()),
                    }
                },
                if let Some(path) = geosite_path {
                    crate::config::RuleSet {
                        rule_set_type: "local".to_string(),
                        tag: "geosite-cn".to_string(),
                        format: "binary".to_string(),
                        path: Some(path.to_string_lossy().to_string()),
                        url: None,
                        download_detour: None,
                        update_interval: None,
                    }
                } else {
                    crate::config::RuleSet {
                        rule_set_type: "remote".to_string(),
                        tag: "geosite-cn".to_string(),
                        format: "binary".to_string(),
                        path: None,
                        url: Some("https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-cn.srs".to_string()),
                        download_detour: Some("direct".to_string()),
                        update_interval: Some("1d".to_string()),
                    }
                },
                if let Some(path) = geosite_ads_path {
                    crate::config::RuleSet {
                        rule_set_type: "local".to_string(),
                        tag: "geosite-ads".to_string(),
                        format: "binary".to_string(),
                        path: Some(path.to_string_lossy().to_string()),
                        url: None,
                        download_detour: None,
                        update_interval: None,
                    }
                } else {
                    crate::config::RuleSet {
                        rule_set_type: "remote".to_string(),
                        tag: "geosite-ads".to_string(),
                        format: "binary".to_string(),
                        path: None,
                        url: Some("https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-category-ads-all.srs".to_string()),
                        download_detour: Some("direct".to_string()),
                        update_interval: Some("1d".to_string()),
                    }
                },
            ]);
        }

        // 2. Load Resources (Profiles/Groups)
        let profiles = self.manager.load_profiles().unwrap_or_default();
        let groups = self.get_groups().unwrap_or_default(); // Uses the new dynamic get_groups

        // Track valid outbound tags to prevent "dependency not found" errors
        let mut valid_tags = HashSet::new();
        valid_tags.insert("direct".to_string());
        valid_tags.insert("block".to_string());

        // 3. Add ALL Nodes as Outbounds
        // We iterate all profiles and their nodes
        for profile in &profiles {
            for node in &profile.nodes {
                let tag = node.id.clone(); // Use UUID as tag
                let is_supported = match node.protocol.as_str() {
                    "vmess" | "vless" | "shadowsocks" | "ss" | "trojan" | "hysteria2" | "hy2"
                    | "tuic" => true,
                    _ => false,
                };

                if is_supported {
                    let outbound = self.node_to_outbound(node);
                    cfg.outbounds.push(outbound);
                    valid_tags.insert(tag);
                }
            }
        }

        // 4. Add Group Outbounds
        for group in &groups {
            let mut member_tags = Vec::new();

            match &group.source {
                crate::profile::GroupSource::Static { node_ids } => {
                    // Filter valid nodes
                    for pid in node_ids {
                        if valid_tags.contains(pid) {
                            member_tags.push(pid.clone());
                        } else {
                            debug!(
                                "Skipping invalid node dependency '{}' in group '{}'",
                                pid, group.id
                            );
                        }
                    }
                }
                crate::profile::GroupSource::Filter { criteria } => {
                    // Logic: Iterate all nodes, check match
                    for profile in &profiles {
                        for node in &profile.nodes {
                            let mut matched = true;
                            // 1. Keyword match
                            if let Some(keywords) = &criteria.keywords {
                                let name_lower = node.name.to_lowercase();
                                let any_match = keywords
                                    .iter()
                                    .any(|k| name_lower.contains(&k.to_lowercase()));
                                if !any_match {
                                    matched = false;
                                }
                            }
                            // Future: Sub ID match, etc.

                            if matched {
                                member_tags.push(node.id.clone());
                            }
                        }
                    }
                }
            }

            // If group is empty, we must handle it. Singbox fails with empty selector?
            // Let's add 'block' if empty to prevent crash
            // Prevent crash on empty groups: if no members, fallback to direct
            if member_tags.is_empty() {
                member_tags.push("direct".to_string());
            }

            match group.group_type {
                crate::profile::GroupType::Selector => {
                    // move selected to front
                    let mut tags = member_tags.clone();
                    if let Some(selected) = &group.selected {
                        if let Some(pos) = tags.iter().position(|x| x == selected) {
                            let val = tags.remove(pos);
                            tags.insert(0, val);
                        }
                    }
                    cfg = cfg.with_selector_outbound(&group.id, tags);
                }
                crate::profile::GroupType::UrlTest {
                    interval,
                    tolerance,
                } => {
                    // Default url/interval for now, can be added to Group struct later
                    cfg = cfg.with_urltest_outbound(
                        &group.id,
                        member_tags,
                        None,
                        Some(format!("{}s", interval)),
                        Some(tolerance as u16),
                    );
                }
            }
            valid_tags.insert(group.id.clone());
        }

        // 5. Add MAIN 'proxy' outbound
        // This is what the dashboard "Select Server" controls.
        // For backward compatibility and immediate effect, 'proxy' tag should point to the selected node.
        // We create a Selector `proxy` that contains [selected_node_id].
        // This acts as an alias.

        let mut proxy_target = "direct".to_string(); // Fallback
        if let Some(node) = &node_opt {
            // Verify this node ID exists in our generated outbounds (it should)
            // But 'node_opt' might be a standalone object if not from profile?
            // Usually it's from the list.
            proxy_target = node.id.clone();

            // Check if we already added a vmess/etc outbound for this ID.
            if !valid_tags.contains(&proxy_target) {
                info!("Manual node addition safety net for: {}", node.name);
                // It might be a temp node? Add it manually (legacy behavior fallback)
                let is_supported = match node.protocol.as_str() {
                    "vmess" | "vless" | "shadowsocks" | "ss" | "trojan" | "hysteria2" | "hy2"
                    | "tuic" => true,
                    _ => false,
                };

                if is_supported {
                    // Use the helper to add node with the custom tag pointing to actual node
                    // But here tag is 'proxy_target' which is node.id
                    let mut outbound = self.node_to_outbound(node);
                    outbound.tag = proxy_target.clone();
                    cfg.outbounds.push(outbound);
                    valid_tags.insert(proxy_target.clone());
                } else {
                    proxy_target = "direct".to_string();
                }
            }
        }

        // Define 'proxy' as a Selector wrapping the target, or just direct alias?
        // Singbox doesn't have "Alias".
        // We use a Selector with 1 item.
        // This allows 'proxy' to be used in rules.
        cfg = cfg.with_selector_outbound("proxy", vec![proxy_target]);
        valid_tags.insert("proxy".to_string());

        // Apply Rules and Routing Mode
        let mut final_rules = Vec::new();

        // 1. DNS Hijack (ABSOLUTE PRIORITY)
        if settings.dns_hijack {
            if let Some(route) = &cfg.route {
                if let Some(dns_rule) = route
                    .rules
                    .iter()
                    .find(|r| r.action == Some("hijack-dns".to_string()))
                {
                    final_rules.push(dns_rule.clone());
                }
            }
        }

        // 2. Sniffing Rule (MUST follow Hijack so port 53 is caught first)
        if tun_mode {
            final_rules.push(
                crate::config::RouteRule {
                    inbound: Some(vec!["tun-in".to_string()]),
                    action: Some("sniff".to_string()),
                    ..Default::default()
                },
            );

            // Prevent packets targeting the TUN interface itself (e.g., fd00::1 / 172.19.0.1)
            // from matching ip_is_private -> direct and forming a routing loop.
            let mut tun_self_cidrs = vec![crate::config::TUN_IPV4_CIDR.to_string()];
            if tun_ipv6_enabled {
                tun_self_cidrs.push(crate::config::TUN_IPV6_CIDR.to_string());
            }
            final_rules.push(crate::config::RouteRule {
                ip_cidr: Some(tun_self_cidrs),
                action: Some("reject".to_string()),
                ..Default::default()
            });
        }

        // (Removed early IPv6 reject rule to allow user rules and global proxy to take precedence)

        let mut default_policy = "proxy".to_string(); // Default fallback

        match _routing_mode {
            "global" => {
                default_policy = "proxy".to_string();
                // In Global mode, also make DNS go through proxy for safety
                if let Some(dns) = &mut cfg.dns {
                    for server in &mut dns.servers {
                        if server.tag == "google" || server.tag.starts_with("dns-remote-") {
                            server.detour = Some("proxy".to_string());
                        }
                    }
                }
            }
            "direct" => {
                default_policy = "direct".to_string();
                // In Direct mode, also make DNS direct
                if let Some(dns) = &mut cfg.dns {
                    for server in &mut dns.servers {
                        if server.tag == "google" || server.tag.starts_with("dns-remote-") {
                            server.detour = Some("direct".to_string());
                        }
                    }
                }
            }
            _ => {
                // "rule" mode
                if let Ok(user_rules) = self.manager.load_rules() {
                    info!(
                        "Loaded {} user rules for config generation",
                        user_rules.len()
                    );
                    for rule in user_rules {
                        if !rule.enabled {
                            continue;
                        }

                        if rule.rule_type == "FINAL" {
                            let mut policy = match rule.policy.as_str() {
                                "PROXY" => "proxy".to_string(),
                                "DIRECT" => "direct".to_string(),
                                "REJECT" => "reject".to_string(),
                                _ => rule.policy.clone(), // Likely a Group ID
                            };
                            // Validation
                            if policy != "reject" && !valid_tags.contains(&policy) {
                                warn!("Invalid FINAL policy '{}', falling back to 'proxy'", policy);
                                policy = "proxy".to_string();
                            }
                            default_policy = policy;
                            continue;
                        }

                        let (mut outbound_tag, action) = match rule.policy.as_str() {
                            "PROXY" => (Some("proxy".to_string()), None),
                            "DIRECT" => (Some("direct".to_string()), None),
                            "REJECT" => (None, Some("reject".to_string())),
                            _ => (Some(rule.policy.clone()), None), // Assume it's a Group ID or Valid Tag
                        };

                        // Validation
                        if let Some(ref tag) = outbound_tag {
                            if !valid_tags.contains(tag) {
                                warn!(
                                    "Invalid policy '{}' in rule '{}', falling back to 'proxy'",
                                    tag, rule.id
                                );
                                outbound_tag = Some("proxy".to_string());
                            }
                        }

                        let mut route_rule = crate::config::RouteRule {
                            outbound: outbound_tag,
                            action,
                            ..Default::default()
                        };

                        match rule.rule_type.as_str() {
                            "DOMAIN" => {
                                if rule.value.starts_with("geosite:") {
                                    let val = rule.value.replace("geosite:", "");
                                    route_rule.rule_set = Some(vec![val]);
                                } else {
                                    route_rule.domain = Some(vec![rule.value.clone()]);
                                }
                            }
                            "DOMAIN_SUFFIX" => {
                                route_rule.domain_suffix = Some(vec![rule.value.clone()]);
                            }
                            "DOMAIN_KEYWORD" => {
                                route_rule.domain_keyword = Some(vec![rule.value.clone()]);
                            }
                            "IP_CIDR" => {
                                route_rule.ip_cidr = Some(vec![rule.value.clone()]);
                            }
                            "GEOIP" => {
                                let val = rule.value.replace("geoip:", "");
                                route_rule.rule_set = Some(vec![val]);
                            }
                            "IP_IS_PRIVATE" => {
                                route_rule.ip_is_private = Some(true);
                            }
                            _ => {}
                        }

                        final_rules.push(route_rule);
                    }
                }
            }
        }
        // IPv6 Fallback: Only reject IPv6 traffic if the user explicitly chose "Only IPv4".
        // For "Prefer IPv4", we allow it to fall through to the proxy/direct fallback,
        // which now has 'domain_strategy: prefer_ipv4' to handle it gracefully.
        if settings.dns_strategy == "only4" {
            final_rules.push(crate::config::RouteRule {
                ip_cidr: Some(vec!["::/0".to_string()]),
                action: Some("reject".to_string()),
                ..Default::default()
            });
        }

        // 3. Add the ultimate fallback rule
        // Validate ultimate default_policy too (just in case no rule set it or it was invalid)
        if default_policy != "reject" && !valid_tags.contains(&default_policy) {
            default_policy = "proxy".to_string();
        }

        let (fallback_outbound, fallback_action) = if default_policy == "reject" {
            (None, Some("reject".to_string()))
        } else {
            (Some(default_policy.to_string()), None)
        };

        final_rules.push(crate::config::RouteRule {
            outbound: fallback_outbound,
            action: fallback_action,
            ..Default::default()
        });

        if let Some(route) = &mut cfg.route {
            route.rules = final_rules;
            let rule_count = route.rules.len();
            info!(
                "Config generated: rules={}, mode={}, default_policy={}",
                rule_count, _routing_mode, default_policy
            );
            // Log DNS detour if exists
            if let Some(dns) = &cfg.dns {
                if let Some(google_server) = dns.servers.iter().find(|s| s.tag == "google") {
                    info!("DNS google detour: {:?}", google_server.detour);
                }
            }
        }
        // 6. Set Cache File to avoid writing to src-tauri in dev
        let cache_name = if mode == crate::config::ConfigMode::TunOnly {
            "cache_tun.db"
        } else {
            "cache.db"
        };
        let clash_api_config = if let Some(port) = clash_api_port {
            Some(crate::config::ClashApiConfig {
                external_controller: format!("127.0.0.1:{}", port),
                external_ui: Some(app_local_data.join("ui").to_string_lossy().to_string()),
                secret: None,
            })
        } else {
            cfg.experimental.and_then(|e| e.clash_api) // Preserve clash_api if already set and no new port provided
        };

        cfg.experimental = Some(crate::config::ExperimentalConfig {
            cache_file: Some(crate::config::CacheFileConfig {
                enabled: true,
                path: app_local_data
                    .join(cache_name)
                    .to_string_lossy()
                    .to_string(),
            }),
            clash_api: clash_api_config,
        });

        // 5.5 Set Domain Strategy for all proxy outbounds
        let domain_strategy = match settings.dns_strategy.as_str() {
            "ipv4" | "only4" => Some("prefer_ipv4".to_string()),
            "ipv6" | "only6" => Some("prefer_ipv6".to_string()),
            _ => None,
        };

        if let Some(strategy) = domain_strategy {
            for outbound in &mut cfg.outbounds {
                // Apply ONLY to protocol outbounds. 
                // selector, urltest, direct, block, dns do not support domain_strategy at the outbound level.
                if matches!(
                    outbound.outbound_type.as_str(),
                    "vmess" | "vless" | "shadowsocks" | "ss" | "trojan" | "hysteria2" | "tuic"
                ) {
                    outbound.domain_strategy = Some(strategy.clone());
                }
            }
        }

        // --- Final Stage: Robust Proxy Bypass (Routing Loop Prevention) ---
        // Scan ALL outbounds to find their server IPs and ensure they are direct-routed.
        // This is done last to catch all nodes across all profiles/groups/selectors.
        let mut all_bypass_ips = Vec::new();
        for outbound in &cfg.outbounds {
            if let Some(server) = &outbound.server {
                // Heuristic: if it's an IP address, we must bypass it.
                // If it's a domain, sing-box's auto_detect_interface handles it better than a raw route.
                if server.parse::<std::net::IpAddr>().is_ok() {
                    all_bypass_ips.push(server.clone());
                }
            }
        }

        if !all_bypass_ips.is_empty() {
            if let Some(route) = &mut cfg.route {
                info!("Injecting {} proxy server IP bypass rules", all_bypass_ips.len());
                route.rules.insert(0, crate::config::RouteRule {
                    ip_cidr: Some(all_bypass_ips),
                    outbound: Some("direct".to_string()),
                    ..Default::default()
                });
            }
        }
        // ------------------------------------------------------------------

        let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        let config_path = app_local_data.join("config.json");
        std::fs::write(&config_path, json).map_err(|e| e.to_string())?;
        Ok(tun_ipv6_enabled)
    }

    pub async fn refresh_geodata(&self) -> Result<(), String> {
        info!("Refreshing GeoData...");
        let app_local_data = self.app.path().app_local_data_dir().unwrap();

        // Ensure directory exists
        if !app_local_data.exists() {
            std::fs::create_dir_all(&app_local_data).map_err(|e| e.to_string())?;
        }

        let user_agent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

        // Strategy: 
        // 1. Try with proxy if proxy is running
        // 2. If it fails (or if proxy not running), try direct
        // This handles cases where the proxy is in a zombie state or doesn't have internet access
        
        let mut clients = Vec::new();
        
        // Add proxy client if running
        if self.is_proxy_running() {
            let settings = self.get_app_settings().unwrap_or_default();
            let port = settings.mixed_port;
            if let Ok(proxy) = reqwest::Proxy::all(format!("http://127.0.0.1:{}", port)) {
                if let Ok(client) = reqwest::Client::builder()
                    .user_agent(user_agent)
                    .timeout(std::time::Duration::from_secs(30))
                    .proxy(proxy)
                    .build() {
                    clients.push(("Proxy", client));
                }
            }
        }
        
        // Always include a direct client as fallback
        if let Ok(client) = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(std::time::Duration::from_secs(30))
            .build() {
            clients.push(("Direct", client));
        }

        let files = [
            ("geoip-cn.srs", "https://raw.githubusercontent.com/SagerNet/sing-geoip/rule-set/geoip-cn.srs", "https://testingcf.jsdelivr.net/gh/SagerNet/sing-geoip@rule-set/geoip-cn.srs"),
            ("geosite-cn.srs", "https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-cn.srs", "https://testingcf.jsdelivr.net/gh/SagerNet/sing-geosite@rule-set/geosite-cn.srs"),
            ("geosite-category-ads-all.srs", "https://raw.githubusercontent.com/SagerNet/sing-geosite/rule-set/geosite-category-ads-all.srs", "https://testingcf.jsdelivr.net/gh/SagerNet/sing-geosite@rule-set/geosite-category-ads-all.srs"),
        ];

        for (filename, url, fallback_url) in files {
            let mut success = false;
            let mut last_error = String::new();

            // Try each available client (Proxy then Direct)
            for (client_name, client) in &clients {
                // Try primary URL then fallback URL with this client
                for target_url in &[url, fallback_url] {
                    info!("Trying to download {} via {} from {}", filename, client_name, target_url);
                    match client.get(*target_url).send().await {
                        Ok(res) if res.status().is_success() => {
                            if let Ok(bytes) = res.bytes().await {
                                let path = app_local_data.join(filename);
                                if std::fs::write(&path, bytes).is_ok() {
                                    info!("Successfully updated {} via {}", filename, client_name);
                                    success = true;
                                    break;
                                }
                            }
                        }
                        Ok(res) => {
                            last_error = format!("HTTP {}", res.status());
                            warn!("{} failed for {} via {}: {}", target_url, filename, client_name, last_error);
                        }
                        Err(e) => {
                            last_error = e.to_string();
                            warn!("{} failed for {} via {}: {}", target_url, filename, client_name, last_error);
                        }
                    }
                }
                if success { break; }
            }

            if !success {
                return Err(format!("Failed to download {}: {}", filename, last_error));
            }
        }

        // Also clear sing-box cache to ensure it reloads properly
        for db in &["cache.db", "cache_tun.db"] {
            let path = app_local_data.join(db);
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            let tmp_path = std::env::temp_dir().join(db);
            if tmp_path.exists() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }

        // Restart proxy if it's running to apply changes
        if self.is_proxy_running() {
            let tun_mode = *self.tun_mode.lock().unwrap();
            let node = self.latest_node.lock().unwrap().clone();
            let routing = self.latest_routing_mode.lock().unwrap().clone();
            self.start_proxy(node, tun_mode, routing).await?;
        }

        Ok(())
    }

    fn stage_databases(&self) -> Result<(), String> {
        let app_local_data = self.app.path().app_local_data_dir().unwrap();
        // Stage databases to temp dir to ensure root/helper can read them (macOS TCC bypass)
        for db in &[
            "cache.db",
        ] {
            let src = app_local_data.join(db);
            let dst = std::env::temp_dir().join(db);
            if src.exists() {
                if let Err(e) = std::fs::copy(&src, &dst) {
                    warn!("Failed to stage {} to temp dir: {}", db, e);
                } else {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o644));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn is_proxy_running(&self) -> bool {
        // In Dual-Instance mode, "running" means either local OR helper is active.
        // We check local state first.
        if *self.local_proxy_running.lock().unwrap() {
            return true;
        }

        // Check helper (even if not in tun_mode, just in case of residue)
        let client = crate::helper_client::HelperClient::new();
        if let Ok(running) = client.check_status() {
            if running {
                return true;
            }
        }

        false
    }

    pub fn get_status(&self) -> ProxyStatus {
        let is_running = self.is_proxy_running();
        let current_tun = *self.tun_mode.lock().unwrap();

        let node = self.latest_node.lock().unwrap().clone();
        let mut target_id = None;
        let mut target_name = None;
        let mut target_type = None;

        if let Some(n) = &node {
            target_id = Some(n.id.clone());
            target_name = Some(n.name.clone());
            target_type = Some(if n.protocol == "group" {
                "group".to_string()
            } else {
                "node".to_string()
            });
        }

        ProxyStatus {
            is_running,
            node,
            target_id,
            target_name,
            target_type,
            tun_mode: current_tun,
            routing_mode: self.latest_routing_mode.lock().unwrap().clone(),
            clash_api_port: self.ensure_clash_port(),
            helper_api_port: *self.helper_api_port.lock().unwrap(),
            running_settings: self.running_settings.lock().unwrap().clone(),
            starting: self.is_starting.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// Helper to restart the proxy with the current in-memory state.
    /// Used by rule updates and other partial config changes.
    async fn restart_proxy_by_config(&self, tun_mode: bool) -> Result<(), String> {
        info!("Applying config changes via full restart...");
        let node = self.latest_node.lock().unwrap().clone();
        let routing_mode = self.latest_routing_mode.lock().unwrap().clone();

        // Re-entrant call to start_proxy will perform clean STOP -> START
        // Note: For Dual-Instance, we pass tun_mode from current settings
        return Box::pin(self.start_proxy(node, tun_mode, routing_mode)).await;
    }

    pub async fn stop_proxy(&self, broadcast: bool) {
        let _lock = self.start_lock.lock().await;
        self.stop_proxy_internal(broadcast, false).await;
    }

    /// Synchronous cleanup for application exit (Cmd+Q)
    /// Skips locks and async waits to ensure execution before process termination.
    pub fn emergency_cleanup(&self) {
        info!("Emergency cleanup triggered...");

        // 1. Stop local libbox core
        if *self.local_proxy_running.lock().unwrap() {
            info!("Stopping local libbox proxy core (emergency)...");
            unsafe {
                let err_ptr = libbox::LibboxStop();
                if !err_ptr.is_null() {
                    let err_msg = CStr::from_ptr(err_ptr).to_string_lossy().into_owned();
                    error!("Emergency LibboxStop failed: {}", err_msg);
                }
            }
            *self.local_proxy_running.lock().unwrap() = false;
        }

        self.log_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *self.local_log_fd.lock().unwrap() = None;

        // 2. Stop Helper managed process (if any)
        info!("Notifying helper to stop proxy...");
        crate::helper_client::HelperClient::new().stop_proxy().ok();

        // 3. Disable System Proxy
        // We call disable_system_proxy which uses synchronous Command
        self.disable_system_proxy();

        info!("Emergency cleanup finished.");
    }

    async fn stop_proxy_internal(&self, broadcast: bool, retain_system_proxy: bool) {
        *self.running_settings.lock().unwrap() = None;
        let mut cleanup_performed = false;

        if *self.local_proxy_running.lock().unwrap() {
            cleanup_performed = true;

            info!("Stopping local libbox proxy core...");
            unsafe {
                let err_ptr = libbox::LibboxStop();
                if !err_ptr.is_null() {
                    let err_msg = CStr::from_ptr(err_ptr).to_string_lossy().into_owned();
                    error!("LibboxStop failed: {}", err_msg);
                }
            }
            *self.local_proxy_running.lock().unwrap() = false;
        }

        // 2. Stop Helper Process (TUN)
        info!("Notifying helper to stop proxy...");
        let client = crate::helper_client::HelperClient::new();
        if let Ok(_) = client.stop_proxy() {
            cleanup_performed = true;
            info!("Helper proxy stop command sent.");
        }

        // 4. Robust Port Release Check (Loop up to 3 seconds)
        // Optimization: usage of kill_port_owner loop is a fallback.
        // If we already performed cleanup (killed child), we trust it died.
        // We only enter this fallback loop if we DIDN'T control the process (cleanup_performed = false).
        // This fixes the 5s timeout issue where kill_port_owner might be returning false positives (e.g. via helper).

        if self.manager.load_settings().is_ok() {
            // Deprecated: We rely on helper/child logic.
            // Port checks removed to avoid lsof dependency.
        }

        if cleanup_performed {
            // Minimal safety delay after cleanup
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        // 5. Cleanup system proxy
        if !retain_system_proxy {
            self.disable_system_proxy();
        }

        *self.clash_api_port.lock().unwrap() = None;
        self.log_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.traffic_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *self.local_log_fd.lock().unwrap() = None;
        if broadcast {
            let _ = self.app.emit("proxy-status-change", self.get_status());
        }

        let prev_tun = *self.tun_mode.lock().unwrap();
        if prev_tun {
            #[cfg(target_os = "macos")]
            {
                info!("TUN mode stopping: resetting DNS settings...");
                if let Ok(output) = std::process::Command::new("/usr/sbin/networksetup")
                    .arg("-listallnetworkservices")
                    .output()
                {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    for service in stdout.lines() {
                        if service.contains('*') || service.is_empty() {
                            continue;
                        }
                        let s = service.trim();
                        let _ = std::process::Command::new("/usr/sbin/networksetup")
                            .args(["-setdnsservers", s, "empty"])
                            .output();
                    }
                }
            }
        }
    }

    pub fn disable_system_proxy(&self) {
        #[cfg(target_os = "macos")]
        {
            info!("Disabling system proxy (local)...");
            // Optimization: Use cached services if available
            let mut services_to_disable = self.active_network_services.lock().unwrap().clone();

            // If cache is empty, we must fallback to scanning all (safety for first run / crash recovery)
            if services_to_disable.is_empty() {
                if let Ok(output) = std::process::Command::new("/usr/sbin/networksetup")
                    .arg("-listallnetworkservices")
                    .output()
                {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    for service in stdout.lines() {
                        if service.contains('*') || service.is_empty() {
                            continue;
                        }
                        services_to_disable.push(service.trim().to_string());
                    }
                }
            }

            for s in services_to_disable {
                debug!("Disabling proxy for service: {}", s);
                let _ = std::process::Command::new("/usr/sbin/networksetup")
                    .args(["-setwebproxystate", &s, "off"])
                    .output();
                let _ = std::process::Command::new("/usr/sbin/networksetup")
                    .args(["-setsecurewebproxystate", &s, "off"])
                    .output();
                let _ = std::process::Command::new("/usr/sbin/networksetup")
                    .args(["-setsocksfirewallproxystate", &s, "off"])
                    .output();
            }

            self.active_network_services.lock().unwrap().clear();
        }

        #[cfg(target_os = "windows")]
        {
            info!("Disabling system proxy on Windows...");
            let _ = std::process::Command::new("reg")
                .creation_flags(0x08000000)
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                    "/v",
                    "ProxyEnable",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "0",
                    "/f",
                ])
                .output();
        }

        #[cfg(target_os = "linux")]
        {
            info!("Disabling system proxy on Linux (GNOME)...");
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy", "mode", "none"])
                .output();
        }
        info!("disable_system_proxy finished");
    }

    fn enable_system_proxy(&self, port: u16) {
        #[cfg(target_os = "macos")]
        {
            info!("Enabling system proxy on port {} (local)...", port);
            self.active_network_services.lock().unwrap().clear();

            if let Ok(output) = std::process::Command::new("/usr/sbin/networksetup")
                .arg("-listallnetworkservices")
                .output()
            {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for service in stdout.lines() {
                    if service.contains('*') || service.is_empty() {
                        continue;
                    }
                    let s = service.trim();
                    debug!("Enabling proxy for service: {}", s);

                    let mut success = true;
                    // HTTP
                    if let Ok(o) = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setwebproxy", s, "127.0.0.1", &port.to_string()])
                        .output()
                    {
                        if !o.status.success() {
                            error!("Failed to set web proxy for {}: {:?}", s, o.stderr);
                            success = false;
                        }
                    }
                    let _ = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setwebproxystate", s, "on"])
                        .output();

                    // HTTPS
                    if let Ok(o) = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setsecurewebproxy", s, "127.0.0.1", &port.to_string()])
                        .output()
                    {
                        if !o.status.success() {
                            error!("Failed to set secure web proxy for {}: {:?}", s, o.stderr);
                            success = false;
                        }
                    }
                    let _ = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setsecurewebproxystate", s, "on"])
                        .output();

                    // SOCKS
                    if let Ok(o) = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setsocksfirewallproxy", s, "127.0.0.1", &port.to_string()])
                        .output()
                    {
                        if !o.status.success() {
                            error!("Failed to set SOCKS proxy for {}: {:?}", s, o.stderr);
                        }
                    }
                    let _ = std::process::Command::new("/usr/sbin/networksetup")
                        .args(["-setsocksfirewallproxystate", s, "on"])
                        .output();

                    if success {
                        info!("Successfully enabled system proxy for {}", s);
                        self.active_network_services
                            .lock()
                            .unwrap()
                            .push(s.to_string());
                    }
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            info!("Enabling system proxy on Windows port {}...", port);
            let proxy_server = format!("127.0.0.1:{}", port);
            let _ = std::process::Command::new("reg")
                .creation_flags(0x08000000)
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                    "/v",
                    "ProxyEnable",
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "1",
                    "/f",
                ])
                .output();
            let _ = std::process::Command::new("reg")
                .creation_flags(0x08000000)
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
                    "/v",
                    "ProxyServer",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &proxy_server,
                    "/f",
                ])
                .output();
        }

        #[cfg(target_os = "linux")]
        {
            info!("Enabling system proxy on Linux (GNOME) port {}...", port);
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy", "mode", "manual"])
                .output();
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy.http", "host", "127.0.0.1"])
                .output();
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy.http", "port", &port.to_string()])
                .output();
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy.https", "host", "127.0.0.1"])
                .output();
            let _ = std::process::Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy.https", "port", &port.to_string()])
                .output();
        }
        info!("enable_system_proxy finished");
    }

    pub fn warmup_network_cache(&self) {
        if !self.active_network_services.lock().unwrap().is_empty() {
            return; // Already populated
        }

        // Spawn background thread to avoid blocking startup
        let services_lock = self.active_network_services.clone();
        std::thread::spawn(move || {
            if let Ok(output) = std::process::Command::new("/usr/sbin/networksetup")
                .arg("-listallnetworkservices")
                .output()
            {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let mut lock = services_lock.lock().unwrap();
                // Check again in case populated while waiting
                if !lock.is_empty() {
                    return;
                }

                for service in stdout.lines() {
                    if service.contains('*') || service.is_empty() {
                        continue;
                    }
                    lock.push(service.trim().to_string());
                }
            }
        });
    }

    pub async fn import_subscription(
        &self,
        url: &str,
        name: Option<String>,
    ) -> Result<String, String> {
        let (new_profile, parsed_content) = self.manager.fetch_subscription(url, name).await?;

        if new_profile.nodes.is_empty() {
            return Err("No valid nodes found in this subscription".to_string());
        }

        let mut profiles = self.manager.load_profiles()?;
        let id_clone = new_profile.id.clone();

        // Remove existing profile with same URL or ID if logic requires,
        // but for now we just append. Maybe check for duplicate URL?
        // Let's allow duplicates for now to be safe, user can delete.
        profiles.push(new_profile);
        info!("Imported subscription. Total profiles: {}", profiles.len());
        self.manager.save_profiles(&profiles)?;

        // Import Groups to global groups.json if any
        if !parsed_content.groups.is_empty() {
            let mut global_groups = self.manager.load_groups()?;
            let mut imported_count = 0;

            for mut group in parsed_content.groups {
                // Check for name conflicts and auto-rename
                let original_name = group.name.clone();
                let mut counter = 1;
                while global_groups.iter().any(|g| g.name == group.name) {
                    group.name = format!("{} ({})", original_name, counter);
                    counter += 1;
                }

                global_groups.push(group);
                imported_count += 1;
            }

            self.manager.save_groups(&global_groups)?;
            info!("Imported {} groups to global groups", imported_count);
            
            // Notify frontend to refresh groups UI
            let _ = self.app.emit("groups-updated", ());
        }

        // Import Rules to global rules.json if any
        if !parsed_content.rules.is_empty() {
            let mut global_rules = self.manager.load_rules()?;
            let mut imported_count = 0;

            for rule in parsed_content.rules {
                // Rules don't have unique names, just append them
                // User can manage duplicates via UI if needed
                global_rules.push(rule);
                imported_count += 1;
            }

            self.manager.save_rules(&global_rules)?;
            info!("Imported {} rules to global rules", imported_count);
            
            // Notify frontend to refresh rules UI
            let _ = self.app.emit("rules-updated", ());
        }

        // Probes are now triggered by the frontend to ensure UI consistency and avoid race conditions


        Ok(id_clone)
    }

    pub fn get_profiles(&self) -> Result<Vec<crate::profile::Profile>, String> {
        self.manager.load_profiles()
    }

    pub async fn delete_profile(&self, profile_id: &str) -> Result<(), String> {
        let is_running = self.is_proxy_running();
        let mut profiles = self.manager.load_profiles()?;
        
        // Capture deleted node IDs for group cleanup
        let mut deleted_node_ids = std::collections::HashSet::new();
        if let Some(p) = profiles.iter().find(|p| p.id == profile_id) {
             for n in &p.nodes {
                 deleted_node_ids.insert(n.id.clone());
             }
        }

        // Block if active and proxy is running
        if is_running {
            if let Some(p) = profiles.iter().find(|p| p.id == profile_id) {
                let latest = self.latest_node.lock().unwrap();
                if let Some(n) = latest.as_ref() {
                    if p.nodes.iter().any(|node| node.id == n.id) {
                        return Err("delete_active_error".to_string());
                    }
                }
            }
        }

        // If not running, or not the active node, we can delete.
        // We still want to clear latest_node reference if it was part of this profile.
        let mut cleared = false;
        if let Some(p) = profiles.iter().find(|p| p.id == profile_id) {
            let mut latest = self.latest_node.lock().unwrap();
            if let Some(n) = latest.as_ref() {
                if p.nodes.iter().any(|node| node.id == n.id) {
                    *latest = None;
                    cleared = true;
                }
            }
        }

        profiles.retain(|p| p.id != profile_id);
        self.manager.save_profiles(&profiles)?;

        if cleared {
            let _ = self.app.emit("proxy-status-change", self.get_status());
        }

        // Auto-cleanup groups
        if !deleted_node_ids.is_empty() {
            let mut groups = self.manager.load_groups().unwrap_or_default();
            let mut groups_changed = false;
            let mut restart_needed = false;
            let mut groups_to_delete = Vec::new();

            // Collect all remaining node IDs for Filter evaluation
            let remaining_node_ids: std::collections::HashSet<String> = profiles
                .iter()
                .flat_map(|p| p.nodes.iter().map(|n| n.id.clone()))
                .collect();

            for group in groups.iter_mut() {
                // Only skip system-protected groups (not auto-generated ones)
                if group.id.starts_with("system:") {
                    continue;
                }
                
                let mut should_check_empty = false;
                
                match &mut group.source {
                    crate::profile::GroupSource::Static { node_ids } => {
                        let original_len = node_ids.len();
                        node_ids.retain(|nid| !deleted_node_ids.contains(nid));
                        
                        if node_ids.len() != original_len {
                            should_check_empty = node_ids.is_empty();
                            groups_changed = true;
                        }
                    }
                    crate::profile::GroupSource::Filter { criteria } => {
                        // For Filter groups, check if any remaining nodes match the criteria
                        let has_matching_nodes = if let Some(keywords) = &criteria.keywords {
                            profiles.iter().any(|p| {
                                p.nodes.iter().any(|n| {
                                    let node_name = n.name.to_lowercase();
                                    keywords.iter().any(|kw| node_name.contains(&kw.to_lowercase()))
                                })
                            })
                        } else {
                            // No criteria means match all, so has nodes if any remain
                            !remaining_node_ids.is_empty()
                        };
                        
                        if !has_matching_nodes {
                            should_check_empty = true;
                            groups_changed = true;
                        }
                    }
                }
                
                if should_check_empty {
                    groups_to_delete.push(group.id.clone());
                    
                    // Check if we need restart (if this group is in use)
                    if is_running && !restart_needed {
                        if let Ok(in_use) = self.is_group_in_use(&group.id) {
                            if in_use {
                                restart_needed = true;
                            }
                        }
                    }
                }
            }
            
            if groups_changed {
                 groups.retain(|g| !groups_to_delete.contains(&g.id));
                 self.manager.save_groups(&groups)?;
                 let _ = self.app.emit("groups-updated", ());
                 
                 if restart_needed {
                      let tun = *self.tun_mode.lock().unwrap();
                      self.restart_proxy_by_config(tun).await?;
                 }
            }
        }

        Ok(())
    }

    // Refetch/Update a profile
    // Edit profile metadata (rename, url, interval)
    pub fn edit_profile(
        &self,
        id: &str,
        name: &str,
        url: Option<String>,
        update_interval: Option<u64>,
        clear_interval: bool,
    ) -> Result<(), String> {
        let mut profiles = self.manager.load_profiles()?;
        if let Some(profile) = profiles.iter_mut().find(|p| p.id == id) {
            profile.name = name.to_string();
            // Only update URL if provided (allow clearing? No, usually empty string or None)
            // If the user wants to clear it, they pass empty string?
            // Let's assume Option<String> means "update if Some".
            // But how to clear? Maybe empty string.
            if let Some(u) = url {
                let u = u.trim();
                if u.is_empty() {
                    profile.url = None;
                } else {
                    profile.url = Some(u.to_string());
                }
            }
            
            if clear_interval {
                profile.update_interval = None;
            } else if update_interval.is_some() {
                profile.update_interval = update_interval;
            }

            self.manager.save_profiles(&profiles)?;
            Ok(())
        } else {
            Err(format!("Profile {} not found", id))
        }
    }

    pub async fn update_subscription_profile(&self, profile_id: &str) -> Result<Vec<String>, String> {
        let mut profiles = self.manager.load_profiles().unwrap_or_default();
        if let Some(pos) = profiles.iter().position(|p| p.id == profile_id) {
            if let Some(url) = &profiles[pos].url {
                // Keep name and user preference for update interval
                let name = profiles[pos].name.clone();
                let user_interval = profiles[pos].update_interval;

                let (updated_profile, _parsed_content) = self.manager.fetch_subscription(url, Some(name)).await?;

                if updated_profile.nodes.is_empty() {
                    return Err("No valid nodes found in this subscription".to_string());
                }

                // Preserve ID to keep selection valid if possible, but fetch generates new ID.
                // Let's reuse the old ID.
                let mut p = updated_profile;
                p.id = profiles[pos].id.clone();
                p.update_interval = user_interval; // Restore user preference
                // p.header_update_interval is already set by fetch_subscription

                let node_ids: Vec<String> = p.nodes.iter().map(|n| n.id.clone()).collect();
                
                profiles[pos] = p;
                self.manager.save_profiles(&profiles)?;
                
                return Ok(node_ids);
            }
        }
        Err("Profile not found or has no URL".to_string())
    }

    pub fn get_nodes(&self) -> Result<Vec<crate::profile::Node>, String> {
        let profiles = self.manager.load_profiles()?;
        let mut all_nodes = vec![];
        for p in profiles {
            all_nodes.extend(p.nodes);
        }
        Ok(all_nodes)
    }

    pub async fn save_rules(&self, rules: Vec<crate::profile::Rule>) -> Result<(), String> {
        self.manager.save_rules(&rules)?;
        Ok(())
    }

    pub async fn add_rule(&self, rule: crate::profile::Rule) -> Result<(), String> {
        let mut rules = self.manager.load_rules()?;
        rules.push(rule);
        self.manager.save_rules(&rules)?;
        Ok(())
    }

    pub async fn update_rule(&self, rule: crate::profile::Rule) -> Result<(), String> {
        let mut rules = self.manager.load_rules()?;
        if let Some(pos) = rules.iter().position(|r| r.id == rule.id) {
            rules[pos] = rule;
            self.manager.save_rules(&rules)?;
            Ok(())
        } else {
            Err("Rule not found".to_string())
        }
    }

    pub async fn delete_rule(&self, id: &str) -> Result<(), String> {
        let mut rules = self.manager.load_rules()?;
        rules.retain(|r| r.id != id);
        self.manager.save_rules(&rules)?;
        Ok(())
    }

    pub fn get_rules(&self) -> Result<Vec<crate::profile::Rule>, String> {
        self.manager.load_rules()
    }

    // Group Management
    pub fn get_groups(&self) -> Result<Vec<crate::profile::Group>, String> {
        let saved_groups = self.manager.load_groups().unwrap_or_default();

        // Helper to find saved state
        let get_saved = |id: &str| -> Option<&crate::profile::Group> {
            saved_groups.iter().find(|g| g.id == id)
        };

        // Filter out system/implicit groups from saved list to avoid duplicates/staleness.
        // We will regenerate them fresh and re-apply the 'selected' state and 'group_type'.
        // Also filter out empty user-defined groups.
        
        // Add Implicit Groups (Freshly generated)
        let profiles = self.manager.load_profiles().unwrap_or_default();
            
        let mut final_groups: Vec<crate::profile::Group> = saved_groups
            .iter()
            .filter(|g| {
                // Exclude system groups (we regenerate them fresh)
                if g.id.starts_with("system:") {
                    return false;
                }
                
                // Filter out only truly empty user groups
                match &g.source {
                    crate::profile::GroupSource::Static { node_ids } => {
                        // Only filter if the list itself is empty
                        !node_ids.is_empty()
                    }
                    crate::profile::GroupSource::Filter { .. } => {
                        // Always keep Filter groups - they define criteria, not a static list
                        // Even if no current nodes match, the filter config is still valid
                        true
                    }
                }
            })
            .cloned()
            .collect();

        let mut all_node_ids = Vec::new();

        // 1. Global Group
        for p in &profiles {
            for n in &p.nodes {
                all_node_ids.push(n.id.clone());
            }
        }

        let mut global_group = crate::profile::Group {
            id: "system:global".to_string(),
            name: "GLOBAL".to_string(),
            // Default to UrlTest for GLOBAL so "Auto Select" works by default
            group_type: crate::profile::GroupType::UrlTest {
                interval: 600,
                tolerance: 50,
            },
            source: crate::profile::GroupSource::Static {
                node_ids: all_node_ids,
            },
            icon: Some("globe".to_string()),
            selected: None,
        };
        // Restore selection only. 
        // We FORCE UrlTest for system:global because selecting this group implies "Auto Mode".
        // Manual selection is done by picking specific nodes, not by setting this group to Selector.
        if let Some(saved) = get_saved(&global_group.id) {
            global_group.selected = saved.selected.clone();
            // Do NOT restore group_type. Always use the definition above (UrlTest).
        }
        // Insert Global at start of list
        final_groups.insert(0, global_group);

        // 2. Subscription Groups (Default to UrlTest/Automatic)
        for p in &profiles {
            let node_ids: Vec<String> = p.nodes.iter().map(|n| n.id.clone()).collect();
            
            // Skip empty subscriptions
            if node_ids.is_empty() {
                continue;
            }
            
            let mut sub_group = crate::profile::Group {
                id: format!("system:sub:{}", p.id),
                name: p.name.clone(),
                group_type: crate::profile::GroupType::UrlTest {
                    interval: 600,
                    tolerance: 50,
                },
                source: crate::profile::GroupSource::Static { node_ids },
                icon: Some("layers".to_string()),
                selected: None,
            };

            // Restore selection only
            if let Some(saved) = get_saved(&sub_group.id) {
                sub_group.selected = saved.selected.clone();
                // do not restore group_type, force Automatic
            }
            final_groups.push(sub_group);
        }

        // 3. Region Groups
        let mut region_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for p in &profiles {
            for n in &p.nodes {
                let keywords = [
                    ("hk", "hk"), ("hong kong", "hk"), ("hongkong", "hk"), ("香港", "hk"),
                    ("tw", "tw"), ("taiwan", "tw"), ("台湾", "tw"),
                    ("jp", "jp"), ("japan", "jp"), ("日本", "jp"),
                    ("sg", "sg"), ("singapore", "sg"), ("新加坡", "sg"),
                    ("us", "us"), ("usa", "us"), ("united states", "us"), ("america", "us"), ("美国", "us"),
                    ("kr", "kr"), ("korea", "kr"), ("韩国", "kr"),
                    ("uk", "gb"), ("gb", "gb"), ("united kingdom", "gb"), ("britain", "gb"), ("英国", "gb"),
                    ("de", "de"), ("germany", "de"), ("德国", "de"),
                    ("fr", "fr"), ("france", "fr"), ("法国", "fr"),
                    ("ca", "ca"), ("canada", "ca"), ("加拿大", "ca"),
                    ("ru", "ru"), ("russia", "ru"), ("俄罗斯", "ru"),
                    ("in", "in"), ("india", "in"), ("印度", "in"),
                    ("tr", "tr"), ("turkey", "tr"), ("土耳其", "tr"),
                    ("au", "au"), ("australia", "au"), ("澳大利亚", "au"), ("澳洲", "au"),
                    ("br", "br"), ("brazil", "br"), ("巴西", "br"),
                    ("cn", "cn"), ("china", "cn"), ("中国", "cn"), ("回国", "cn"),
                ];

                let mut country_code = String::new();

                // 1. Prefer explicit location from metadata
                if let Some(loc) = &n.location {
                    if !loc.country.is_empty() {
                        let raw = loc.country.trim().to_lowercase();
                        // Try to normalize known names
                        if let Some((_, code)) = keywords.iter().find(|(k, _)| *k == raw) {
                            country_code = code.to_string();
                        } else {
                            country_code = loc.country.clone();
                        }
                    }
                }

                // 2. Fallback: Infer from name if no explicit location code
                if country_code.is_empty() {
                    let name_lower = n.name.to_lowercase();
                    
                    for (pattern, code) in keywords.iter() {
                        // For short codes (length 2), ensure boundaries
                        if pattern.len() == 2 {
                             if let Some(idx) = name_lower.find(pattern) {
                                 let before = if idx == 0 { false } else {
                                     name_lower.chars().nth(idx - 1).map(|c| c.is_alphabetic()).unwrap_or(false)
                                 };
                                 let after = name_lower.chars().nth(idx + pattern.len()).map(|c| c.is_alphabetic()).unwrap_or(false);
                                 
                                 if !before && !after {
                                     country_code = code.to_string();
                                     break;
                                 }
                             }
                        } else {
                           if name_lower.contains(pattern) {
                               country_code = code.to_string();
                               break;
                           } 
                        }
                    }
                }

                if !country_code.is_empty() {
                    // Normalize to uppercase for consistency with IP-API
                    let country_upper = country_code.to_uppercase();
                    region_map
                        .entry(country_upper)
                        .or_default()
                        .push(n.id.clone());
                }
            }
        }

        for (country, node_ids) in region_map {
            // Skip empty regions
            if node_ids.is_empty() {
                continue;
            }
            
            let mut region_group = crate::profile::Group {
                id: format!("system:region:{}", country),
                name: country.clone(),
                group_type: crate::profile::GroupType::UrlTest {
                    interval: 600,
                    tolerance: 50,
                },
                source: crate::profile::GroupSource::Static { node_ids },
                icon: Some("map-pin".to_string()),
                selected: None,
            };

            // Restore selection and group type
            if let Some(saved) = get_saved(&region_group.id) {
                region_group.selected = saved.selected.clone();
                region_group.group_type = saved.group_type.clone();
            }
            final_groups.push(region_group);
        }

        Ok(final_groups)
    }

    pub async fn save_groups(&self, groups: Vec<crate::profile::Group>) -> Result<(), String> {
        self.manager.save_groups(&groups)?;
        if self.is_proxy_running() {
            let tun = *self.tun_mode.lock().unwrap();
            self.restart_proxy_by_config(tun).await
        } else {
            Ok(())
        }
    }

    /// Check if a group is currently in use (either active or referenced by rules)
    fn is_group_in_use(&self, group_id: &str) -> Result<bool, String> {
        let settings = self.manager.load_settings()?;
        
        // 1. Check if it's the currently active target
        if let Some(active_id) = &settings.active_target_id {
            if active_id == group_id {
                return Ok(true);
            }
        }
        
        // 2. Check if it's referenced by any enabled rules
        let rules = self.manager.load_rules().unwrap_or_default();
        for rule in rules {
            if rule.enabled && rule.policy == group_id {
                return Ok(true);
            }
        }
        
        Ok(false)
    }

    pub async fn add_group(&self, group: crate::profile::Group) -> Result<(), String> {
        let mut groups = self.manager.load_groups().unwrap_or_default();
        groups.push(group);
        self.manager.save_groups(&groups)?;
        
        // Smart restart: new groups are never in use, no need to restart
        Ok(())
    }

    pub async fn update_group(&self, group: crate::profile::Group) -> Result<(), String> {
        let mut groups = self.manager.load_groups().unwrap_or_default();
        if let Some(pos) = groups.iter().position(|g| g.id == group.id) {
            groups[pos] = group.clone();
            self.manager.save_groups(&groups)?;
            
            // Smart restart: only restart if the group is currently in use
            if self.is_proxy_running() && self.is_group_in_use(&group.id)? {
                let tun = *self.tun_mode.lock().unwrap();
                self.restart_proxy_by_config(tun).await
            } else {
                Ok(())
            }
        } else if group.id.starts_with("system:") {
            groups.push(group.clone());
            self.manager.save_groups(&groups)?;
            
            // System groups also use smart restart
            if self.is_proxy_running() && self.is_group_in_use(&group.id)? {
                let tun = *self.tun_mode.lock().unwrap();
                self.restart_proxy_by_config(tun).await
            } else {
                Ok(())
            }
        } else {
            Err("Group not found".to_string())
        }
    }

    pub async fn delete_group(&self, id: &str) -> Result<(), String> {
        // Check if the group is in use before deleting
        let in_use = self.is_proxy_running() && self.is_group_in_use(id).unwrap_or(false);
        
        let mut groups = self.manager.load_groups().unwrap_or_default();
        groups.retain(|g| g.id != id);
        self.manager.save_groups(&groups)?;
        
        // Smart restart: only restart if the deleted group was in use
        if in_use {
            let tun = *self.tun_mode.lock().unwrap();
            self.restart_proxy_by_config(tun).await
        } else {
            Ok(())
        }
    }

    pub fn get_app_settings(&self) -> Result<crate::settings::AppSettings, String> {
        self.manager.load_settings()
    }

    pub fn ensure_auto_group(
        &self,
        name: String,
        references: Vec<String>,
        group_type: crate::profile::GroupType,
    ) -> Result<String, String> {
        let mut groups = self.manager.load_groups().map_err(|e| e.to_string())?;

        // Format an ID from name (e.g. "Auto - US" -> "auto_us") but use UUID to avoid collision?
        // User wants stable ID for the same "Auto - US" concept.
        // Let's sanitize name to make ID.
        let safe_id = format!(
            "auto_{}",
            name.to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
        );
        let id = if safe_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            safe_id
        };

        // Check if exists
        if let Some(existing) = groups.iter_mut().find(|g| g.id == id) {
            existing.name = name;
            existing.group_type = group_type;
            existing.source = crate::profile::GroupSource::Static {
                node_ids: references,
            };
        } else {
            groups.push(crate::profile::Group {
                id: id.clone(),
                name,
                group_type,
                source: crate::profile::GroupSource::Static {
                    node_ids: references,
                },
                icon: Some("zap".to_string()), // Default icon for auto groups
                selected: None,
            });
        }

        self.manager
            .save_groups(&groups)
            .map_err(|e| e.to_string())?;

        // If proxy is running, we should reload groups to make this effective immediately?
        // start_proxy usually regenerates config.
        // If we are about to call start_proxy, we are fine.

        Ok(id)
    }

    pub async fn save_app_settings(
        &self,
        settings: crate::settings::AppSettings,
    ) -> Result<(), String> {
        // Load old settings to compare
        let old_settings = self.manager.load_settings().unwrap_or_default();

        self.manager.save_settings(&settings)?;

        // Apply log level immediately to Rust
        if old_settings.log_level != settings.log_level {
            self.apply_log_level(&settings.log_level);
        }

        // Handle Launch at Login
        // Handle Launch at Login
        #[cfg(desktop)]
        if settings.launch_at_login != old_settings.launch_at_login {
            use tauri_plugin_autostart::ManagerExt;
            if settings.launch_at_login {
                let _ = self.app.autolaunch().enable();
            } else {
                let _ = self.app.autolaunch().disable();
            }
        }

        // Check if proxy is running (Local OR Helper)
        let is_running = self.is_proxy_running();
        if !is_running {
            // Update runtime mutex to match settings if stopped, ensuring consistent state for get_status
            *self.tun_mode.lock().unwrap() = settings.tun_mode;

            // Update mem cached node to match settings
            {
                let mut latest = self.latest_node.lock().unwrap();
                if let Some(id) = &settings.active_target_id {
                    // Try to resolve this node from disk
                    if let Ok(nodes) = self.get_nodes() {
                        if let Some(n) = nodes.into_iter().find(|n| n.id == *id) {
                            *latest = Some(n);
                        } else {
                            *latest = None;
                        }
                    }
                } else {
                    *latest = None;
                }
            }

            // Just emit update if not running
            let _ = self.app.emit("settings-update", &settings);
            
            let status = self.get_status();
            let _ = self.app.emit("proxy-status-change", status);
            return Ok(());
        }

        // Handle system proxy toggle immediately if it changed (does not require core restart)
        if settings.system_proxy != old_settings.system_proxy {
            if settings.system_proxy {
                self.enable_system_proxy(settings.mixed_port);
            } else {
                self.disable_system_proxy();
            }
        }

        // If running, sync to running_settings so frontend applied-check stays correct
        if is_running {
            let mut running = self.running_settings.lock().unwrap();
            if let Some(r) = running.as_mut() {
                *r = settings.clone();
            }
        }

        let _ = self.app.emit("settings-update", &settings);
        let status = self.get_status();
        let _ = self.app.emit("proxy-status-change", status);

        Ok(())
    }

    pub async fn add_node(&self, node: crate::profile::Node) -> Result<(), String> {
        let mut profiles = self.manager.load_profiles()?;

        // Find or create "Local" profile
        let local_idx = profiles
            .iter()
            .position(|p| p.name == "Local" && p.url.is_none());

        let node_id = node.id.clone();
        if let Some(idx) = local_idx {
            profiles[idx].nodes.push(node);
        } else {
            profiles.push(crate::profile::Profile {
                id: uuid::Uuid::new_v4().to_string(),
                name: "Local".to_string(),
                url: None,
                nodes: vec![node],
                upload: None,
                download: None,
                total: None,
                expire: None,
                web_page_url: None,
                update_interval: None,
                header_update_interval: None,
            });
        }
        self.manager.save_profiles(&profiles)?;

        let handle = self.app.clone();
        tokio::spawn(async move {
            if let Some(service) = handle.try_state::<ProxyService<R>>() {
                // 1. Probe Latency first (Fast)
                if let Err(e) = service.probe_nodes_latency(vec![node_id.clone()]).await {
                    log::error!("Add node latency probe failed: {}", e);
                }
                // 2. Probe Location second (slower, but retains latency)
                let _ = service.probe_nodes_location(vec![node_id]).await;
            }
        });

        Ok(())
    }

    pub async fn update_node(&self, node: crate::profile::Node) -> Result<(), String> {
        let mut profiles = self.manager.load_profiles()?;
        let mut found = false;

        let node_id = node.id.clone();
        for p in &mut profiles {
            if let Some(pos) = p.nodes.iter().position(|n| n.id == node_id) {
                p.nodes[pos] = node;
                found = true;
                break;
            }
        }

        if found {
            self.manager.save_profiles(&profiles)?;

            let handle = self.app.clone();
            tokio::spawn(async move {
                if let Some(service) = handle.try_state::<ProxyService<R>>() {
                    let _ = service.probe_nodes_location(vec![node_id]).await;
                }
            });

            Ok(())
        } else {
            Err("Node not found".to_string())
        }
    }

    pub fn delete_node(&self, id: &str) -> Result<(), String> {
        if self.is_proxy_running() {
            let latest = self.latest_node.lock().unwrap();
            if let Some(n) = latest.as_ref() {
                if n.id == id {
                    return Err("delete_active_error".to_string());
                }
            }
        }

        let mut profiles = self.manager.load_profiles()?;
        for p in &mut profiles {
            p.nodes.retain(|n| n.id != id);
        }
        self.manager.save_profiles(&profiles)?;

        // Clear latest_node if it was this node (even if not currently running)
        let mut cleared = false;
        {
            let mut latest = self.latest_node.lock().unwrap();
            if let Some(n) = latest.as_ref() {
                if n.id == id {
                    *latest = None;
                    cleared = true;
                }
            }
        }

        if cleared {
            let _ = self.app.emit("proxy-status-change", self.get_status());
        }

        Ok(())
    }

    pub fn is_tun_mode(&self) -> bool {
        *self.tun_mode.lock().unwrap()
    }

    pub async fn probe_nodes_latency(&self, node_ids: Vec<String>) -> Result<(), String> {
        let profiles = self.manager.load_profiles()?;
        let mut updates = std::collections::HashMap::new();

        // 1. Prepare target nodes
        let mut target_nodes = Vec::new();
        for p in &profiles {
            for n in &p.nodes {
                if !node_ids.is_empty() && !node_ids.contains(&n.id) {
                    continue;
                }
                
                // Only probe supported protocols
                match n.protocol.as_str() {
                    "vmess" | "vless" | "shadowsocks" | "ss" | "trojan" | "hysteria2" | "hy2" | "tuic" | "anytls" => {
                        target_nodes.push(n.clone());
                    }
                    _ => {
                        debug!("Skipping latency probe for unsupported protocol: {}", n.protocol);
                    }
                }
            }
        }

        if target_nodes.is_empty() {
            return Ok(());
        }

        let settings = self.manager.load_settings()?;
        let log_level = settings.log_level.to_lowercase();

        // Unified Native URLTest Strategy (Hiddify-like)
        // Uses sing-box native `URLTest` group for max performance and consistency.
        // Works in both Running and Stopped states without "double proxy" issues in TUN mode.
        
        debug!("probe_nodes_latency: using Native URLTest Batch strategy");
        let mut outbounds = Vec::new();
        for node in &target_nodes {
            let mut outbound = self.node_to_outbound(node);
            // Tag must match Node ID for result mapping
            outbound.tag = node.id.clone(); 
            outbounds.push(outbound);
        }
            
        if !outbounds.is_empty() {
             // Pass log level to Go
             let wrapper = serde_json::json!({
                 "outbounds": outbounds,
                 "log_level": log_level
             });
             let json_str = wrapper.to_string();

             let outbound_c = std::ffi::CString::new(json_str).unwrap();
             // URL is configured in Go URLTest group now (but we pass it anyway for compatibility if needed)
             let target_c = std::ffi::CString::new("http://cp.cloudflare.com/generate_204").unwrap();
             
             // Run FFI in a blocking thread
             let updates_clone = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
             let updates_c = updates_clone.clone();
             
             tokio::task::spawn_blocking(move || {
                 let res_ptr = unsafe {
                     crate::libbox::LibboxTestBatch(
                         outbound_c.as_ptr(),
                         target_c.as_ptr(),
                         5000 // 5s timeout
                     )
                 };
                 
                 if !res_ptr.is_null() {
                      let res_str = unsafe {
                         std::ffi::CStr::from_ptr(res_ptr)
                             .to_string_lossy()
                             .into_owned()
                     };
                     
                     if let Ok(results) = serde_json::from_str::<std::collections::HashMap<String, u64>>(&res_str) {
                         let mut u = updates_c.lock().unwrap();
                         for (id, latency) in results {
                             u.insert(id, latency);
                         }
                     }
                 }
             }).await.map_err(|e| e.to_string())?;
             
             let u = updates_clone.lock().unwrap();
             for (id, latency) in u.iter() {
                 updates.insert(id.clone(), *latency);
             }
        }

        // 3. Apply updates
        // Reload profiles to minimize race condition window (overwrite risk)
        let mut profiles = self.manager.load_profiles()?;
        for p in &mut profiles {
            for n in &mut p.nodes {
                if let Some(ping) = updates.get(&n.id) {
                    n.ping = Some(*ping);
                }
            }
        }
        self.manager.save_profiles(&profiles)?;
        let _ = self.app.emit("profiles-update", Some(updates.keys().cloned().collect::<Vec<String>>()));

        Ok(())
    }

    pub async fn probe_nodes_location(&self, node_ids: Vec<String>) -> Result<(), String> {
        let profiles = self.manager.load_profiles()?;
        let _settings = self.manager.load_settings()?;

        let mut updates = std::collections::HashMap::new();
        let mut futures = Vec::new();
        // Limit concurrency to prevent resource exhaustion (too many sing-box instances)
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(5));

        for p in &profiles {
            for n in &p.nodes {
                let node_id = n.id.clone();
                if !node_ids.is_empty() && !node_ids.contains(&node_id) {
                    continue;
                }

                let outbound = self.node_to_outbound(n);
                
                let outbound_json = serde_json::to_string(&outbound).map_err(|e| e.to_string())?;

                let current_latency = n.location.as_ref().map(|l| l.latency).unwrap_or(0);
                let sem = semaphore.clone();

                futures.push(tokio::spawn(async move {
                    // Acquire permit to limit active sing-box instances
                    let _permit = sem.acquire().await.unwrap();

                    let outbound_c = std::ffi::CString::new(outbound_json).unwrap();
                    
                    // Provider strategy: Try ip-api (HTTP), then ipwho.is (HTTPS/Fallback)
                    let providers = vec![
                        ("http://ip-api.com/json", "ip-api"),
                        ("https://ipwho.is/", "ipwhois"),
                    ];

                    for (url, provider) in providers {
                        let target_c = std::ffi::CString::new(url).unwrap();

                        let res_ptr = unsafe {
                            crate::libbox::LibboxFetch(
                                outbound_c.as_ptr(),
                                target_c.as_ptr(),
                                10000, 
                            )
                        };

                        if res_ptr.is_null() {
                            continue;
                        }

                        let res_str = unsafe {
                            std::ffi::CStr::from_ptr(res_ptr)
                                .to_string_lossy()
                                .into_owned()
                        };

                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&res_str) {
                            let mut success = false;
                            
                            // Check success based on provider
                            if provider == "ip-api" && val["status"] == "success" {
                                success = true;
                            } else if provider == "ipwhois" && val["success"] == true {
                                success = true;
                            }

                            if success {
                                let (ip, country, city, lat, lon, isp) = if provider == "ip-api" {
                                    (
                                        val["query"].as_str().unwrap_or_default(),
                                        val["country"].as_str().unwrap_or_default(), // Use full name
                                        val["city"].as_str().unwrap_or_default(),
                                        val["lat"].as_f64().unwrap_or_default(),
                                        val["lon"].as_f64().unwrap_or_default(),
                                        val["isp"].as_str().unwrap_or_default()
                                    )
                                } else {
                                    (
                                        val["ip"].as_str().unwrap_or_default(),
                                        val["country"].as_str().unwrap_or_default(), // Use full name
                                        val["city"].as_str().unwrap_or_default(),
                                        val["latitude"].as_f64().unwrap_or_default(),
                                        val["longitude"].as_f64().unwrap_or_default(),
                                        val["connection"]["isp"].as_str().unwrap_or_default()
                                    )
                                };

                                let loc = crate::profile::LocationInfo {
                                    ip: ip.to_string(),
                                    country: country.to_string(),
                                    city: city.to_string(),
                                    lat,
                                    lon,
                                    isp: isp.to_string(),
                                    latency: current_latency,
                                };
                                return Some((node_id, loc));
                            }
                        }
                    }
                    None
                }));
            }
        }

        let results = futures_util::future::join_all(futures).await;

        for res in results {
            if let Ok(Some((id, loc))) = res {
                updates.insert(id, loc);
            }
        }

        // Reload profiles to minimize race condition
        let mut profiles = self.manager.load_profiles()?;
        for p in &mut profiles {
            for n in &mut p.nodes {
                if let Some(loc) = updates.get(&n.id) {
                    let mut new_loc = loc.clone();
                    
                    // Race Condition Fix:
                    // Preserve the latest latency from the freshly loaded profile.
                    // If probe_nodes_latency ran concurrently, n.ping will have the fresh value.
                    let fresh_latency = n.ping.unwrap_or_else(|| 
                        n.location.as_ref().map(|l| l.latency as u64).unwrap_or(0)
                    );

                    // If we have a valid latency in the profile, use it
                    if fresh_latency > 0 {
                        new_loc.latency = fresh_latency;
                    }

                    n.location = Some(new_loc);
                }
            }
        }
        self.manager.save_profiles(&profiles)?;
        let _ = self.app.emit("profiles-update", Some(updates.keys().cloned().collect::<Vec<String>>()));

        Ok(())
    }

    pub async fn url_test(&self, node_id: String) -> Result<u64, String> {
        // Reuse the batch strategy (filtering for just this node)
        // This ensures the same Native URLTest mechanism is used.
        self.probe_nodes_latency(vec![node_id.clone()]).await?;

        // Retrieve the updated latency
        let profiles = self.manager.load_profiles()?;
        for p in profiles {
            for n in p.nodes {
                if n.id == node_id {
                    let ping = n.ping.unwrap_or(0);
                    return Ok(ping);
                }
            }
        }
        Err("Node not found after test".to_string())
    }

    fn node_to_outbound(&self, node: &crate::profile::Node) -> crate::config::Outbound {
        let settings = self.get_app_settings().unwrap_or_default();
        let mut cfg = crate::config::SingBoxConfig::new(None, crate::config::ConfigMode::Combined, &settings.dns_servers, &settings.dns_strategy, "proxy");
        let tag = node.id.clone();

        match node.protocol.as_str() {
            "vmess" => {
                let packet_encoding = node.packet_encoding.clone().or(Some("xudp".to_string()));
                cfg = cfg.with_vmess_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.uuid.clone().unwrap_or_default(),
                    node.cipher.clone().unwrap_or("auto".to_string()),
                    0,
                    node.network.clone(),
                    node.path.clone(),
                    node.host.clone(),
                    node.tls,
                    node.insecure,
                    packet_encoding,
                );
            }
            "vless" => {
                let packet_encoding = node.packet_encoding.clone().or(Some("xudp".to_string()));
                cfg = cfg.with_vless_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.uuid.clone().unwrap_or_default(),
                    node.flow.clone(),
                    node.network.clone(),
                    node.path.clone(),
                    node.host.clone(),
                    node.tls,
                    node.insecure,
                    node.sni.clone(),
                    node.alpn.clone(),
                    packet_encoding,
                    node.fingerprint.clone(),
                    node.public_key.clone(),
                    node.short_id.clone(),
                );
            }
            "shadowsocks" | "ss" => {
                cfg = cfg.with_shadowsocks_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.cipher
                        .clone()
                        .unwrap_or("chacha20-ietf-poly1305".to_string()),
                    node.password.clone().unwrap_or_default(),
                );
            }
            "trojan" => {
                cfg = cfg.with_trojan_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.password.clone().unwrap_or_default(),
                    node.network.clone(),
                    node.path.clone(),
                    node.host.clone(),
                    node.tls,
                    node.insecure,
                    node.sni.clone(),
                    node.alpn.clone(),
                    node.fingerprint.clone(),
                    node.public_key.clone(),
                    node.short_id.clone(),
                );
            }
            "hysteria2" | "hy2" => {
                let up_mbps = node.up.as_ref().and_then(|s| s.parse().ok());
                let down_mbps = node.down.as_ref().and_then(|s| s.parse().ok());
                cfg = cfg.with_hysteria2_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.password.clone().unwrap_or_default(),
                    node.sni.clone(),
                    node.insecure,
                    node.alpn.clone(),
                    up_mbps,
                    down_mbps,
                    node.obfs.clone(),
                    node.obfs_password.clone(),
                    node.fingerprint.clone(),
                );
            }
            "tuic" => {
                cfg = cfg.with_tuic_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.uuid.clone().unwrap_or_default(),
                    node.password.clone(),
                    node.sni.clone(),
                    node.insecure,
                    node.alpn.clone(),
                    None,
                    None,
                    None,
                    None,
                    node.fingerprint.clone(),
                );
            }
            "anytls" => {
                cfg = cfg.with_anytls_outbound(
                    &tag,
                    node.server.clone(),
                    node.port,
                    node.password.clone().unwrap_or_default(),
                    node.tls,
                    node.insecure,
                    node.sni.clone(),
                    node.alpn.clone(),
                    node.fingerprint.clone(),
                    node.disable_sni,
                );
            }
            _ => {
                // Direct for others
                cfg = cfg.with_direct_tag(&tag);
            }
        }

        cfg.outbounds.pop().unwrap()
    }

    // --- Tray Helpers ---

    pub async fn set_routing_mode(&self, mode: &str) -> Result<(), String> {
        // Mode: "rule", "global", "direct"

        // 1. Check if we need to restart
        let is_running = self.is_proxy_running();
        if !is_running {
            // If not running, just update internal state for next start?
            // Or should we start it?
            // Tray "Mode" implies running mode.
            // Ideally we just update the "preferred" mode for next launch if stopped.
            // But if running, we restart.
        }

        let mut _settings = self.manager.load_settings()?;
        // Note: Currently routing mode is passed to start_proxy, not saved in settings directly?
        // Let's check start_proxy signature.
        // Logic: start_proxy takes `routing_mode` arg.
        // But we probably want to persist this preference?
        // Usually apps remember the last mode.
        // Let's assume for now we just restart with new mode if running.

        if is_running {
            let node = self.latest_node.lock().unwrap().clone();
            let tun_mode = *self.tun_mode.lock().unwrap();

            // Restart
            self.start_proxy(node, tun_mode, mode.to_string()).await?;
        }

        Ok(())
    }
    pub fn stop_proxy_sync(&self) {
        // 1. Stop Local Libbox
        if *self.local_proxy_running.lock().unwrap() {
            info!("Stopping local libbox proxy core (sync)...");
            unsafe {
                let err_ptr = libbox::LibboxStop();
                if !err_ptr.is_null() {
                    let err_msg = CStr::from_ptr(err_ptr).to_string_lossy().into_owned();
                    error!("Sync LibboxStop failed: {}", err_msg);
                }
            }
            *self.local_proxy_running.lock().unwrap() = false;
        }

        // 2. Stop Helper
        let _ = crate::helper_client::HelperClient::new().stop_proxy();

        // 4. Cleanup System Proxy
        self.disable_system_proxy();
    }
    pub fn decode_qr(&self, path: &str) -> Result<String, String> {
        let img = image::open(path).map_err(|e| format!("Failed to open image: {}", e))?;
        let img = img.to_luma8();
        let mut img = rqrr::PreparedImage::prepare(img);
        let grids = img.detect_grids();
        if grids.is_empty() {
            return Err("No QR code found in image".to_string());
        }
        let (_meta, content) = grids[0].decode().map_err(|e| format!("Failed to decode QR code: {}", e))?;
        Ok(content)
    }

    fn apply_log_level(&self, level_str: &str) {
        let level = match level_str.to_lowercase().as_str() {
            "trace" => log::LevelFilter::Trace,
            "debug" => log::LevelFilter::Debug,
            "warn" => log::LevelFilter::Warn,
            "error" => log::LevelFilter::Error,
            _ => log::LevelFilter::Info,
        };
        log::set_max_level(level);
        info!("Global log level applied: {:?}", level);
    }

    pub fn start_traffic_monitor(&self) {
        let running = self.traffic_running.clone();
        if running.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        running.store(true, std::sync::atomic::Ordering::SeqCst);

        let app_handle = self.app.clone();
        let client = self.internal_client.clone();
        
        // We need an AppHandle that implements Runtime, but spawned task is 'static.
        // AppHandle<R> is Clone + Send + Sync + 'static if R is 'static.
        // R is restricted on impl block `impl<R: Runtime> ProxyService<R>`.
        // We can pass `app_handle` to the task.
        let app_handle_task = app_handle.clone();
        
        tokio::spawn(async move {
            let mut prev_main = (0u64, 0u64); // (up, down)
            let mut prev_helper = (0u64, 0u64);

            loop {
                if !running.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

                // Access state dynamically to get fresh ports
                // state() returns State<T>, which derefs to T (ProxyService)
                // We need to access the Service from the AppHandle to get current port values.
                let service_state = app_handle_task.state::<ProxyService<R>>();
                
                let main_port = *service_state.clash_api_port.lock().unwrap();
                let helper_port = *service_state.helper_api_port.lock().unwrap();

                // Function to fetch and calc delta
                async fn fetch_delta(client: &reqwest::Client, port: Option<u16>, prev: &mut (u64, u64)) -> (u64, u64) {
                    if let Some(p) = port {
                        let url = format!("http://127.0.0.1:{}/connections", p);
                        // Timeout short to avoid overlapping ticks
                         let resp_res = client.get(&url)
                             .timeout(std::time::Duration::from_millis(800))
                             .send().await;

                         if let Ok(resp) = resp_res {
                             if let Ok(json) = resp.json::<serde_json::Value>().await {
                                 let up_total = json.get("uploadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
                                 let down_total = json.get("downloadTotal").and_then(|v| v.as_u64()).unwrap_or(0);
                                 
                                 // Calculate Delta
                                 let delta_up = if up_total >= prev.0 { up_total - prev.0 } else { up_total };
                                 let delta_down = if down_total >= prev.1 { down_total - prev.1 } else { down_total };
                                 
                                 *prev = (up_total, down_total);
                                 return (delta_up, delta_down);
                             }
                        }
                    }
                    *prev = (0, 0); 
                    (0, 0)
                }

                let (m_up, m_down) = fetch_delta(&client, main_port, &mut prev_main).await;
                let (h_up, h_down) = fetch_delta(&client, helper_port, &mut prev_helper).await;

                let current_up = m_up + h_up;
                let current_down = m_down + h_down;

                // REFACTOR: Instead of pushing via IPC, we update a shared state for polling
                // We clone the Arc to avoid lifetime issues with State<'_, T>
                let latest_traffic_arc = service_state.latest_traffic.clone();
                if let Ok(mut traffic) = latest_traffic_arc.lock() {
                    *traffic = (current_up, current_down);
                };
            }
        });
    }
}

impl<R: Runtime> Drop for ProxyService<R> {
    fn drop(&mut self) {
        self.stop_proxy_sync();
    }
}

fn is_global_unicast_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let segs = ip.segments();
    // Global Unicast IPv6 is 2000::/3 (excludes ::, ::1, fe80::/10, fc00::/7 ULA like fd00::1, ff00::/8)
    let is_2000_slash_3 = (segs[0] & 0xe000) == 0x2000;
    // Exclude RFC 3849 documentation prefix 2001:db8::/32
    let is_doc = segs[0] == 0x2001 && segs[1] == 0x0db8;
    is_2000_slash_3 && !is_doc
}

fn has_physical_global_ipv6() -> bool {
    // Pure OS routing table lookup via UDP connect (sends zero packets).
    // If only ULA TUN (fd00::1) or link-local exists, local_addr() will NOT be 2000::/3.
    let probes = ["[2400:3200::1]:53", "[2001:4860:4860::8888]:53"];
    for target in probes {
        if let Ok(sock) = std::net::UdpSocket::bind("[::]:0") {
            if sock.connect(target).is_ok() {
                if let Ok(std::net::SocketAddr::V6(local)) = sock.local_addr() {
                    if is_global_unicast_ipv6(*local.ip()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn should_enable_tun_ipv6(dns_strategy: &str, host_has_global_ipv6: bool) -> bool {
    match dns_strategy {
        "only4" => false,
        "ipv6" | "only6" => true,
        _ => host_has_global_ipv6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn detects_global_unicast_ipv6_addresses() {
        assert!(is_global_unicast_ipv6("2409:8c60:2500::1".parse::<Ipv6Addr>().unwrap()));
        assert!(is_global_unicast_ipv6("2001:4860:4860::8888".parse::<Ipv6Addr>().unwrap()));

        assert!(!is_global_unicast_ipv6(Ipv6Addr::UNSPECIFIED));
        assert!(!is_global_unicast_ipv6(Ipv6Addr::LOCALHOST));
        assert!(!is_global_unicast_ipv6("fd00::1".parse::<Ipv6Addr>().unwrap()));
        assert!(!is_global_unicast_ipv6("fc00::1".parse::<Ipv6Addr>().unwrap()));
        assert!(!is_global_unicast_ipv6("fe80::1".parse::<Ipv6Addr>().unwrap()));
        assert!(!is_global_unicast_ipv6("ff02::1".parse::<Ipv6Addr>().unwrap()));
        assert!(!is_global_unicast_ipv6("2001:db8::1".parse::<Ipv6Addr>().unwrap()));
    }

    #[test]
    fn decides_tun_ipv6_based_on_strategy_and_host_capability() {
        assert!(!should_enable_tun_ipv6("only4", true));
        assert!(!should_enable_tun_ipv6("only4", false));

        assert!(!should_enable_tun_ipv6("ipv4", false));
        assert!(should_enable_tun_ipv6("ipv4", true));

        assert!(should_enable_tun_ipv6("ipv6", false));
        assert!(should_enable_tun_ipv6("ipv6", true));

        assert!(should_enable_tun_ipv6("only6", false));
        assert!(should_enable_tun_ipv6("only6", true));
    }
}

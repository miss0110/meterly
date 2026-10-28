//! Tauri IPC commands (T8) — names/payloads fixed by the plan's contract.

use tauri::{AppHandle, Manager, State};

use crate::scheduler::{
    refresh_and_publish, AppState, DashboardData, DevicesData, HeatmapCell, Insights,
    SessionUsage, Summary,
};

// Data commands run on the async pool, not the main thread (`async`): they
// wait on the engine lock (held for seconds during a refresh) and do real
// work, and a panic in a main-thread command takes the whole app down.

#[tauri::command(async)]
pub fn get_summary(app: AppHandle) -> Summary {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.summary()
}

/// Per-device today usage for the combined ("전체 N대") view. Reads the sync
/// folder; returns only the current device when sync is off.
#[tauri::command(async)]
pub fn get_devices(app: AppHandle) -> DevicesData {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.get_devices()
}

#[tauri::command(async)]
pub fn get_dashboard(app: AppHandle, range: String, scope: Option<String>) -> DashboardData {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.dashboard(&range, scope.as_deref().unwrap_or("local"))
}

/// Weekday×hour heatmap; `source` = "claude_code" | "codex" narrows to one
/// tool, omitted/other = both.
#[tauri::command(async)]
pub fn get_heatmap(app: AppHandle, source: Option<String>) -> Vec<HeatmapCell> {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.heatmap(source.as_deref())
}

/// Waste-pattern insights (big contexts, idle cache rebuilds) over the last
/// `days` (default 7 = the session-detail retention). This device only.
#[tauri::command(async)]
pub fn get_insights(app: AppHandle, days: Option<i64>) -> Insights {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.insights(days.unwrap_or(7))
}

/// Where the tokens went over the last `days` (default 7): subagents,
/// skills, plugins, MCP servers/tools, effort, speed; Codex turn timing.
#[tauri::command(async)]
pub fn get_breakdown(app: AppHandle, days: Option<i64>) -> crate::scheduler::Breakdown {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.breakdown(days.unwrap_or(7))
}

/// Plan-limit readings per gauge, grouped into windows (dashboard 한도 기록).
#[tauri::command(async)]
pub fn get_quota_history(app: AppHandle) -> Vec<crate::quota::QuotaSeries> {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.quota_series()
}

/// Most expensive sessions of a local day (`day` = YYYY-MM-DD, default today),
/// highest cost first. This device only.
#[tauri::command(async)]
pub fn get_sessions(app: AppHandle, day: Option<String>, limit: Option<usize>) -> Vec<SessionUsage> {
    let state = app.state::<AppState>();
    let date = day
        .as_deref()
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .unwrap_or_else(|| chrono::Local::now().date_naive());
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.sessions(date, limit.unwrap_or(5).clamp(1, 50))
}

/// Export aggregate rows for a range to ~/Downloads (csv|json). Returns the
/// written file path.
#[tauri::command(async)]
pub fn export_data(app: AppHandle, range: String, format: String) -> Result<String, String> {
    let state = app.state::<AppState>();
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.export(&range, &format)
}

/// Manual refresh (popover button). Blocking file IO — run off the main
/// thread via tauri's async command executor.
#[tauri::command(async)]
pub fn refresh_now(app: AppHandle) -> Option<Summary> {
    refresh_and_publish(&app)
}

/// Show the dashboard window (popover "대시보드 열기").
#[tauri::command]
pub fn open_dashboard(app: AppHandle) -> Result<(), String> {
    let Some(dashboard) = app.get_webview_window("dashboard") else {
        return Err("dashboard window not found".into());
    };
    dashboard.show().map_err(|e| e.to_string())?;
    dashboard.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// The popover reports its content height (logical px); the window grows to
/// fit it, up to the bottom of the screen.
#[tauri::command]
pub fn fit_popover(window: tauri::WebviewWindow, height: f64) {
    if window.label() == "popover" && height.is_finite() && height > 0.0 {
        crate::set_popover_want(&window, height);
    }
}

// ---- Settings window ----

#[derive(serde::Serialize)]
pub struct SettingsData {
    version: String,
    tray_display: String,
    autostart: bool,
    sync_dir: Option<String>,
    alerts_enabled: bool,
    alert_thresholds: Vec<u8>,
    monthly_budget_tokens: Option<u64>,
    date_format: String,
    percent_display: String,
    /// Model-price auto refresh (public feed) — on by default.
    price_sync_enabled: bool,
    /// When the fetched price table was last refreshed (None = never).
    price_sync_fetched_at: Option<chrono::DateTime<chrono::Utc>>,
    /// How many fetched model prices are active (0 = built-in table only).
    price_sync_models: usize,
}

/// Current values for the settings window.
#[tauri::command]
pub fn get_settings(app: AppHandle, state: State<'_, AppState>) -> SettingsData {
    use tauri_plugin_autostart::ManagerExt;
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    SettingsData {
        version: if crate::IS_DEV_BUILD {
            format!("{} (dev)", app.package_info().version)
        } else {
            app.package_info().version.to_string()
        },
        tray_display: engine.cache.tray_display.clone().unwrap_or_default(),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        sync_dir: engine.cache.sync_dir.clone(),
        alerts_enabled: engine.cache.alerts_enabled.unwrap_or(true),
        price_sync_enabled: engine.cache.price_sync_enabled.unwrap_or(true),
        price_sync_fetched_at: crate::pricing_sync::last_fetched(),
        price_sync_models: crate::pricing::overlay_len(),
        alert_thresholds: engine
            .cache
            .alert_thresholds
            .as_deref()
            .map(crate::scheduler::normalize_thresholds)
            .unwrap_or_else(|| crate::scheduler::DEFAULT_LIMIT_THRESHOLDS.to_vec()),
        monthly_budget_tokens: engine.cache.monthly_budget_tokens,
        date_format: engine
            .cache
            .date_format
            .clone()
            .unwrap_or_else(|| "auto".to_string()),
        percent_display: engine
            .cache
            .percent_display
            .clone()
            .unwrap_or_else(|| "used".to_string()),
    }
}

/// Set custom alert thresholds (empty array = reset to defaults).
#[tauri::command]
pub fn set_alert_thresholds(app: AppHandle, thresholds: Vec<u8>) {
    crate::scheduler::set_alert_thresholds(&app, thresholds);
}

/// Limit-gauge display: "used" (사용한 양) | "remaining" (남은 양).
#[tauri::command]
pub fn set_percent_display(app: AppHandle, mode: String) {
    crate::scheduler::set_percent_display(&app, mode);
}

/// Toggle plan-usage threshold notifications (30/50/70/90%).
#[tauri::command]
pub fn set_alerts_enabled(app: AppHandle, enabled: bool) {
    crate::scheduler::set_alerts_enabled(&app, enabled);
}

/// Turn the model-price feed refresh on/off. Off keeps meterly on its built-in
/// price table and makes no network call.
#[tauri::command]
pub fn set_price_sync(state: State<'_, AppState>, enabled: bool) {
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.price_sync_enabled = Some(enabled);
    engine.save_cache_best_effort();
}

/// Refresh model prices now (Settings button), ignoring the daily interval.
/// Returns how many model prices were installed. `async` — network off the
/// main thread.
#[tauri::command(async)]
pub fn refresh_prices() -> Result<usize, String> {
    crate::pricing_sync::refresh(true)
}

/// Set (or clear with 0) the monthly token budget.
#[tauri::command]
pub fn set_monthly_budget(app: AppHandle, tokens: u64) {
    crate::scheduler::set_monthly_budget(&app, (tokens > 0).then_some(tokens));
}

/// Set the date-format preference ("auto" | "iso" | "us" | "eu").
#[tauri::command]
pub fn set_date_format(app: AppHandle, format: String) {
    crate::scheduler::set_date_format(&app, format);
}

#[tauri::command]
pub fn set_tray_display(app: AppHandle, mode: String) {
    crate::scheduler::set_tray_display(&app, &mode);
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let mgr = app.autolaunch();
    let _ = if enabled { mgr.enable() } else { mgr.disable() };
}

/// Native folder picker → persist as the sync folder. Returns the chosen path.
/// `async` so it runs OFF the main thread — `blocking_pick_folder` blocks its
/// caller and must not sit on the main thread (that deadlocks the panel).
#[tauri::command(async)]
pub fn pick_sync_folder(app: AppHandle) -> Option<String> {
    use tauri_plugin_dialog::DialogExt;
    let path = app
        .dialog()
        .file()
        .blocking_pick_folder()
        .and_then(|f| f.into_path().ok())?;
    let s = path.to_string_lossy().to_string();
    crate::scheduler::set_sync_dir(&app, Some(s.clone()));
    Some(s)
}

#[tauri::command]
pub fn clear_sync_folder(app: AppHandle) {
    crate::scheduler::set_sync_dir(&app, None);
}

#[tauri::command]
pub fn check_for_updates(app: AppHandle) {
    crate::check_updates(app, true);
}

/// Version of an available update found by the background scan, if any —
/// drives the popover's update banner.
#[tauri::command]
pub fn get_update_status(state: State<'_, crate::UpdateState>) -> Option<String> {
    state.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// ---- Org reporting ----

#[derive(serde::Serialize)]
pub struct OrgStatus {
    /// Effective endpoint (managed file wins). `None` = feature off.
    url: Option<String>,
    /// True when url/token come from an IT-managed file (read-only in UI).
    managed: bool,
    user_id: Option<String>,
    registered: bool,
    last_report: Option<chrono::DateTime<chrono::Utc>>,
    /// Reporting cadence (fixed) — shown in the Settings status panel.
    interval_secs: i64,
    /// This device's hostname (sent alongside the identifier).
    hostname: String,
    /// Sources included in reports (resolved; default = all known sources).
    sources: Vec<String>,
    /// Last actionable server rejection (e.g. unknown identifier), if any —
    /// shown so the user can correct their input. `None` when all is well.
    last_error: Option<String>,
    /// Reporting scope: "this" (this device only), "all" (every synced device),
    /// or "selected" (the device ids in `scope_devices`).
    scope: String,
    /// Device ids included when scope == "selected".
    scope_devices: Vec<String>,
}

#[tauri::command]
pub fn get_org_status(state: State<'_, AppState>) -> OrgStatus {
    let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let managed = crate::orgreport::managed_config();
    let (url, is_managed) = match &managed {
        Some(m) if m.url.is_some() => (m.url.clone(), true),
        _ => (engine.cache.org_url.clone(), false),
    };
    OrgStatus {
        url,
        managed: is_managed,
        user_id: engine.cache.org_user_id.clone(),
        registered: engine.cache.org_registered,
        last_report: engine.cache.last_org_report,
        interval_secs: crate::orgreport::REPORT_INTERVAL_SECS,
        hostname: crate::scheduler::hostname(),
        sources: engine
            .cache
            .org_sources
            .clone()
            .unwrap_or_else(|| vec!["claude_code".into(), "codex".into()]),
        last_error: engine.cache.org_last_error.clone(),
        scope: engine.cache.org_scope.clone().unwrap_or_else(|| "this".into()),
        scope_devices: engine.cache.org_devices.clone().unwrap_or_default(),
    }
}

/// Choose which devices are included in reports. `scope` is "this", "all", or
/// "selected"; `devices` (device ids) applies only to "selected". Takes effect
/// on the next report — no re-registration needed.
#[tauri::command]
pub fn set_org_scope(state: State<'_, AppState>, scope: String, devices: Vec<String>) {
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let scope = match scope.as_str() {
        "all" | "selected" => scope,
        _ => "this".to_string(),
    };
    engine.cache.org_scope = Some(scope.clone());
    engine.cache.org_devices = if scope == "selected" && !devices.is_empty() {
        Some(devices)
    } else {
        None
    };
    engine.save_cache_best_effort();
}

/// Choose which sources are included in org reports. Unknown ids are dropped;
/// an empty (or all-unknown) list resets to "all". Takes effect on the next
/// report — no re-registration needed.
#[tauri::command]
pub fn set_org_sources(state: State<'_, AppState>, sources: Vec<String>) {
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let known = ["claude_code", "codex"];
    let mut cleaned: Vec<String> = sources
        .into_iter()
        .filter(|s| known.contains(&s.as_str()))
        .collect();
    cleaned.dedup();
    engine.cache.org_sources = if cleaned.is_empty() { None } else { Some(cleaned) };
    engine.save_cache_best_effort();
}

/// Send a usage report immediately (Settings "지금 전송" — connectivity check).
/// Returns the number of rows sent. `async` — network off the main thread.
#[tauri::command(async)]
pub fn org_report_now(app: AppHandle) -> Result<usize, String> {
    crate::scheduler::send_org_report(&app)
}

/// Save org settings (url/token ignored while a managed file exists). Any
/// change resets the registered flag — the identity must re-register.
#[tauri::command]
pub fn set_org_config(
    state: State<'_, AppState>,
    url: Option<String>,
    token: Option<String>,
    user_id: Option<String>,
) {
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let clean = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    engine.cache.org_url = clean(url);
    engine.cache.org_token = clean(token);
    engine.cache.org_user_id = clean(user_id);
    engine.cache.org_registered = false;
    engine.cache.org_last_error = None; // fresh identifier → clear stale notice
    engine.save_cache_best_effort();
}

/// One-time registration: POST /register with (identifier, hostname). On 2xx
/// the device starts reporting. `async` — network call off the main thread.
#[tauri::command(async)]
pub fn org_register(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let cfg = {
        let engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        crate::orgreport::resolve(&engine.cache)
            .ok_or("서버 주소와 식별자를 먼저 입력하세요")?
    };
    let host = crate::scheduler::hostname();
    if let Err(e) = crate::orgreport::register(&cfg, &host) {
        crate::logging::warn(&format!("org register failed: {e}"));
        // Persist an actionable rejection (e.g. an unknown identifier) so the
        // status panel keeps showing what to fix, not just the toast.
        let msg = e.message();
        let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
        engine.cache.org_registered = false;
        engine.cache.org_last_error = if e.is_unknown_user() {
            Some(msg.clone())
        } else {
            None
        };
        engine.save_cache_best_effort();
        return Err(msg);
    }
    crate::logging::info(&format!(
        "org registered: {} @ {} → {}",
        cfg.user_id, host, cfg.url
    ));
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.org_registered = true;
    engine.cache.org_last_error = None;
    engine.save_cache_best_effort();
    Ok(())
}

/// Turn org reporting off and clear the stored settings.
#[tauri::command]
pub fn org_disable(state: State<'_, AppState>) {
    let mut engine = state.0.lock().unwrap_or_else(|e| e.into_inner());
    engine.cache.org_url = None;
    engine.cache.org_token = None;
    engine.cache.org_user_id = None;
    engine.cache.org_registered = false;
    engine.cache.org_sources = None;
    engine.cache.last_org_report = None;
    engine.cache.org_last_error = None;
    engine.cache.org_scope = None;
    engine.cache.org_devices = None;
    engine.save_cache_best_effort();
}

/// Show the settings window (tray "설정" / Cmd+,).
#[tauri::command]
pub fn open_settings(app: AppHandle) -> Result<(), String> {
    let Some(w) = app.get_webview_window("settings") else {
        return Err("settings window not found".into());
    };
    w.show().map_err(|e| e.to_string())?;
    w.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// Reveal the local log folder in Finder/Explorer so a user can grab the logs.
#[tauri::command]
pub fn open_log_dir() -> Result<(), String> {
    let dir = crate::logging::log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(target_os = "windows")]
    let opener = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(&dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

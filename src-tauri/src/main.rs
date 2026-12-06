#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use quark_agent::host::ToolHost;
use quark_agent::runtime::AgentRuntime;
use quark_core::{Core, Error, Result};
use quark_transfer::TransferManager;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tauri::{Emitter, Manager};

mod desktop_locale;
mod profile_location;
use desktop_locale::text as native_text;

#[cfg(target_os = "linux")]
mod linux_desktop;

#[derive(Clone)]
struct State {
    core: Core,
    transfers: TransferManager,
    /// Agent 子系统（工具层 + 网关 + 内置对话）。
    agent: Arc<AgentRuntime>,
    login: Arc<AtomicBool>,
    logging_out: Arc<AtomicBool>,
    login_generation: Arc<AtomicU64>,
    account_control: Arc<tokio::sync::Mutex<()>>,
    last_unarchive: Arc<std::sync::Mutex<Option<(u64, Value)>>>,
    profile_location: Arc<profile_location::ProfileLocation>,
    #[cfg(target_os = "linux")]
    linux_runtime: Value,
    _profile_lock: Arc<std::fs::File>,
}

fn shell_error(e: impl std::fmt::Display) -> Error {
    Error::new("SYSTEM", e.to_string())
}

fn file_action_error(action: &str, error: &std::io::Error) -> Error {
    use std::io::ErrorKind;
    let reason = match error.kind() {
        ErrorKind::NotFound => native_text("not_found"),
        ErrorKind::PermissionDenied => native_text("denied"),
        ErrorKind::AlreadyExists => native_text("exists"),
        ErrorKind::InvalidInput => native_text("invalid"),
        _ => native_text("other"),
    };
    let message = match error.raw_os_error() {
        Some(code) => format!("{action}: {reason} ({code})"),
        None => format!("{action}: {reason}"),
    };
    Error::new("SYSTEM", message)
}

fn is_local_origin(window: &tauri::WebviewWindow) -> bool {
    window.url().is_ok_and(|u| {
        u.scheme() == "tauri"
            || u.scheme() == "qdl-ui"
            || ((u.scheme() == "http" || u.scheme() == "https")
                && matches!(u.host_str(), Some("tauri.localhost" | "qdl-ui.localhost")))
    })
}

fn trusted(window: &tauri::WebviewWindow) -> bool {
    window.label() == "main" && is_local_origin(window)
}

fn trusted_floating(window: &tauri::WebviewWindow, method: &str) -> bool {
    matches!(window.label(), "float-ball" | "float-unarchive")
        && is_local_origin(window)
        && matches!(
            method,
            "app.openView"
                | "float.close"
                | "float.unarchiveState"
                | "settings.get"
                | "transfer.list"
                | "transfer.activity"
        )
}

fn sync_floating_window(app: &tauri::AppHandle, label: &str, enabled: bool) {
    if !enabled {
        if let Some(w) = app.get_webview_window(label) {
            let _ = w.close();
        }
        return;
    }
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.show();
        return;
    }
    let (page, title, width, height, setting_key) = match label {
        "float-ball" => ("float-ball.html", "传输悬浮球", 242.0, 62.0, "floatingTransferBall"),
        "float-unarchive" => (
            "float-unarchive.html",
            "云解压悬浮窗",
            328.0,
            172.0,
            "floatingUnarchiveWindow",
        ),
        _ => return,
    };
    if let Ok(win) = tauri::WebviewWindowBuilder::new(
        app,
        label,
        tauri::WebviewUrl::App(page.into()),
    )
    .title(title)
    .inner_size(width, height)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .build()
    {
        let close_app = app.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                if let Some(st) = close_app.try_state::<State>() {
                    if st
                        .core
                        .settings()
                        .get(setting_key)
                        .and_then(|v| v.as_bool())
                        == Some(true)
                    {
                        let _ = st.core.set_settings(json!({ setting_key: false }));
                        let _ = close_app.emit_to("main", "qk:settings-sync", st.core.settings());
                    }
                }
            }
        });
    }
}

#[tauri::command]
async fn qk_call(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, State>,
    method: String,
    params: Value,
) -> Result<Value> {
    if !trusted(&window) && !trusted_floating(&window, &method) {
        return Err(Error::new("FORBIDDEN", "只允许应用主界面调用"));
    }
    let result = qk_call_inner(&window, &app, &state, &method, params).await;
    result
}

#[cfg(target_os = "macos")]
fn read_clipboard_text_native() -> String {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("/usr/bin/pbpaste")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };
    let mut buf = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(16 * 1024).read_to_end(&mut buf);
    }
    let _ = child.wait();
    String::from_utf8_lossy(&buf).chars().take(4096).collect()
}

#[cfg(target_os = "windows")]
fn read_clipboard_text_native() -> String {
    const CF_UNICODETEXT: u32 = 13;
    const MAX_WCHARS: usize = 8192;
    extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut std::ffi::c_void;
        fn GlobalLock(hmem: *mut std::ffi::c_void) -> *const u16;
        fn GlobalUnlock(hmem: *mut std::ffi::c_void) -> i32;
    }
    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return String::new();
        }
        let _guard = ClipboardGuard;
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return String::new();
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < MAX_WCHARS && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice).chars().take(4096).collect();
        GlobalUnlock(handle);
        text
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn read_clipboard_text_native() -> String {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let try_cmd = |bin: &str, args: &[&str]| -> Option<String> {
        let mut child = Command::new(bin)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut buf = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let _ = stdout.take(16 * 1024).read_to_end(&mut buf);
        }
        let status = child.wait().ok()?;
        status
            .success()
            .then(|| String::from_utf8_lossy(&buf).chars().take(4096).collect())
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
        if let Some(text) = try_cmd("wl-paste", &["--no-newline", "--type", "text/plain"]) {
            return text;
        }
    }
    try_cmd("xclip", &["-o", "-selection", "clipboard"])
        .or_else(|| try_cmd("xsel", &["-ob"]))
        .unwrap_or_default()
}

async fn qk_call_inner(
    window: &tauri::WebviewWindow,
    app: &tauri::AppHandle,
    state: &tauri::State<'_, State>,
    method: &str,
    params: Value,
) -> Result<Value> {
    if method == "app.quit" {
        app.exit(0);
        return Ok(Value::Null);
    }
    if method == "clipboard.readText" {
        let text = tokio::time::timeout(
            Duration::from_millis(600),
            tokio::task::spawn_blocking(read_clipboard_text_native),
        )
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or_default();
        return Ok(json!({ "text": text }));
    }
    if method == "app.openView" {
        if let Some(main_win) = app.get_webview_window("main") {
            let _ = main_win.unminimize();
            let _ = main_win.show();
            let _ = main_win.set_focus();
        }
        let _ = app.emit_to("main", "qk:open-view", params);
        return Ok(json!({ "ok": true }));
    }
    if method == "float.close" {
        let target = params["target"].as_str().unwrap_or("");
        let (label, setting_key) = match target {
            "ball" => ("float-ball", "floatingTransferBall"),
            "unarchive" => ("float-unarchive", "floatingUnarchiveWindow"),
            _ => return Err(Error::new("INVALID_ARG", "未知悬浮窗标识")),
        };
        let _account_guard = state.account_control.lock().await;
        let _ = state.core.set_settings(json!({ setting_key: false }));
        if target == "unarchive" {
            reset_unarchive_progress(app, state);
        }
        sync_floating_window(app, label, false);
        let _ = app.emit_to("main", "qk:settings-sync", state.core.settings());
        return Ok(json!({ "ok": true }));
    }
    if matches!(method, "float.unarchiveSession" | "float.unarchiveProgress" | "float.unarchiveState") {
        let _account_guard = state.account_control.lock().await;
        if state.login.load(Ordering::SeqCst)
            || state.logging_out.load(Ordering::SeqCst)
            || state.core.account_key().is_none()
        {
            return Ok(Value::Null);
        }
        let generation = state.core.session_generation();
        if method == "float.unarchiveSession" {
            return Ok(json!(generation));
        }
        if method == "float.unarchiveState" {
            let cached = state.last_unarchive.lock().ok();
            return Ok(cached
                .as_deref()
                .and_then(Option::as_ref)
                .filter(|(owner, _)| *owner == generation)
                .map_or(Value::Null, |(_, progress)| progress.clone()));
        }
        let progress = &params["progress"];
        let state_name = progress["state"].as_str();
        if params["generation"].as_u64() != Some(generation)
            || !matches!(state_name, Some("running" | "done" | "error"))
        {
            return Ok(Value::Null);
        }
        let enabled = state
            .core
            .settings()
            .get("floatingUnarchiveWindow")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if enabled {
            if let Ok(mut guard) = state.last_unarchive.lock() {
                *guard = (state_name == Some("running")).then(|| (generation, progress.clone()));
            }
            sync_floating_window(app, "float-unarchive", true);
            let _ = app.emit_to("float-unarchive", "qk:unarchive-progress", progress);
        }
        return Ok(json!({ "ok": true }));
    }
    if method == "app.info" {
        #[cfg(target_os = "linux")]
        let linux_runtime = &state.linux_runtime;
        #[cfg(not(target_os = "linux"))]
        let linux_runtime = &Value::Null;
        return Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "runtime": "Tauri 2 + Rust",
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "engineKind": state.transfers.engine_kind(),
            "linuxRuntime": linux_runtime,
        }));
    }
    if method == "app.profileInfo" {
        return Ok(state.profile_location.info());
    }
    if method == "app.scheduleProfileMove" {
        let target = match params.get("target") {
            Some(Value::Null) => None,
            Some(Value::String(path)) => Some(PathBuf::from(path)),
            _ => return Err(Error::new("INVALID_ARG", "请选择资料目录或取消迁移")),
        };
        let profile = state.profile_location.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            profile.schedule(target.as_deref())?;
            Ok(profile.info())
        })
        .await
        .map_err(shell_error)?;
    }
    if method == "auth.login" {
        let res = login(app.clone(), state.inner().clone()).await;
        if res.is_ok() {
            state.transfers.notify_change();
        }
        return res;
    }
    if (state.login.load(Ordering::SeqCst) || state.logging_out.load(Ordering::SeqCst))
        && matches!(
            method,
            "transfer.upload"
                | "transfer.download"
                | "transfer.resume"
                | "transfer.retry"
                | "transfer.resumeAll"
                | "transfer.retryFailed"
        )
    {
        return Err(Error::new("CONFLICT", "账号状态切换中，请稍后再启动传输"));
    }
    if method.starts_with("dialog.") {
        return dialog(app, window, method, params).await;
    }
    if method == "transfer.openItem" {
        let id = params["id"].as_str().unwrap_or_default();
        let task = state.transfers.task_status(id)?;
        let local_path = task["localPath"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let local_dir = task["localDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let path = match (local_path, local_dir) {
            (Some(p), _) if p.exists() => p,
            (_, Some(d)) if d.exists() => d,
            (Some(p), _) => p,
            (None, Some(d)) => d,
            (None, None) => return Err(Error::new("NOT_FOUND", "本地路径不存在")),
        };
        return open_local(path, true).await;
    }
    struct LogoutGuard(Arc<AtomicBool>);
    impl Drop for LogoutGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let (_account_guard, _logout_guard) = if method == "auth.logout" {
        state.logging_out.store(true, Ordering::SeqCst);
        let guard = LogoutGuard(state.logging_out.clone());
        state.login_generation.fetch_add(1, Ordering::SeqCst);
        (Some(state.account_control.lock().await), Some(guard))
    } else if method == "settings.set" && params.get("floatingUnarchiveWindow").is_some() {
        (Some(state.account_control.lock().await), None)
    } else {
        (None, None)
    };
    if method == "auth.logout" {
        reset_unarchive_progress(app, state);
        if let Some(login) = app.get_webview_window("login") {
            let _ = login.clear_all_browsing_data();
            let _ = login.close();
        }
        state.transfers.pause_all().await?;
    }
    let ai_beta_patched = method == "settings.set" && params.get("aiBetaEnabled").is_some();
    let result = if method.starts_with("agent.") || method.starts_with("chat.") {
        // 事件回调：对话过程中的工具进度实时推送到界面（事件不含凭据）。
        let event_handle = app.clone();
        let event: quark_agent::chat::EventCallback = Arc::new(move |ev: Value| {
            let _ = event_handle.emit_to("main", "qk:chat-event", ev);
        });
        state
            .agent
            .handle(method, params, Some(event))
            .await
            .map_err(|e| {
                // ① code：raw_code（白名单上游语义，如 NEED_LOGIN）优先——
                //    保证下方 NEED_LOGIN → qk:auth-changed 重新登录链路对 agent/chat 失败同样生效；
                //    其余用 AGENT_ 前缀稳定码。② core::Error 无 hint 字段：操作提示并入 message
                //    （渲染层展示 message），避免「只读模式不能写」这类可操作指引丢失。
                let code_out = e.raw_code.clone().unwrap_or_else(|| e.code.as_str().to_string());
                let mut message = e.message.clone();
                if let Some(h) = &e.hint {
                    message.push_str("（提示：");
                    message.push_str(h);
                    message.push('）');
                }
                if let Some(u) = &e.upstream_message {
                    message.push_str(&format!("（上游：{u}）"));
                }
                Error::new(code_out, message)
            })
    } else if method.starts_with("transfer.") {
        state.transfers.call(method, params).await
    } else {
        state.core.call(method, params).await
    };
    if method == "auth.logout" && result.is_ok() {
        // 必须在 state.core.call("auth.logout") 递增 session_generation 之后再清空 Agent 内存态，
        // 消除在途 chat.send() 在登出窗口内回写旧账号消息的竞态。
        state.agent.reset_for_account_change();
        state.transfers.notify_change();
    }
    if method == "settings.set" {
        if let Ok(ref saved) = result {
            state.transfers.notify_scheduler();
            if ai_beta_patched {
                if saved.get("aiBetaEnabled").and_then(|v| v.as_bool()) == Some(true) {
                    state.agent.boot().await;
                } else {
                    state.agent.suspend_gateway().await;
                }
            }
            if let Some(ball) = saved.get("floatingTransferBall").and_then(|v| v.as_bool()) {
                sync_floating_window(app, "float-ball", ball);
            }
            if let Some(unarch) = saved.get("floatingUnarchiveWindow").and_then(|v| v.as_bool()) {
                if !unarch {
                    reset_unarchive_progress(app, state);
                }
                sync_floating_window(app, "float-unarchive", unarch);
            }
            if let Some(theme) = saved.get("theme").and_then(|v| v.as_str()) {
                let _ = app.emit_to("float-ball", "qk:theme-changed", theme);
                let _ = app.emit_to("float-unarchive", "qk:theme-changed", theme);
            }
        }
    }
    if method.starts_with("auth.")
        || result
            .as_ref()
            .err()
            .is_some_and(|e| e.code == "NEED_LOGIN")
    {
        if let Ok(auth) = state.core.call("auth.status", Value::Null).await {
            let _ = app.emit_to("main", "qk:auth-changed", auth);
        }
    }
    result
}

fn reset_unarchive_progress(app: &tauri::AppHandle, state: &State) {
    if let Ok(mut cached) = state.last_unarchive.lock() {
        *cached = None;
    }
    let _ = app.emit_to("float-unarchive", "qk:unarchive-progress", Value::Null);
}

async fn login(app: tauri::AppHandle, state: State) -> Result<Value> {
    if state.login.swap(true, Ordering::SeqCst) {
        if let Some(window) = app.get_webview_window("login") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        let mut auth = state.core.call("auth.status", Value::Null).await?;
        auth["loginPending"] = json!(true);
        return Ok(auth);
    }
    struct Reset(Arc<AtomicBool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _reset = Reset(state.login.clone());
    state.transfers.pause_all().await?;
    let generation = state.login_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        "login",
        tauri::WebviewUrl::External("https://pan.quark.cn/".parse().unwrap()),
    )
    .title(native_text("login"))
    .inner_size(1000., 760.)
    .incognito(true)
    .on_navigation(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|h| {
                h == "quark.cn" || h.ends_with(".quark.cn") || h == "uc.cn" || h.ends_with(".uc.cn")
            })
    })
    .build()
    .map_err(shell_error)?;
    let is_current_login = || {
        app.get_webview_window("login").is_some()
            && state.login_generation.load(Ordering::SeqCst) == generation
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let result=async {
        let mut last=String::new();
        while tokio::time::Instant::now()<deadline {
            if !is_current_login() { return Err(Error::new("ABORTED", "登录已取消")); }
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if !is_current_login() { return Err(Error::new("ABORTED", "登录已取消")); }
            let w = window.clone();
            // Cookie APIs may block on WebView2; never call them on the UI thread.
            let cookies = tauri::async_runtime::spawn_blocking(move || w.cookies())
                .await
                .map_err(shell_error)?;
            if !is_current_login() { return Err(Error::new("ABORTED", "登录已取消")); }
            let cookies = cookies.map_err(shell_error)?;
            let items:Vec<Value>=cookies.iter().filter(|c|{
                let d=c.domain().unwrap_or("").trim_start_matches('.').to_ascii_lowercase();
                d=="quark.cn"||d.ends_with(".quark.cn")
            }).map(|c|json!({"name":c.name(),"value":c.value(),"domain":c.domain(),"path":c.path().unwrap_or("/"),"httpOnly":c.http_only().unwrap_or(false),"secure":c.secure().unwrap_or(false),"expires":c.expires_datetime().map(|t|t.unix_timestamp())})).collect();
            let header=Core::cookies_for_api(Value::Array(items.clone()))?;
            if header.is_empty()||header==last {continue;}
            let Ok(mut cookie_hdr) = tauri::http::HeaderValue::from_str(&header) else {
                continue;
            };
            cookie_hdr.set_sensitive(true);
            let response=state.core.http_client().get("https://drive-pc.quark.cn/1/clouddrive/config?pr=ucpro&fr=pc")
                .query(&[("uc_param_str",quark_core::UC_PARAMS),("device_model","pc")])
                .header("cookie",cookie_hdr).header("referer","https://pan.quark.cn/").header("origin","https://pan.quark.cn")
                .timeout(Duration::from_secs(20)).send().await;
            if let Ok(response)=response {
                if response.status().as_u16()==401 {last=header.clone();}
                if response.status().is_success() {
                if let Ok(envelope)=response.json::<Value>().await {
                    let biz_code = envelope["code"].as_i64().or_else(|| envelope["code"].as_str().and_then(|s| s.parse().ok()));
                    if biz_code == Some(31001) {
                        last = header.clone();
                        continue;
                    }
                    if biz_code == Some(0) {
                    let _account_guard=state.account_control.lock().await;
                    if app.get_webview_window("login").is_none() || state.login_generation.load(Ordering::SeqCst)!=generation {return Err(Error::new("ABORTED","登录已取消"));}
                    state.transfers.pause_all().await?;
                    state.core.replace_cookies(Value::Array(items))?;
                    reset_unarchive_progress(&app, &state);
                    state.agent.reset_for_account_change();
                    let verify_res = state.core.call("auth.verify",Value::Null).await;
                    if verify_res.is_err() {
                        if let Ok(auth) = state.core.call("auth.status", Value::Null).await {
                            let _ = app.emit_to("main", "qk:auth-changed", &auth);
                        }
                        verify_res?;
                    }
                    let _=state.core.call("auth.getUserInfo",Value::Null).await;
                    let auth=state.core.call("auth.status",Value::Null).await?;
                    if state.login_generation.load(Ordering::SeqCst)!=generation {return Err(Error::new("ABORTED","登录已取消"));}
                    let _=app.emit_to("main","qk:auth-changed",&auth);
                    #[cfg(debug_assertions)]
                    if let Some(path)=std::env::var_os("QK_AUTH_REPORT") {
                        let _=std::fs::write(path,serde_json::to_vec(&json!({"loggedIn":auth["loggedIn"],"identified":state.core.account_key().is_some()})).unwrap_or_default());
                    }
                    return Ok(auth);
                }}
            }}
        }
        Err(Error::new("TIMEOUT","登录超时，请重新扫码"))
    }.await;
    let _ = window.clear_all_browsing_data();
    let _ = window.close();
    result
}

#[cfg(any(target_os = "windows", test))]
fn windows_explorer_select_arg(path: &std::path::Path) -> Result<String> {
    let raw_cow = path.to_string_lossy();
    let normalized = if let Some(rest) = raw_cow.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw_cow.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw_cow.into_owned()
    };
    let raw = normalized.as_str();
    if raw.is_empty()
        || raw.contains('"')
        || raw.contains('\0')
        || raw.contains('\r')
        || raw.contains('\n')
    {
        return Err(Error::new(
            "INVALID_ARG",
            "路径包含非法字符，无法在资源管理器中定位",
        ));
    }
    // 剥离非根路径的尾随反斜杠/斜杠，避免 `...\"` 触发 Windows CommandLineToArgvW 引号转义。
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // 盘符根（如 C:\）不含空格/逗号，直接不加引号传 /select,C:\ 避免尾部裸 \" 转义。
        return Ok(format!("/select,{trimmed}\\"));
    }
    if trimmed.is_empty() {
        return Err(Error::new(
            "INVALID_ARG",
            "路径无效，无法在资源管理器中定位",
        ));
    }
    Ok(format!("/select,\"{trimmed}\""))
}

#[cfg(any(target_os = "windows", test))]
fn windows_explorer_exit_ok(code: Option<i32>) -> bool {
    // Windows explorer.exe 委派给已运行外壳进程时正常返回退出码 1。
    matches!(code, Some(0) | Some(1))
}

async fn open_local(path: PathBuf, reveal: bool) -> Result<Value> {
    let action = native_text(if reveal { "reveal" } else { "open" });
    if !path.is_absolute() || !path.try_exists().map_err(|e| file_action_error(action, &e))? {
        return Err(Error::new("NOT_FOUND", native_text("not_found")));
    }
    #[cfg(target_os = "linux")]
    if reveal && linux_desktop::show_item(&path).await.is_ok() {
        return Ok(Value::Null);
    }
    tauri::async_runtime::spawn_blocking(move || {
        if reveal {
            #[cfg(target_os = "macos")]
            {
                let status = std::process::Command::new("/usr/bin/open")
                    .arg("-R")
                    .arg(&path)
                    .status()
                    .map_err(|e| file_action_error(action, &e))?;
                if !status.success() {
                    return Err(Error::new(
                        "SYSTEM",
                        status.code().map_or_else(|| action.to_string(), |code| format!("{action} ({code})")),
                    ));
                }
                return Ok(());
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                let arg = windows_explorer_select_arg(&path)?;
                let status = std::process::Command::new("explorer")
                    .raw_arg(&arg)
                    .status()
                    .map_err(|e| file_action_error(action, &e))?;
                if !(status.success() || windows_explorer_exit_ok(status.code())) {
                    return Err(Error::new(
                        "SYSTEM",
                        status.code().map_or_else(|| action.to_string(), |code| format!("{action} ({code})")),
                    ));
                }
                return Ok(());
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let folder = if path.is_dir() {
                    path.as_path()
                } else {
                    path.parent().unwrap_or(&path)
                };
                return open::that(folder).map_err(|e| file_action_error(action, &e));
            }
        }
        open::that(path).map_err(|e| file_action_error(action, &e))
    })
    .await
    .map_err(|_| Error::new("SYSTEM", action))??;
    Ok(Value::Null)
}

async fn dialog(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    method: &str,
    params: Value,
) -> Result<Value> {
    if matches!(method, "dialog.openPath" | "dialog.showInFolder") {
        return open_local(
            PathBuf::from(params["path"].as_str().unwrap_or("")),
            method == "dialog.showInFolder",
        )
        .await;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = window;
        return linux_desktop::dialog(app, method, params).await;
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        platform_dialog(window, method, params).await
    }
}

#[cfg(not(target_os = "linux"))]
async fn platform_dialog(
    window: &tauri::WebviewWindow,
    method: &str,
    params: Value,
) -> Result<Value> {
    let picker = |title| {
        let mut picker = rfd::AsyncFileDialog::new().set_parent(window).set_title(title);
        if let Some(p) = params["defaultPath"].as_str().filter(|s| !s.is_empty()) {
            picker = picker.set_directory(p);
        }
        picker
    };
    match method {
        "dialog.pickFiles" => Ok(json!(picker(native_text("pick_files"))
            .pick_files()
            .await
            .unwrap_or_default()
            .iter()
            .map(|h| h.path().to_string_lossy().to_string())
            .collect::<Vec<_>>())),
        "dialog.pickDirs" => Ok(json!(picker(desktop_locale::pick_dirs_title(&params))
            .pick_folders()
            .await
            .unwrap_or_default()
            .iter()
            .map(|h| h.path().to_string_lossy().to_string())
            .collect::<Vec<_>>())),
        "dialog.saveDir" => Ok(json!(picker(desktop_locale::directory_picker_title(&params))
            .pick_folder()
            .await
            .map(|h| h.path().to_string_lossy().to_string()))),
        "dialog.confirm" => {
            let (title, message, detail) = desktop_locale::confirmation(&params);
            #[cfg(target_os = "macos")]
            let ok = desktop_locale::macos_text("Common", "OK", native_text("ok"));
            #[cfg(target_os = "macos")]
            let buttons = rfd::MessageButtons::OkCancelCustom(
                ok.clone(),
                desktop_locale::macos_text("Common", "Cancel", native_text("cancel")),
            );
            #[cfg(not(target_os = "macos"))]
            let buttons = rfd::MessageButtons::OkCancel;
            let result = rfd::AsyncMessageDialog::new()
                .set_parent(window)
                .set_title(title)
                .set_description(if detail.is_empty() { message.to_owned() } else { format!("{message}\n{detail}") })
                .set_buttons(buttons)
                .show()
                .await;
            #[cfg(target_os = "macos")]
            let confirmed = matches!(result, rfd::MessageDialogResult::Custom(label) if label == ok);
            #[cfg(not(target_os = "macos"))]
            let confirmed = result == rfd::MessageDialogResult::Ok;
            Ok(json!(confirmed))
        }
        _ => Err(Error::new("INVALID_ARG", "未知系统操作")),
    }
}

#[tauri::command]
async fn smoke_report(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    report: Value,
) -> Result<()> {
    if !cfg!(debug_assertions) || !trusted(&window) {
        return Err(Error::new("FORBIDDEN", "仅开发验收可用"));
    }
    if let Some(path) = std::env::var_os("QK_SMOKE_REPORT") {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&report).map_err(shell_error)?,
        )
        .map_err(shell_error)?;
        if std::env::var_os("QK_SMOKE_EXIT").is_some() {
            app.exit(0);
        }
    }
    Ok(())
}

fn show_startup_notice(title: &str, message: &str, is_error: bool) {
    eprintln!("[quark-drive-lite] {title}: {message}");
    if std::env::var_os("QK_SMOKE_REPORT").is_some() {
        return;
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        let buttons = rfd::MessageButtons::OkCustom(desktop_locale::macos_text(
            "Common", "OK", native_text("ok"),
        ));
        #[cfg(not(target_os = "macos"))]
        let buttons = rfd::MessageButtons::Ok;
        rfd::MessageDialog::new()
            .set_title(title)
            .set_description(message)
            .set_level(if is_error {
                rfd::MessageLevel::Error
            } else {
                rfd::MessageLevel::Info
            })
            .set_buttons(buttons)
            .show();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = is_error;
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name", "Quark Drive Lite"])
            .arg(title)
            .arg(message)
            .status();
    }
}

fn exit_startup_gracefully(app: &tauri::App, already_running: bool, message: &str) -> ! {
    if let Some(main_win) = app.get_webview_window("main") {
        let _ = main_win.hide();
    }
    show_startup_notice(
        native_text(if already_running { "running_title" } else { "error_title" }),
        message,
        !already_running,
    );
    std::process::exit(if already_running { 0 } else { 1 });
}

fn main() {
    #[cfg(target_os = "linux")]
    linux_desktop::configure_rendering();
    let context=tauri::generate_context!();
    #[cfg(debug_assertions)]
    let context = {
        let mut context = context;
        if std::env::var_os("QK_SMOKE_REPORT").is_some()
            && std::env::var_os("QK_SMOKE_DESKTOP").is_none()
            && std::env::var_os("QK_SMOKE_VISIBLE").is_none()
        {
            for window in &mut context.config_mut().app.windows {
                window.visible = false;
                window.focus = false;
            }
        }
        context
    };
    let app = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![qk_call, smoke_report])
        .setup(move |app| {
            let install_menu = || -> tauri::Result<()> {
                #[cfg(target_os = "macos")]
                let file_label = desktop_locale::macos_text("MenuCommands", "File", native_text("file"));
                #[cfg(not(target_os = "macos"))]
                let file_label = native_text("file");
                let file_menu = tauri::menu::SubmenuBuilder::new(app, file_label)
                    .quit_with_text(native_text("quit"))
                    .build()?;
                #[cfg(target_os = "macos")]
                let app_menu = {
                    let menu_text = |key, fallback| desktop_locale::macos_text("MenuCommands", key, native_text(fallback));
                    let edit_menu = tauri::menu::SubmenuBuilder::new(app, native_text("edit"))
                        .undo_with_text(native_text("undo"))
                        .redo_with_text(native_text("redo"))
                        .separator()
                        .cut_with_text(menu_text("Cut", "cut"))
                        .copy_with_text(menu_text("Copy", "copy"))
                        .paste_with_text(menu_text("Paste", "paste"))
                        .select_all_with_text(menu_text("Select All", "select_all"))
                        .build()?;
                    tauri::menu::MenuBuilder::new(app)
                        .item(&file_menu)
                        .item(&edit_menu)
                        .build()?
                };
                #[cfg(not(target_os = "macos"))]
                let app_menu = tauri::menu::MenuBuilder::new(app)
                    .item(&file_menu)
                    .build()?;
                app.set_menu(app_menu).map(|_| ())
            };
            if install_menu().is_err() {
                exit_startup_gracefully(app, false, native_text("desktop_init"));
            }
            let override_path = std::env::var_os("QK_PROFILE_DIR").map(PathBuf::from);
            let default = app.path().app_data_dir().unwrap_or_else(|_| {
                exit_startup_gracefully(app, false, native_text("profile_path"));
            });
            let config = app.path().app_config_dir().unwrap_or_else(|_| {
                exit_startup_gracefully(app, false, native_text("profile_path"));
            });
            let mut profile_location = profile_location::ProfileLocation::open(default, config, override_path)
                .unwrap_or_else(|err| {
                    if err.code == "PROFILE_IN_USE" {
                        exit_startup_gracefully(app, true, native_text("running_body"));
                    }
                    exit_startup_gracefully(app, false, &err.message);
                });
            let profile = profile_location.path().to_owned();
            if let Ok(meta) = std::fs::symlink_metadata(&profile) {
                if !meta.file_type().is_dir() {
                    exit_startup_gracefully(app, false, native_text("profile_type"));
                }
            }
            if let Err(e) = std::fs::create_dir_all(&profile) {
                exit_startup_gracefully(app, false, &file_action_error(native_text("profile_create"), &e).message);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) =
                    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700))
                {
                    exit_startup_gracefully(app, false, &file_action_error(native_text("profile_permissions"), &e).message);
                }
            }
            let profile_lock = profile_location::lock(&profile.join("app.lock")).unwrap_or_else(|err| {
                if err.code == "PROFILE_IN_USE" {
                    exit_startup_gracefully(app, true, native_text("running_body"));
                }
                exit_startup_gracefully(app, false, &err.message);
            });
            let profile_lock = profile_location.apply_pending(profile_lock);
            let profile = profile_location.path().to_owned();
            let core = match Core::open(profile.clone()) {
                Ok(c) => c,
                Err(e) => exit_startup_gracefully(app, false, &format!("{} ({})", native_text("core_init"), e.code)),
            };
            let transfers = match TransferManager::open(core.clone()) {
                Ok(t) => t,
                Err(e) => exit_startup_gracefully(app, false, &format!("{} ({})", native_text("transfer_init"), e.code)),
            };
            // Agent 子系统：工具宿主 = 真实 Core/TransferManager；generation 供会话绑定。
            let host = ToolHost::new(core.clone(), transfers.clone());
            let generation_core = core.clone();
            let agent = match AgentRuntime::new(
                profile.clone(),
                host,
                Arc::new(move || generation_core.session_generation()),
            ) {
                Ok(a) => a,
                Err(e) => exit_startup_gracefully(app, false, &e.message),
            };
            let state = State {
                core,
                transfers: transfers.clone(),
                agent: agent.clone(),
                login: Arc::new(AtomicBool::new(false)),
                logging_out: Arc::new(AtomicBool::new(false)),
                login_generation: Arc::new(AtomicU64::new(0)),
                account_control: Arc::new(tokio::sync::Mutex::new(())),
                last_unarchive: Arc::new(std::sync::Mutex::new(None)),
                profile_location: Arc::new(profile_location),
                #[cfg(target_os = "linux")]
                linux_runtime: linux_desktop::runtime_info(),
                _profile_lock: Arc::new(profile_lock),
            };
            let main_window = app
                .get_webview_window("main")
                .unwrap_or_else(|| exit_startup_gracefully(app, false, native_text("desktop_init")));
            let close_handle = app.handle().clone();
            main_window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    close_handle.exit(0);
                }
            });
            app.manage(state.clone());
            let init_settings = state.core.settings();
            if init_settings["floatingTransferBall"].as_bool() == Some(true) {
                sync_floating_window(app.handle(), "float-ball", true);
            }
            if init_settings["aiBetaEnabled"].as_bool() == Some(true) {
                tauri::async_runtime::spawn(async move {
                    agent.boot().await;
                });
            }
            #[cfg(debug_assertions)]
            if std::env::var_os("QK_LOGIN_ON_START").is_some() {
                let login_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Err(e) = login(login_handle.clone(), state).await {
                        let _ = login_handle.emit_to(
                            "main",
                            "qk:toast",
                            json!({"level":"error","message":e.message}),
                        );
                    }
                });
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut last_rev = transfers.revision();
                let mut last_emit = tokio::time::Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(tokio::time::Instant::now);
                loop {
                    let next_rev = transfers.wait_change(last_rev).await;
                    let elapsed = last_emit.elapsed();
                    if elapsed < Duration::from_millis(150) {
                        tokio::time::sleep(Duration::from_millis(150) - elapsed).await;
                    }
                    last_rev = transfers.revision().max(next_rev);
                    let _ = handle.emit_to("main", "qk:transfer-revision", last_rev);
                    if handle.get_webview_window("float-ball").is_some() {
                        let _ = handle.emit_to("float-ball", "qk:transfer-activity", transfers.activity());
                    }
                    last_emit = tokio::time::Instant::now();
                }
            });
            #[cfg(debug_assertions)]
            if std::env::var_os("QK_SMOKE_REPORT").is_some() {
                let w = app.get_webview_window("main").unwrap();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    let source = std::env::var("QK_SMOKE_SOURCE").unwrap_or_default();
                    let desktop = std::env::var_os("QK_SMOKE_DESKTOP").is_some();
                    let _ = w.eval(format!(
                        "window.__qkSmokeRoot={}; window.__qkSmokeDesktop={desktop};\n{}",
                        json!(source),
                        include_str!("smoke.js")
                    ));
                });
            }
            Ok(())
        })
        .build(context);
    let app = match app {
        Ok(app) => app,
        Err(_) => {
            show_startup_notice(native_text("error_title"), native_text("desktop_init"), true);
            std::process::exit(1);
        }
    };
    app.run({
            let shutting_down = Arc::new(AtomicBool::new(false));
            let shutdown_done = Arc::new(AtomicBool::new(false));
            move |app, event| {
                if let tauri::RunEvent::ExitRequested { api, .. } = event {
                    // 清理未完成前持续拦截重复退出请求（例如连续 Cmd+Q / 关窗），防止绕过优雅关闭。
                    if !shutdown_done.load(Ordering::SeqCst) {
                        api.prevent_exit();
                        if !shutting_down.swap(true, Ordering::SeqCst) {
                            if let Some(main_win) = app.get_webview_window("main") {
                                let _ = main_win.hide();
                            }
                            sync_floating_window(app, "float-ball", false);
                            sync_floating_window(app, "float-unarchive", false);
                            let handle = app.clone();
                            let manager = app.state::<State>().transfers.clone();
                            let agent = app.state::<State>().agent.clone();
                            let done = shutdown_done.clone();
                            tauri::async_runtime::spawn(async move {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(8),
                                    manager.pause_all(),
                                )
                                .await;
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    manager.flush_pending(),
                                )
                                .await;
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    agent.gateway.stop(),
                                )
                                .await;
                                done.store(true, Ordering::SeqCst);
                                handle.exit(0);
                            });
                        }
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{windows_explorer_exit_ok, windows_explorer_select_arg};
    use std::path::Path;

    #[test]
    fn explorer_select_arg_handles_spaces_commas_trailing_slashes_roots_and_rejects_bad_chars() {
        let with_space_comma = Path::new(r"C:\Users\Alice Smith\Docs,2026\report 1.pdf");
        assert_eq!(
            windows_explorer_select_arg(with_space_comma).unwrap(),
            r#"/select,"C:\Users\Alice Smith\Docs,2026\report 1.pdf""#
        );
        // 尾随反斜杠应被剥离，避免触发 CommandLineToArgvW 引号转义
        assert_eq!(
            windows_explorer_select_arg(Path::new(r"C:\Users\")).unwrap(),
            r#"/select,"C:\Users""#
        );
        assert_eq!(
            windows_explorer_select_arg(Path::new(r"C:\Users\Alice Smith\\\")).unwrap(),
            r#"/select,"C:\Users\Alice Smith""#
        );
        // 盘符根目录不使用尾部裸 \"
        assert_eq!(
            windows_explorer_select_arg(Path::new(r"C:\")).unwrap(),
            r"/select,C:\"
        );
        // 拒绝内嵌引号、换行、回车与 NUL
        for bad in [
            r#"C:\Users\bad"name.txt"#,
            "C:\\Users\\bad\nname.txt",
            "C:\\Users\\bad\rname.txt",
            "C:\\Users\\bad\0name.txt",
        ] {
            assert!(
                windows_explorer_select_arg(Path::new(bad)).is_err(),
                "must reject {bad:?}"
            );
        }
        // Windows explorer.exe 退出码 0 与 1 均视为成功，其余失败
        assert!(windows_explorer_exit_ok(Some(0)));
        assert!(windows_explorer_exit_ok(Some(1)));
        assert!(!windows_explorer_exit_ok(Some(2)));
        assert!(!windows_explorer_exit_ok(None));
    }
}

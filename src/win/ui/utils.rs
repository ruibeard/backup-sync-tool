// ── Utilities ─────────────────────────────────────────────────────────────────
unsafe fn invalidate_bridge(hwnd: HWND) {
    let st = stmut(hwnd);
    let _ = InvalidateRect(hwnd, Some(&st.bridge_rect), TRUE);
    if st.bridge_progress_rect.bottom > st.bridge_progress_rect.top {
        let _ = InvalidateRect(hwnd, Some(&st.bridge_progress_rect), TRUE);
    }
}

unsafe fn update_bridge_display(hwnd: HWND) {
    let st = stmut(hwnd);
    let paired = is_paired(&st.config);
    let auth_fail = st.auth_failure_notified;
    let is_checking = st.sync_status_state == UiSyncState::Checking as usize;
    let is_syncing = st.sync_status_state == UiSyncState::Syncing as usize;

    let folder_missing = st.app.snapshot().folder_state == "missing_folder";
    st.bridge_conn_ok = paired && st.connected && !auth_fail;
    // The name sits above; this line says how the link is (as on macOS).
    st.bridge_conn_label = if !paired {
        "Not connected".to_string()
    } else if auth_fail {
        "Reconnect required".to_string()
    } else if st.bridge_conn_ok {
        "Connected".to_string()
    } else if st.connecting {
        "Connecting...".to_string()
    } else if folder_missing {
        "Watch folder not found".to_string()
    } else {
        "Offline, retrying...".to_string()
    };

    st.bridge_sync_head = if st.config.sync_paused {
        "Paused".to_string()
    } else if auth_fail && !is_syncing && !is_checking {
        "Reconnect required".to_string()
    } else if !paired {
        "Not syncing".to_string()
    } else if is_syncing {
        "Syncing".to_string()
    } else if is_checking {
        "Checking".to_string()
    } else if !st.bridge_conn_ok && !st.connecting {
        st.bridge_conn_label.clone()
    } else {
        "All synced".to_string()
    };

    st.bridge_sync_meta = if st.config.sync_paused {
        "Paused by you\r\nResume from the tray menu".to_string()
    } else if auth_fail && !is_syncing && !is_checking {
        "Assignment invalid\r\nreconnect to resume".to_string()
    } else if !paired {
        "Pair with server\r\nto start backup".to_string()
    } else if is_syncing {
        "Synchronizing\r\nchanges both ways".to_string()
    } else if is_checking {
        "Checking...".to_string()
    } else {
        "Synced".to_string()
    };

    invalidate_bridge(hwnd);
    refresh_setup_guide(hwnd);
    let st = stmut(hwnd);

    let want_band = bridge_show_sync_band(st);
    let has_band = st.bridge_progress_rect.bottom > st.bridge_progress_rect.top;
    if want_band != has_band {
        layout_main(hwnd);
    }
}

unsafe fn restore_pair_idle_controls(hwnd: HWND) {
    let st = stmut(hwnd);
    let paired = is_paired(&st.config);
    let label = if st.auth_failure_notified || paired {
        "Reconnect"
    } else {
        "Connect Server"
    };
    let pair_hwnd = GetDlgItem(hwnd, IDC_PAIR_DEVICE as i32);
    let _ = SetWindowTextW(pair_hwnd, &hstring(label));
    let _ = ShowWindow(pair_hwnd, SW_SHOW);
    update_pair_button_enabled(hwnd);
    layout_main(hwnd);
}

unsafe fn apply_server_readonly(hwnd: HWND) {
    update_server_tooltip(hwnd);
    let st = stmut(hwnd);
    st.min_client_h = required_client_height(st);
    layout_main(hwnd);
    invalidate_bridge(hwnd);
}

unsafe fn start_connection_check(hwnd: HWND) {
    let connected = stmut(hwnd).app.snapshot().hub_connected;
    PostMessageW(
        hwnd,
        WM_APP_CONNECTED,
        WPARAM(usize::from(connected)),
        LPARAM(0),
    )
    .ok();
}

unsafe fn update_pair_button_enabled(hwnd: HWND) {
    let pair_hwnd = GetDlgItem(hwnd, IDC_PAIR_DEVICE as i32);
    if pair_hwnd.0.is_null() {
        return;
    }
    let st = stmut(hwnd);
    let pairing_active = st.pair_cancel.is_some();
    // Not paired: the setup guide has its own buttons.
    let show_pair = !pairing_active && !setup_guide_on(st);
    let _ = ShowWindow(pair_hwnd, if show_pair { SW_SHOW } else { SW_HIDE });
    let _ = EnableWindow(pair_hwnd, show_pair);
    let _ = InvalidateRect(pair_hwnd, None, TRUE);

    let disc_hwnd = GetDlgItem(hwnd, IDC_DISCONNECT_DEVICE as i32);
    if !disc_hwnd.0.is_null() {
        let show_disc = show_pair && is_paired(&st.config);
        let _ = ShowWindow(disc_hwnd, if show_disc { SW_SHOW } else { SW_HIDE });
        let _ = EnableWindow(disc_hwnd, show_disc);
        let _ = InvalidateRect(disc_hwnd, None, TRUE);
    }
    refresh_setup_guide(hwnd);
}

/// While not paired the setup guide fills the window. Keep its words and
/// buttons in step with the folder and pairing state.
unsafe fn refresh_setup_guide(hwnd: HWND) {
    let st = stmut(hwnd);
    if GetDlgItem(hwnd, IDC_SETUP_QR as i32).0.is_null() {
        return;
    }
    let on = setup_guide_on(st);
    let key = if on {
        format!("on|{:?}", setup_guide_for(st))
    } else {
        "off".to_string()
    };
    if st.guide_key == key {
        return;
    }
    let was_on = st.guide_key.starts_with("on|");
    st.guide_key = key;
    if on != was_on {
        // Header, band and list come and go: lay out the whole window.
        layout_main(hwnd);
        return;
    }
    if on {
        place_setup_buttons(hwnd);
        let st = stmut(hwnd);
        let _ = InvalidateRect(hwnd, Some(&st.guide_rect), TRUE);
    }
}

unsafe fn ensure_default_watch_folder(hwnd: HWND) {
    let st = stmut(hwnd);
    if watch_folder_is_valid(&st.config.watch_folder) {
        return;
    }
    if let Some(path) = crate::win::xd::default_watch_folder() {
        st.config.watch_folder = path;
        let _ = SetWindowTextW(
            GetDlgItem(hwnd, IDC_WATCH_FOLDER as i32),
            &hstring(&st.config.watch_folder),
        );
    }
}

unsafe fn ensure_or_prompt_watch_folder(hwnd: HWND) -> bool {
    {
        let st = stmut(hwnd);
        if !st.config.watch_folder.trim().is_empty() && Path::new(&st.config.watch_folder).is_dir()
        {
            return true;
        }
    }
    ensure_default_watch_folder(hwnd);
    {
        let st = stmut(hwnd);
        if !st.config.watch_folder.trim().is_empty() && Path::new(&st.config.watch_folder).is_dir()
        {
            return true;
        }
    }
    notify_user(
        hwnd,
        "Choose the backup folder on this PC. The XDSoftware backup folder was not found.",
    );
    if !browse_local(hwnd, false) {
        return false;
    }
    read_ctrls(hwnd, stmut(hwnd));
    {
        let st = stmut(hwnd);
        !st.config.watch_folder.trim().is_empty() && Path::new(&st.config.watch_folder).is_dir()
    }
}

/// Pause stops the engine; resume starts it again. Saved to config.
unsafe fn toggle_pause(hwnd: HWND) {
    let paused = !stmut(hwnd).config.sync_paused;
    stmut(hwnd).config.sync_paused = paused;
    if let Err(e) = crate::config::save(&stmut(hwnd).config) {
        logs::append(&format!("pause: save config: {e}"));
    }
    logs::append(if paused { "Sync paused by user" } else { "Sync resumed by user" });
    if let Err(err) = restart_sync_engine(hwnd) {
        logs::append(&format!("Sync start failed: {err}"));
    }
    let pause_hwnd = GetDlgItem(hwnd, IDC_PAUSE_SYNC as i32);
    if !pause_hwnd.0.is_null() {
        let _ = SetWindowTextW(pause_hwnd, &hstring(if paused { "Resume" } else { "Pause" }));
        let _ = InvalidateRect(pause_hwnd, None, TRUE);
    }
    update_bridge_display(hwnd);
    layout_main(hwnd);
}

/// Start/restart the in-process file sync engine for the Windows UI.
unsafe fn restart_sync_engine(hwnd: HWND) -> std::result::Result<(), String> {
    read_ctrls(hwnd, stmut(hwnd));
    if let Some(cancel) = stmut(hwnd).sync_cancel.take() {
        cancel.store(true, Ordering::Release);
    }
    if let Some(engine) = stmut(hwnd).sync_engine.take() {
        engine.stop();
    }
    if stmut(hwnd).config.sync_paused {
        let st = stmut(hwnd);
        st.sync_status_text = "Paused".into();
        st.sync_status_state = UiSyncState::Idle as usize;
        let _ = st.app.send(crate::app::AppCommand::Paused);
        let _ = KillTimer(hwnd, IDT_SYNC_ANIM);
        set_tray_idle(hwnd);
        logs::append("Sync not started: paused.");
        return Ok(());
    }
    if !ensure_or_prompt_watch_folder(hwnd) {
        return Err("Sync not started: choose a valid backup folder on this PC.".into());
    }
    let cfg = stmut(hwnd).config.clone();
    if !is_sync_configured(&cfg) {
        return Err("Sync not started: pair this computer and choose a folder.".into());
    }
    {
        let st = stmut(hwnd);
        st.sync_status_text = "Starting...".into();
        st.sync_status_state = UiSyncState::Checking as usize;
        st.sync_progress_done = 0;
        st.sync_progress_total = 0;
        let _ = st.app.send(crate::app::AppCommand::EngineStarting);
    }

    let engine = crate::sync::SyncEngine::start(cfg.clone(), stmut(hwnd).app.commands.clone())?;
    stmut(hwnd).sync_engine = Some(engine);
    stmut(hwnd).sync_status_text = "Syncing...".into();
    stmut(hwnd).sync_status_state = UiSyncState::Syncing as usize;
    logs::append(&format!(
        "File sync started for {} -> {}",
        cfg.watch_folder, cfg.customer
    ));
    Ok(())
}

unsafe fn read_ctrls(hwnd: HWND, st: &mut WndState) {
    st.config.watch_folder = gettext(hwnd, IDC_WATCH_FOLDER);
    st.config.start_with_windows = checked(hwnd, IDC_START_WINDOWS);
    st.config.auto_update = checked(hwnd, IDC_AUTO_UPDATE);
}

unsafe fn gettext(hwnd: HWND, id: u16) -> String {
    let h = GetDlgItem(hwnd, id as i32);
    let n = GetWindowTextLengthW(h);
    if n == 0 {
        return String::new();
    }
    let mut b = vec![0u16; (n + 1) as usize];
    GetWindowTextW(h, &mut b);
    String::from_utf16_lossy(&b[..n as usize])
}

unsafe fn checked(hwnd: HWND, id: u16) -> bool {
    SendMessageW(
        GetDlgItem(hwnd, id as i32),
        BM_GETCHECK,
        WPARAM(0),
        LPARAM(0),
    )
    .0 == BST_CHECKED.0 as isize
}

unsafe fn stmut(hwnd: HWND) -> &'static mut WndState {
    &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndState)
}
unsafe fn state_ptr(hwnd: HWND) -> *mut WndState {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndState
}

/// Match mockup CSS `font-size: Npx` (character height in device pixels).
unsafe fn mkfont_px(name: &str, px: i32, weight: i32) -> HFONT {
    let nw: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut lf = LOGFONTW {
        lfHeight: -px,
        lfWeight: weight,
        ..Default::default()
    };
    let n = nw.len().min(lf.lfFaceName.len());
    lf.lfFaceName[..n].copy_from_slice(&nw[..n]);
    CreateFontIndirectW(&lf)
}

/// Match mockup CSS `font-size: Npx` with underline.
unsafe fn mkfont_px_underline(name: &str, px: i32, weight: i32) -> HFONT {
    let nw: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut lf = LOGFONTW {
        lfHeight: -px,
        lfWeight: weight,
        lfUnderline: 1,
        ..Default::default()
    };
    let n = nw.len().min(lf.lfFaceName.len());
    lf.lfFaceName[..n].copy_from_slice(&nw[..n]);
    CreateFontIndirectW(&lf)
}

fn hstring(s: &str) -> HSTRING {
    HSTRING::from(s)
}

unsafe fn msgbox_yn(hwnd: HWND, text: &str, title: &str) -> bool {
    MessageBoxW(
        hwnd,
        &hstring(text),
        &hstring(title),
        MB_YESNO | MB_ICONQUESTION,
    )
    .0 == IDYES.0
}

/// Non-blocking notice: writes to `logs/` and Recent Activity (does not freeze the UI).
unsafe fn notify_user(hwnd: HWND, message: &str) {
    logs::append(message);
    let s = Box::new(format!("! {message}"));
    PostMessageW(
        hwnd,
        WM_APP_LOG,
        WPARAM(0),
        LPARAM(Box::into_raw(s) as isize),
    )
    .ok();
}

unsafe fn notify_user_status(hwnd: HWND, message: &str) {
    update_bridge_display(hwnd);
    notify_user(hwnd, message);
}

fn non_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

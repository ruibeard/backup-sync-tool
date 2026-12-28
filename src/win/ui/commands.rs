unsafe fn on_command(hwnd: HWND, wp: WPARAM) -> LRESULT {
    let id = (wp.0 & 0xFFFF) as u16;
    let notif = (wp.0 >> 16) as u16;

    if notif == STN_CLICKED as u16 {
        match id {
            IDC_REPO => {
                do_open_repo(hwnd);
                return LRESULT(0);
            }
            IDC_AUTHOR => {
                do_open_author(hwnd);
                return LRESULT(0);
            }
            _ => {}
        }
    }

    if notif == BN_CLICKED as u16 {
        match id {
            IDC_START_WINDOWS | IDC_AUTO_UPDATE => {
                persist_settings_on_toggle(hwnd, id);
                return LRESULT(0);
            }
            _ => {}
        }
    }

    if notif == LBN_DBLCLK as u16 && id == IDC_ACTIVITY_LIST {
        open_activity_row(hwnd);
        return LRESULT(0);
    }

    match id {
        x if x == tray::ID_TRAY_OPEN as u16 => {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        x if x == tray::ID_TRAY_PAUSE as u16 => toggle_pause(hwnd),
        x if x == tray::ID_TRAY_DISCONNECT as u16 => do_disconnect_device(hwnd),
        x if x == tray::ID_TRAY_LOGS as u16 => {
            do_open_logs(hwnd);
        }
        x if x == tray::ID_TRAY_EXIT as u16 => {
            DestroyWindow(hwnd).ok();
        }
        IDC_BROWSE_LOCAL => {
            if browse_local(hwnd, true) {
                pair_after_folder_choice(hwnd);
            }
        }
        IDC_SETUP_PICK | IDC_SETUP_CHANGE => {
            if browse_local(hwnd, true) {
                refresh_setup_guide(hwnd);
                pair_after_folder_choice(hwnd);
            }
        }
        IDC_SETUP_QR => show_setup_qr(hwnd),
        IDC_UPDATE_LINK => do_update(hwnd),
        IDC_GITHUB => do_open_repo(hwnd),
        IDC_PAIR_DEVICE => do_pair_device(hwnd),
        IDC_SERVER_MENU => show_server_menu(hwnd),
        IDC_PAUSE_SYNC => toggle_pause(hwnd),
        _ => {}
    }
    LRESULT(0)
}

/// The "⋯" button: the same two actions as on macOS.
unsafe fn show_server_menu(hwnd: HWND) {
    const ID_RECONNECT: usize = 1;
    const ID_DISCONNECT: usize = 2;
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, ID_RECONNECT, w!("Reconnect Server…"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, ID_DISCONNECT, w!("Disconnect…"));
    let mut rc = RECT::default();
    GetWindowRect(GetDlgItem(hwnd, IDC_SERVER_MENU as i32), &mut rc).ok();
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD, rc.left, rc.bottom, Some(0), hwnd, None);
    let _ = DestroyMenu(menu);
    match cmd.0 as usize {
        ID_RECONNECT => do_pair_device(hwnd),
        ID_DISCONNECT => do_disconnect_device(hwnd),
        _ => {}
    }
}

unsafe fn do_disconnect_device(hwnd: HWND) {
    let (paired, customer) = {
        let st = stmut(hwnd);
        (is_paired(&st.config), st.config.customer.clone())
    };
    if !paired {
        return;
    }
    let prompt = crate::config::disconnect_confirm_prompt(&customer);
    if MessageBoxW(
        hwnd,
        &hstring(&prompt),
        &hstring("Disconnect Server"),
        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
    )
    .0 != IDYES.0
    {
        return;
    }

    let watch_folder = {
        let st = stmut(hwnd);
        if let Some(cancel) = st.pair_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        let qr_hwnd = st.pair_qr_hwnd;
        if !qr_hwnd.0.is_null() && IsWindow(qr_hwnd).as_bool() {
            DestroyWindow(qr_hwnd).ok();
        }
        if let Some(cancel) = st.sync_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(engine) = st.sync_engine.take() {
            engine.stop();
        }
        if let Err(err) = crate::config::clear_pairing(&mut st.config) {
            notify_user_status(hwnd, &err);
            return;
        }
        st.connected = false;
        st.connecting = false;
        st.auth_failure_notified = false;
        st.sync_status_state = UiSyncState::Idle as usize;
        st.sync_status_text = "Not connected".to_string();
        st.sync_progress_done = 0;
        st.sync_progress_total = 0;
        st.remote_folder_from_xd = false;
        st.detected_customer = None;
        let _ = KillTimer(hwnd, IDT_SYNC_ANIM);
        let _ = st.app.send(crate::app::AppCommand::Disconnected);
        let msg = crate::config::disconnect_status_message(&customer);
        logs::append(&msg);
        let _ = st
            .app
            .send(crate::app::AppCommand::Activity(format!("! {msg}")));
        st.config.watch_folder.clone()
    };

    apply_pairing_folder_hint(hwnd, &watch_folder);
    set_tray_idle(hwnd);
    restore_pair_idle_controls(hwnd);
    apply_server_readonly(hwnd);
    update_bridge_display(hwnd);
}

unsafe fn apply_pairing_folder_hint(hwnd: HWND, watch_folder: &str) {
    if is_paired(&stmut(hwnd).config) {
        return;
    }

    let use_xd = crate::win::xd::is_xd_default_watch_folder(watch_folder);
    let (customer, from_xd) = if use_xd {
        if let Some(detected) = crate::win::xd::detect_customer_hint() {
            (non_empty(detected.customer), true)
        } else if crate::win::xd::build_host_folder_hint(watch_folder).is_some() {
            (None, false)
        } else {
            return;
        }
    } else if crate::win::xd::build_host_folder_hint(watch_folder).is_some() {
        (None, false)
    } else {
        return;
    };

    let st = stmut(hwnd);
    st.detected_customer = customer;
    st.remote_folder_from_xd = from_xd;
    invalidate_bridge(hwnd);
}

unsafe fn browse_local(hwnd: HWND, persist_after_select: bool) -> bool {
    let title: Vec<u16> = "Choose the folder to back up\0".encode_utf16().collect();
    let previous_folder = gettext(hwnd, IDC_WATCH_FOLDER);
    let current_folder = previous_folder.clone();
    let initial_folder = if !current_folder.trim().is_empty() && Path::new(&current_folder).is_dir()
    {
        Some(
            current_folder
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>(),
        )
    } else {
        None
    };
    let mut display = [0u16; 260];
    let bi = BROWSEINFOW {
        hwndOwner: hwnd,
        lpszTitle: PCWSTR(title.as_ptr()),
        pszDisplayName: PWSTR(display.as_mut_ptr()),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: Some(browse_local_init_cb),
        lParam: LPARAM(
            initial_folder
                .as_ref()
                .map(|path| path.as_ptr() as isize)
                .unwrap_or(0),
        ),
        ..Default::default()
    };
    let pidl = SHBrowseForFolderW(&bi);
    if pidl.is_null() {
        return false;
    }
    let mut selected = false;
    let mut buf = [0u16; 260];
    if SHGetPathFromIDListW(pidl, &mut buf).as_bool() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        if !s.trim().is_empty() {
            selected = true;
        }
        if s != previous_folder {
            let _ = SetWindowTextW(GetDlgItem(hwnd, IDC_WATCH_FOLDER as i32), &hstring(&s));
            read_ctrls(hwnd, stmut(hwnd));
            stmut(hwnd)
                .app
                .send(crate::app::AppCommand::SetWatchFolder(
                    std::path::PathBuf::from(&s),
                ))
                .ok();
            update_pair_button_enabled(hwnd);
            apply_pairing_folder_hint(hwnd, &s);
            layout_main(hwnd);
            if persist_after_select && !s.trim().is_empty() {
                if is_paired(&stmut(hwnd).config) {
                    persist_settings(hwnd, true);
                } else if let Err(err) = crate::config::save(&stmut(hwnd).config) {
                    notify_user_status(hwnd, &format!("Save error: {err}"));
                } else {
                    logs::append("Backup folder selected.");
                    let _ = stmut(hwnd)
                        .app
                        .send(crate::app::AppCommand::Activity("! Backup folder selected.".into()));
                }
            }
        }
    }
    ILFree(Some(pidl));
    selected
}

unsafe fn do_open_local_folder(hwnd: HWND) {
    let folder = gettext(hwnd, IDC_WATCH_FOLDER);
    let folder = folder.trim();
    if !watch_folder_is_valid(folder) {
        if browse_local(hwnd, true) {
            pair_after_folder_choice(hwnd);
        }
        return;
    }
    let _ = windows::Win32::UI::Shell::ShellExecuteW(
        Some(hwnd),
        w!("open"),
        &hstring(folder),
        None,
        None,
        SW_SHOWNORMAL,
    );
}

/// Not paired: the guide fills the window above the footer. Hide the
/// header, sync band and activity list, and place the step buttons.
unsafe fn layout_setup_guide(hwnd: HWND, client_h: i32) {
    let st = stmut(hwnd);
    for id in [
        IDC_BROWSE_LOCAL,
        IDC_PAIR_DEVICE,
        IDC_SERVER_MENU,
        IDC_PAUSE_SYNC,
        IDC_ACTIVITY_HDR,
        IDC_ACTIVITY_LIST,
    ] {
        let _ = ShowWindow(GetDlgItem(hwnd, id as i32), SW_HIDE);
    }
    st.bridge_rect = RECT::default();
    st.bridge_progress_rect = RECT::default();
    st.activity_list_rect = RECT::default();
    let mut cr = RECT::default();
    GetClientRect(hwnd, &mut cr).ok();
    st.guide_rect = RECT {
        left: 0,
        top: 0,
        right: cr.right,
        bottom: client_h - st.bottom_bar_h,
    };
    place_setup_buttons(hwnd);
}

/// Each step's button sits under its own text; one button per step.
unsafe fn place_setup_buttons(hwnd: HWND) {
    use crate::setup_guide::layout as l;
    let st = stmut(hwnd);
    let guide = setup_guide_for(st);
    let top = guide_block_top(st);
    let mut shown: Vec<u16> = Vec::new();
    for (i, step) in guide.steps.iter().enumerate() {
        let Some(spec) = step.button else { continue };
        let id = setup_button_id(i, &spec);
        let btn = GetDlgItem(hwnd, id as i32);
        let y = top + gl(l::STEP_Y[i] + l::button_y(step.has_line()));
        SetWindowPos(
            btn,
            None,
            GUIDE_X + gl(l::TEXT_X),
            y,
            gl(l::BTN_W),
            gl(l::BTN_H),
            SWP_NOZORDER,
        )
        .ok();
        let _ = SetWindowTextW(btn, &hstring(spec.label));
        let _ = ShowWindow(btn, SW_SHOW);
        let _ = InvalidateRect(btn, None, TRUE);
        shown.push(id);
    }
    for id in SETUP_BTN_IDS {
        if !shown.contains(&id) {
            let _ = ShowWindow(GetDlgItem(hwnd, id as i32), SW_HIDE);
        }
    }
}

/// Guide's "Show QR Code": bring back the open QR window, or start pairing.
unsafe fn show_setup_qr(hwnd: HWND) {
    let qr = stmut(hwnd).pair_qr_hwnd;
    if !qr.0.is_null() && IsWindow(qr).as_bool() {
        let _ = ShowWindow(qr, SW_RESTORE);
        let _ = SetForegroundWindow(qr);
        return;
    }
    if stmut(hwnd).pair_cancel.is_some() {
        return;
    }
    do_pair_device(hwnd);
}

/// Not paired yet: once a folder is chosen the next step is the QR code,
/// so show it straight away (same rule as macOS).
unsafe fn pair_after_folder_choice(hwnd: HWND) {
    let st = stmut(hwnd);
    if is_paired(&st.config)
        || st.pair_cancel.is_some()
        || !watch_folder_is_valid(&st.config.watch_folder)
    {
        return;
    }
    logs::append("Folder chosen while not paired; showing QR code.");
    do_pair_device(hwnd);
}

unsafe extern "system" fn browse_local_init_cb(
    hwnd: HWND,
    msg: u32,
    _lparam: LPARAM,
    data: LPARAM,
) -> i32 {
    if msg == BFFM_INITIALIZED && data.0 != 0 {
        SendMessageW(hwnd, BFFM_SETSELECTIONW, WPARAM(1), data);
    }
    0
}

unsafe fn do_pair_device(hwnd: HWND) {
    read_ctrls(hwnd, stmut(hwnd));
    {
        let st = stmut(hwnd);
        match crate::config::normalize_pair_api_base(&st.config.pair_api_base) {
            Ok(normalized) => {
                st.config.pair_api_base = normalized;
                if let Err(e) = crate::config::save(&st.config) {
                    notify_user_status(hwnd, &format!("Could not save control plane URL: {e}"));
                    return;
                }
            }
            Err(err) => {
                notify_user_status(hwnd, &err);
                return;
            }
        }
    }
    if !watch_folder_is_valid(&stmut(hwnd).config.watch_folder) {
        if !browse_local(hwnd, true) {
            return;
        }
        read_ctrls(hwnd, stmut(hwnd));
        if !watch_folder_is_valid(&stmut(hwnd).config.watch_folder) {
            return;
        }
    }
    let st = stmut(hwnd);
    st.app.send(crate::app::AppCommand::Connect).ok();
    let api_base = st.config.pair_api_base.clone();
    let watch_folder = st.config.watch_folder.clone();
    // XD name only while watch is still C:\XDSoftware\backups.
    // Any other Chosen folder → hostname-folder, XD ignored.
    let xd = if crate::win::xd::is_xd_default_watch_folder(&watch_folder) {
        crate::win::xd::detect_customer_hint()
    } else {
        None
    };
    let detected_folder = xd
        .as_ref()
        .and_then(|d| {
            let folder = d.folder.trim();
            (!folder.is_empty()).then(|| d.folder.clone())
        })
        .or_else(|| crate::win::xd::build_host_folder_hint(&watch_folder));
    if detected_folder.is_some() {
        st.remote_folder_from_xd = xd.is_some();
        st.detected_customer = xd.as_ref().and_then(|d| non_empty(d.customer.clone()));
        invalidate_bridge(hwnd);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    st.pair_id = st.pair_id.wrapping_add(1);
    let pair_id = st.pair_id;
    st.pair_cancel = Some(cancel.clone());
    let raw = hwnd.0 as isize;

    place_server_buttons(hwnd);
    show_pair_qr_window(hwnd);
    update_bridge_display(hwnd);
    logs::append(&format!("Pairing with control plane: {api_base}"));

    std::thread::spawn(move || {
        let mut approval_received = false;
        let machine = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".to_string());
        let windows_user = std::env::var("USERNAME").unwrap_or_default();
        let version = env!("CARGO_PKG_VERSION");
        let result = match crate::pairing::start_pairing_cancellable(
            &api_base,
            &machine,
            &windows_user,
            version,
            xd.as_ref().and_then(|_| crate::win::xd::install_path()),
            Some(watch_folder.clone()),
            xd.as_ref().map(|detected| detected.number.clone()),
            xd.as_ref().map(|detected| detected.customer.clone()),
            detected_folder,
            &cancel,
        ) {
            Ok(start) => {
                unsafe {
                    let started = Box::new(PairStarted {
                        pair_id,
                        code: start.code.clone(),
                        approve_url: start.approve_url.clone(),
                    });
                    PostMessageW(
                        HWND(raw as *mut _),
                        WM_APP_PAIR_STARTED,
                        WPARAM(0),
                        LPARAM(Box::into_raw(started) as isize),
                    )
                    .ok();
                }

                let started = std::time::Instant::now();
                let sleep_ms = start.poll_interval_ms.clamp(1000, 10_000);
                let mut poll_error_logged = false;
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break Err(String::new());
                    }
                    if started.elapsed() > std::time::Duration::from_secs(600) {
                        break Err(format!(
                            "Pairing timed out.\nCode: {}\nApprove URL: {}",
                            start.code, start.approve_url
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    if cancel.load(Ordering::Relaxed) {
                        break Err(String::new());
                    }
                    match crate::pairing::poll_pairing_cancellable(
                        &api_base,
                        &start.poll_token,
                        &cancel,
                    ) {
                        Ok(status) => {
                            poll_error_logged = false;
                            match crate::pairing::classify_poll_status(status) {
                                crate::pairing::PairPollOutcome::Approved(approved) => {
                                    approval_received = true;
                                    break Ok(PairResult {
                                        pair_id,
                                        device_uuid: approved.device_uuid,
                                        device_token: approved.device_token,
                                        customer: approved.customer,
                                    });
                                }
                                crate::pairing::PairPollOutcome::Failed {
                                    message,
                                    approval_received: got_approval,
                                } => {
                                    approval_received = got_approval;
                                    break Err(message);
                                }
                                crate::pairing::PairPollOutcome::Pending => {}
                            }
                        }
                        Err(err) if err.kind == crate::pairing::PairingErrorKind::Cancelled => {
                            break Err(String::new());
                        }
                        Err(err) if err.is_transient() => {
                            if !poll_error_logged {
                                logs::append(&format!(
                                    "Pair poll temporarily failed; retrying: {err}"
                                ));
                                poll_error_logged = true;
                            }
                        }
                        Err(err) => break Err(err.to_string()),
                    }
                }
            }
            Err(err) if err.kind == crate::pairing::PairingErrorKind::Cancelled => {
                Err(String::new())
            }
            Err(err) => Err(err.to_string()),
        };

        let (ok, payload): (usize, isize) = match result {
            Ok(pair) => (1, Box::into_raw(Box::new(pair)) as isize),
            Err(message) => (
                0,
                Box::into_raw(Box::new(PairError {
                    pair_id,
                    message,
                    approval_received,
                })) as isize,
            ),
        };
        unsafe {
            PostMessageW(
                HWND(raw as *mut _),
                WM_APP_PAIR_RESULT,
                WPARAM(ok),
                LPARAM(payload),
            )
            .ok();
        }
    });
}

unsafe fn persist_settings_on_toggle(hwnd: HWND, id: u16) {
    let st = stmut(hwnd);
    let prev_start = st.config.start_with_windows;
    let prev_auto_update = st.config.auto_update;
    read_ctrls(hwnd, st);
    if id == IDC_START_WINDOWS && st.config.start_with_windows == prev_start {
        return;
    }
    if id == IDC_AUTO_UPDATE && st.config.auto_update == prev_auto_update {
        return;
    }
    if let Err(e) = crate::config::save(&st.config) {
        notify_user_status(hwnd, &format!("Save error: {e}"));
        return;
    }
    if id == IDC_START_WINDOWS {
        apply_startup(&st.config);
    }
}

unsafe fn persist_settings(hwnd: HWND, notify_ok: bool) {
    let st = stmut(hwnd);
    read_ctrls(hwnd, st);
    if st.config.watch_folder.trim().is_empty() {
        notify_user(hwnd, "Origin folder is required.");
        return;
    }
    if let Err(e) = crate::config::save(&st.config) {
        notify_user_status(hwnd, &format!("Save error: {e}"));
        return;
    }
    apply_startup(&st.config);
    let result = if is_sync_configured(&st.config) {
        restart_sync_engine(hwnd)
    } else {
        Ok(())
    };
    match result {
        Ok(()) => {
            let st = stmut(hwnd);
            st.sync_status_state = UiSyncState::Checking as usize;
            update_bridge_display(hwnd);
            if notify_ok {
                notify_user(hwnd, "Settings saved. Sync started.");
            }
        }
        Err(e) => notify_user_status(hwnd, &e),
    }
}

unsafe fn do_update(hwnd: HWND) {
    let url = match stmut(hwnd).update_url.clone() {
        Some(u) => u,
        None => return,
    };
    if msgbox_yn(
        hwnd,
        "A new version is available.\nDownload and install now? The app will restart.",
        "Update Available",
    ) {
        start_update_install(hwnd, url);
    }
}

unsafe fn start_update_install(hwnd: HWND, url: String) {
    let msg = Box::new("Update started.".to_string());
    PostMessageW(
        hwnd,
        WM_APP_LOG,
        WPARAM(0),
        LPARAM(Box::into_raw(msg) as isize),
    )
    .ok();
    let _ = ShowWindow(GetDlgItem(hwnd, IDC_UPDATE_LINK as i32), SW_HIDE);
    let raw = hwnd.0 as isize;
    std::thread::spawn(move || {
        let result = crate::updater::download_and_replace(&url, |pct| {
            let m = Box::new(format!("Downloading: {pct}%"));
            unsafe {
                PostMessageW(
                    HWND(raw as *mut _),
                    WM_APP_LOG,
                    WPARAM(0),
                    LPARAM(Box::into_raw(m) as isize),
                )
                .ok();
            }
        });
        // Success exits the process; a failure leaves this version running.
        if let Err(error) = result {
            crate::logs::append(&format!("Update install failed: {error}"));
        }
    });
}

unsafe fn do_open_repo(hwnd: HWND) {
    let _ = windows::Win32::UI::Shell::ShellExecuteW(
        Some(hwnd),
        w!("open"),
        &hstring(REPO_URL),
        None,
        None,
        SW_SHOWNORMAL,
    );
}

unsafe fn do_open_author(hwnd: HWND) {
    let _ = windows::Win32::UI::Shell::ShellExecuteW(
        Some(hwnd),
        w!("open"),
        &hstring(AUTHOR_URL),
        None,
        None,
        SW_SHOWNORMAL,
    );
}

unsafe fn do_open_logs(hwnd: HWND) {
    let dir = logs::ensure_logs_dir();
    let dir_w = hstring(&dir.to_string_lossy());
    let _ = windows::Win32::UI::Shell::ShellExecuteW(
        Some(hwnd),
        w!("open"),
        &dir_w,
        None,
        None,
        SW_SHOWNORMAL,
    );
}

fn client_inner_w(hwnd: HWND) -> i32 {
    let mut cr = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut cr).ok();
    }
    (cr.right - cr.left - M * 2).max(200)
}

fn required_client_height(st: &WndState) -> i32 {
    let bridge_h = bridge_section_total_h(st);
    if setup_guide_on(st) {
        return gl(crate::setup_guide::layout::HEIGHT) + GUIDE_MARGIN_Y * 2 + st.bottom_bar_h;
    }
    let activity_h = HDR_H + PAD + MIN_ACTIVITY_LIST_H + st.post_list_gap + st.post_sync_sect;
    CONTENT_TOP_PAD + bridge_h + activity_h + st.bottom_bar_h
}

/// Grow the window when content (e.g. idle progress block) needs more height.
/// Returns true when a resize was applied; WM_SIZE will have laid out recursively.
unsafe fn ensure_client_height(hwnd: HWND) -> bool {
    let st = state_ptr(hwnd);
    if st.is_null() {
        return false;
    }

    let needed = required_client_height(&*st);
    (*st).min_client_h = needed;

    let mut cr = RECT::default();
    GetClientRect(hwnd, &mut cr).ok();
    let current_h = cr.bottom - cr.top;
    if current_h >= needed {
        return false;
    }

    let mut wr = RECT::default();
    GetWindowRect(hwnd, &mut wr).ok();
    GetClientRect(hwnd, &mut cr).ok();
    let dh = (wr.bottom - wr.top) - (cr.bottom - cr.top);
    let dw = (wr.right - wr.left) - (cr.right - cr.left);
    SetWindowPos(
        hwnd,
        None,
        0,
        0,
        WIN_W + dw,
        needed + dh,
        SWP_NOMOVE | SWP_NOZORDER,
    )
    .ok();
    true
}

unsafe fn layout_main(hwnd: HWND) {
    let st = state_ptr(hwnd);
    if st.is_null() {
        return;
    }

    if ensure_client_height(hwnd) {
        return;
    }

    let mut cr = RECT::default();
    GetClientRect(hwnd, &mut cr).ok();
    let client_h = cr.bottom - cr.top;

    let mut y = CONTENT_TOP_PAD;

    (*st).inner_w = client_inner_w(hwnd);

    if setup_guide_on(&*st) {
        layout_setup_guide(hwnd, client_h);
        layout_footer(hwnd, client_h);
        return;
    }
    (*st).guide_rect = RECT::default();
    for id in SETUP_BTN_IDS {
        let _ = ShowWindow(GetDlgItem(hwnd, id as i32), SW_HIDE);
    }
    for id in [IDC_ACTIVITY_HDR, IDC_ACTIVITY_LIST] {
        let _ = ShowWindow(GetDlgItem(hwnd, id as i32), SW_SHOW);
    }

    y = layout_bridge_section(
        hwnd,
        HINSTANCE(GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) as *mut _),
        &(*st).config.clone(),
        y,
        (*st).hfont_bridge,
    );

    SetWindowPos(
        GetDlgItem(hwnd, IDC_ACTIVITY_HDR as i32),
        None,
        M,
        y,
        (*st).inner_w,
        HDR_H,
        SWP_NOZORDER,
    )
    .ok();
    y += HDR_H + PAD;
    (*st).activity_list_top = y;

    let footer_top = client_h - (*st).bottom_bar_h;
    let activity_fixed_h = (*st).post_list_gap + (*st).post_sync_sect;
    let available = footer_top - y - activity_fixed_h;
    let new_lb_h = if available >= MIN_ACTIVITY_LIST_H {
        available
    } else {
        available.max(0)
    };
    (*st).activity_list_rect = RECT {
        left: M,
        top: y,
        right: M + (*st).inner_w,
        bottom: y + new_lb_h,
    };
    SetWindowPos(
        GetDlgItem(hwnd, IDC_ACTIVITY_LIST as i32),
        None,
        M + 1,
        y + 1,
        (*st).inner_w - 2,
        new_lb_h - 2,
        SWP_NOZORDER,
    )
    .ok();
    layout_footer(hwnd, client_h);
}

/// Bottom bar: start/auto-update checkboxes, then version and links.
unsafe fn layout_footer(hwnd: HWND, client_h: i32) {
    let st = state_ptr(hwnd);
    let footer_top = client_h - (*st).bottom_bar_h;
    let mut y = footer_top;
    (*st).footer_panel_rect = RECT {
        left: 0,
        top: footer_top.saturating_sub(1),
        right: M + (*st).inner_w + M,
        bottom: client_h,
    };
    let row_h = BTN_H;
    let check_h = 22;
    let check_y = y + (row_h - check_h) / 2;
    let startup_x = M;
    let startup_w = 154i32;
    let auto_update_x = startup_x + startup_w + 12;
    let auto_update_w = 114i32;

    SetWindowPos(
        GetDlgItem(hwnd, IDC_START_WINDOWS as i32),
        None,
        startup_x,
        check_y,
        startup_w,
        check_h,
        SWP_NOZORDER,
    )
    .ok();
    SetWindowPos(
        GetDlgItem(hwnd, IDC_AUTO_UPDATE as i32),
        None,
        auto_update_x,
        check_y,
        auto_update_w,
        check_h,
        SWP_NOZORDER,
    )
    .ok();
    y += row_h;

    let footer_y = y + 2;
    let meta = footer_meta_layout(footer_y, (*st).hfont_link, "Rui Almeida");
    position_footer_meta(hwnd, &meta, "Rui Almeida");

    let _ = InvalidateRect(hwnd, None, TRUE);
}

unsafe fn draw_activity_text(hdc: HDC, rc: &mut RECT, text: &str, format: DRAW_TEXT_FORMAT) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(hdc, &mut wide, rc, format);
}

use crate::app::{time_label, unix_now, Activity};

/// Fill the list from the file at startup, newest first.
unsafe fn load_activity_history(hwnd: HWND) {
    for (at, activity) in &crate::activity_log::read() {
        insert_activity_row(stmut(hwnd), activity_row(activity, *at));
    }
    refresh_activity_listbox(hwnd);
}

fn activity_row_height(row: &ActivityRow) -> i32 {
    match row.kind {
        ActivityKind::Syncing => ACTIVITY_ROW_H_ACTIVE,
        ActivityKind::Done | ActivityKind::Info | ActivityKind::Error => ACTIVITY_ROW_H_DONE,
    }
}

/// `at` is when the line arrived; rows still running get no time.
fn activity_row(activity: &Activity, at: u64) -> ActivityRow {
    let (kind, icon) = match activity {
        // Arrow or bin: green when done, grey while it moves.
        Activity::File { dir, done: true, .. } => (ActivityKind::Done, dir.icon()),
        Activity::File { dir, .. } | Activity::Waiting { dir, .. } => {
            (ActivityKind::Syncing, dir.icon())
        }
        Activity::Failed { .. } => (ActivityKind::Error, "!"),
        Activity::Info(_) => (ActivityKind::Info, "i"),
    };
    ActivityRow {
        label: activity.label(),
        kind,
        pct: None,
        at: activity.is_finished().then_some(at),
        path: activity.path().map(str::to_string),
        icon,
    }
}

unsafe fn activity_list_hwnd(hwnd: HWND) -> HWND {
    GetDlgItem(hwnd, IDC_ACTIVITY_LIST as i32)
}

/// Match the list box to the rows. It only holds a count and heights (the rows
/// draw themselves), so change what differs: filling it again is slow with
/// thousands of rows, and scrolls back to the top.
unsafe fn refresh_activity_listbox(hwnd: HWND) {
    let hlb = activity_list_hwnd(hwnd);
    let heights: Vec<i32> = {
        let st = stmut(hwnd);
        if st.activity_rows.is_empty() && st.activity_show_empty {
            vec![MIN_ACTIVITY_LIST_H]
        } else {
            st.activity_rows.iter().map(activity_row_height).collect()
        }
    };
    let held = SendMessageW(hlb, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0.max(0) as usize;
    for last in (heights.len()..held).rev() {
        SendMessageW(hlb, LB_DELETESTRING, WPARAM(last), LPARAM(0));
    }
    for _ in held..heights.len() {
        SendMessageW(hlb, LB_ADDSTRING, WPARAM(0), LPARAM(0));
    }
    for (i, height) in heights.iter().enumerate() {
        if SendMessageW(hlb, LB_GETITEMHEIGHT, WPARAM(i), LPARAM(0)).0 != *height as isize {
            SendMessageW(hlb, LB_SETITEMHEIGHT, WPARAM(i), LPARAM(*height as isize));
        }
    }
    // The rows moved: the selected number is another file now.
    SendMessageW(hlb, LB_SETCURSEL, WPARAM(usize::MAX), LPARAM(0));
    let _ = InvalidateRect(hlb, None, TRUE);
}

/// Newest first. A finished row moves to the top, so the list reads in the
/// order things ended; a running row updates in place. One row per file.
fn insert_activity_row(st: &mut WndState, row: ActivityRow) {
    if st.activity_show_empty {
        st.activity_show_empty = false;
        st.activity_rows.clear();
    }
    let old = st
        .activity_rows
        .iter()
        .position(|r| r.path.is_some() && r.path == row.path);
    match old {
        Some(idx) if row.at.is_none() => st.activity_rows[idx] = row,
        Some(idx) => {
            st.activity_rows.remove(idx);
            st.activity_rows.insert(0, row);
        }
        None => st.activity_rows.insert(0, row),
    }
    // Drop finished rows older than 24 hours; running rows stay.
    let cutoff = unix_now().saturating_sub(ACTIVITY_KEEP_SECS);
    st.activity_rows.retain(|r| r.at.is_none_or(|at| at >= cutoff));
    st.activity_rows.truncate(MAX_ACTIVITY_ROWS);
}

/// Put live percents on the running rows and keep those rows on top.
unsafe fn apply_file_progress(hwnd: HWND, pct: &std::collections::HashMap<String, u8>) {
    let rows = &mut stmut(hwnd).activity_rows;
    let mut changed = false;
    for row in rows.iter_mut().filter(|r| r.kind == ActivityKind::Syncing) {
        let now = row.path.as_ref().and_then(|p| pct.get(p)).copied();
        changed |= row.pct != now;
        row.pct = now;
    }
    if !rows.is_sorted_by_key(|r| r.pct.is_none()) {
        rows.sort_by_key(|r| r.pct.is_none());
        refresh_activity_listbox(hwnd);
    } else if changed {
        let _ = InvalidateRect(activity_list_hwnd(hwnd), None, FALSE);
    }
}

unsafe fn on_measure_item(hwnd: HWND, lp: LPARAM) -> LRESULT {
    let mis = &mut *(lp.0 as *mut MEASUREITEMSTRUCT);
    if mis.CtlID != IDC_ACTIVITY_LIST as u32 {
        return LRESULT(0);
    }
    let st = state_ptr(hwnd);
    if st.is_null() {
        return LRESULT(0);
    }
    let rows = &(*st).activity_rows;
    let show_empty = (*st).activity_show_empty;
    mis.itemHeight = if rows.is_empty() && show_empty {
        MIN_ACTIVITY_LIST_H as u32
    } else if let Some(row) = rows.get(mis.itemID as usize) {
        activity_row_height(row) as u32
    } else {
        ACTIVITY_ROW_H_DONE as u32
    };
    LRESULT(1)
}

unsafe fn activity_content_right(rc: &RECT) -> i32 {
    let scroll_w = GetSystemMetrics(SM_CXVSCROLL);
    rc.right.saturating_sub(scroll_w.max(16))
}

/// A bin of 11 by 13 pixels, in lines: Windows 7 has no font with one.
unsafe fn draw_bin(hdc: HDC, rc: &RECT, color: COLORREF) {
    let (x, y) = (rc.left, (rc.top + rc.bottom - 13) / 2);
    let pen = CreatePen(PS_SOLID, 1, color);
    let old = SelectObject(hdc, pen);
    // Handle, lid, left side, bottom, right side, two ribs.
    for (x1, y1, x2, y2) in [
        (3, 0, 8, 0),
        (0, 2, 11, 2),
        (1, 2, 1, 13),
        (1, 12, 10, 12),
        (9, 2, 9, 13),
        (4, 5, 4, 10),
        (6, 5, 6, 10),
    ] {
        let _ = MoveToEx(hdc, x + x1, y + y1, None);
        let _ = LineTo(hdc, x + x2, y + y2);
    }
    SelectObject(hdc, old);
    let _ = DeleteObject(pen);
}

unsafe fn draw_activity_row(
    hdc: HDC,
    rc: &RECT,
    row: Option<&ActivityRow>,
    empty: bool,
    anim_frame: usize,
    hf_label: HFONT,
    hf_status: HFONT,
) {
    let hbr = CreateSolidBrush(COLORREF(C_STATUS_BG));
    FillRect(hdc, rc, hbr);
    let _ = DeleteObject(hbr);

    let content_right = activity_content_right(rc);

    if empty {
        let of = SelectObject(hdc, hf_label);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00999999));
        let mut tr = *rc;
        tr.right = content_right;
        draw_activity_text(
            hdc,
            &mut tr,
            "No recent activity",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(hdc, of);
        return;
    }

    let Some(row) = row else {
        return;
    };

    let done = row.kind == ActivityKind::Done;
    let is_error = row.kind == ActivityKind::Error;
    let show_bar = row.kind == ActivityKind::Syncing;
    SetBkMode(hdc, TRANSPARENT);

    let mut top_line = *rc;
    top_line.left = rc.left + ACTIVITY_PAD_LEFT;
    top_line.right = content_right - ACTIVITY_PAD_RIGHT;
    top_line.top += 5;
    top_line.bottom = if show_bar {
        rc.bottom - 9
    } else {
        rc.bottom - 5
    };

    let status_right = top_line.right;
    let status_left = status_right - ACTIVITY_STATUS_W;

    let mut icon_rc = top_line;
    icon_rc.right = icon_rc.left + 16;
    let of_icon = SelectObject(hdc, hf_label);
    let icon_color = COLORREF(if is_error {
        C_RED
    } else if done {
        C_GREEN
    } else {
        C_STATUS_MUTED
    });
    if row.icon == crate::app::BIN {
        draw_bin(hdc, &icon_rc, icon_color);
    } else {
        SetTextColor(hdc, icon_color);
        draw_activity_text(
            hdc,
            &mut icon_rc,
            row.icon,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    }

    let mut label_rc = top_line;
    label_rc.left += 24;
    label_rc.right = if show_bar || row.at.is_some() {
        status_left - 4
    } else {
        top_line.right
    };
    SetTextColor(
        hdc,
        COLORREF(if row.kind == ActivityKind::Info {
            C_STATUS_MUTED
        } else {
            C_LABEL
        }),
    );
    draw_activity_text(
        hdc,
        &mut label_rc,
        &row.label,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );

    if show_bar {
        if let Some(pct) = row.pct {
            let of_status = SelectObject(hdc, hf_status);
            SetTextColor(hdc, COLORREF(C_STATUS_MUTED));
            let mut pct_rc = top_line;
            pct_rc.left = status_left;
            pct_rc.right = status_right;
            draw_activity_text(
                hdc,
                &mut pct_rc,
                &format!("{pct}%"),
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(hdc, of_status);
        }

        let bar_left = top_line.left;
        let bar_right = top_line.right;
        let bar_top = rc.bottom - 7;
        let bar_bottom = rc.bottom - 4;
        let track = RECT {
            left: bar_left,
            top: bar_top,
            right: bar_right,
            bottom: bar_bottom,
        };
        let br_track = CreateSolidBrush(COLORREF(C_ACTIVITY_TRACK));
        FillRect(hdc, &track, br_track);
        let _ = DeleteObject(br_track);

        let inner_w = (bar_right - bar_left).max(1);
        let fill_w = if let Some(pct) = row.pct {
            (inner_w * pct as i32) / 100
        } else {
            let chunk = (inner_w / 3).max(8);
            let travel = inner_w - chunk;
            let offset = if travel > 0 {
                ((anim_frame as i32 * chunk / 2) % travel).max(0)
            } else {
                0
            };
            chunk + offset
        };
        if fill_w > 0 {
            let fill = RECT {
                left: bar_left,
                top: bar_top,
                right: bar_left + fill_w.min(inner_w),
                bottom: bar_bottom,
            };
            let br_fill = CreateSolidBrush(COLORREF(C_PROGRESS_MINI));
            FillRect(hdc, &fill, br_fill);
            let _ = DeleteObject(br_fill);
        }
    } else if let Some(at) = row.at {
        let time = time_label(at);
        let of_status = SelectObject(hdc, hf_status);
        SetTextColor(hdc, COLORREF(C_STATUS_MUTED));
        let mut time_rc = top_line;
        time_rc.left = status_left;
        time_rc.right = status_right;
        draw_activity_text(
            hdc,
            &mut time_rc,
            &time,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(hdc, of_status);
    }

    SelectObject(hdc, of_icon);

    let hp = CreatePen(PS_SOLID, 1, COLORREF(0x00F0F0F0));
    let op = SelectObject(hdc, hp);
    let _ = MoveToEx(hdc, rc.left, rc.bottom - 1, None);
    let _ = LineTo(hdc, rc.right, rc.bottom - 1);
    SelectObject(hdc, op);
    let _ = DeleteObject(hp);
}

unsafe fn on_draw_activity_item(lp: LPARAM) -> LRESULT {
    let di = &*(lp.0 as *const DRAWITEMSTRUCT);
    if di.CtlID != IDC_ACTIVITY_LIST as u32 {
        return LRESULT(0);
    }

    let parent = GetParent(di.hwndItem);
    let st = state_ptr(parent);
    if st.is_null() {
        return LRESULT(0);
    }

    let rows = &(*st).activity_rows;
    let empty = rows.is_empty() && (*st).activity_show_empty;
    let row = if empty {
        None
    } else {
        rows.get(di.itemID as usize)
    };

    draw_activity_row(
        di.hDC,
        &di.rcItem,
        row,
        empty && di.itemID == 0,
        (*st).sync_anim_frame,
        (*st).hfont_activity,
        (*st).hfont_small,
    );
    LRESULT(1)
}

/// The file of an activity row, or its nearest folder if the file is gone.
unsafe fn activity_row_target(hwnd: HWND, idx: usize) -> Option<std::path::PathBuf> {
    let st = stmut(hwnd);
    let rel = st.activity_rows.get(idx).and_then(|r| r.path.clone())?;
    let root = st.config.watch_folder.trim().to_string();
    if root.is_empty() {
        return None;
    }
    let mut target = Path::new(&root).join(rel.replace('/', "\\"));
    while !target.exists() {
        match target.parent() {
            Some(p) if p.starts_with(&root) => target = p.to_path_buf(),
            _ => return None,
        }
    }
    Some(target)
}

/// Clear visible and persisted activity rows; leaves `logs/` untouched.
unsafe fn clear_activity_ui(hwnd: HWND) {
    let st = stmut(hwnd);
    st.activity_rows.clear();
    st.activity_show_empty = true;
    let _ = st.app.send(crate::app::AppCommand::ClearActivity);
    refresh_activity_listbox(hwnd);
}

/// Right-click on the activity list: "Show in Explorer" (for file rows) and "Clear Activity".
unsafe fn on_activity_context_menu(hwnd: HWND, lp: LPARAM) -> LRESULT {
    let hlb = activity_list_hwnd(hwnd);
    let mut pt = POINT {
        x: (lp.0 & 0xFFFF) as i16 as i32,
        y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
    };
    let idx = if pt.x == -1 && pt.y == -1 {
        // Keyboard (Shift+F10): use the selected row, menu at the cursor.
        let _ = GetCursorPos(&mut pt);
        SendMessageW(hlb, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
    } else {
        let mut client = pt;
        let _ = ScreenToClient(hlb, &mut client);
        let packed = (client.x as u16 as u32) | ((client.y as u16 as u32) << 16);
        let hit = SendMessageW(hlb, LB_ITEMFROMPOINT, WPARAM(0), LPARAM(packed as isize)).0;
        if (hit >> 16) & 0xFFFF != 0 {
            -1
        } else {
            let idx = hit & 0xFFFF;
            SendMessageW(hlb, LB_SETCURSEL, WPARAM(idx as usize), LPARAM(0));
            idx
        }
    };
    let target = if idx >= 0 {
        activity_row_target(hwnd, idx as usize)
    } else {
        None
    };
    let has_rows = !stmut(hwnd).activity_rows.is_empty();
    if target.is_none() && !has_rows {
        return LRESULT(0);
    }
    const ID_SHOW: u32 = 1;
    const ID_CLEAR: u32 = 2;
    let Ok(menu) = CreatePopupMenu() else {
        return LRESULT(0);
    };
    if target.is_some() {
        let _ = AppendMenuW(menu, MF_STRING, ID_SHOW as usize, w!("Show in Explorer"));
        if has_rows {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
    }
    if has_rows {
        let _ = AppendMenuW(menu, MF_STRING, ID_CLEAR as usize, w!("Clear Activity"));
    }
    let cmd = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD,
        pt.x,
        pt.y,
        Some(0),
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
    if cmd.0 as u32 == ID_SHOW {
        if let Some(target) = target {
            let path = target.to_string_lossy().to_string();
            let args = if target.is_file() {
                format!("/select,\"{path}\"")
            } else {
                format!("\"{path}\"")
            };
            let _ = windows::Win32::UI::Shell::ShellExecuteW(
                Some(hwnd),
                w!("open"),
                w!("explorer.exe"),
                &hstring(&args),
                None,
                SW_SHOWNORMAL,
            );
        }
    } else if cmd.0 as u32 == ID_CLEAR {
        clear_activity_ui(hwnd);
    }
    LRESULT(0)
}

/// Double-click on an activity row: open that file, or its folder if the file is gone.
unsafe fn open_activity_row(hwnd: HWND) {
    let hlb = activity_list_hwnd(hwnd);
    let idx = SendMessageW(hlb, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    if idx < 0 {
        return;
    }
    let Some(target) = activity_row_target(hwnd, idx as usize) else {
        return;
    };
    open_target(hwnd, &target.to_string_lossy());
}

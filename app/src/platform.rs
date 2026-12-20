//! Platform layer for Windows and Linux (Ubuntu):
//! - Per-Monitor V2 DPI awareness on Windows
//! - Multi-monitor enumeration in exact physical pixel coordinates
//! - Detection/stopping of competing Logitech Presentation background processes
//! - Windows system tray icon, global hotkeys (`Ctrl+Shift+P/M/Q`), fallback hold
//!   keys (`Middle Mouse` / `F9`), Raw Input BLE wake detection, AND the dedicated
//!   60 FPS native `UpdateLayeredWindow` overlay loop (runs even when Settings is
//!   completely hidden in the System Tray!)

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub name: String,
    pub friendly_name: String,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub is_primary: bool,
    pub is_internal: bool,
    pub dpi_scale: u32, // percentage, e.g. 100, 150, 175
}

impl Default for MonitorRect {
    fn default() -> Self {
        Self {
            name: "Display 1 (Primary) 1920x1080".to_string(),
            friendly_name: String::new(),
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
            is_primary: true,
            is_internal: true,
            dpi_scale: 100,
        }
    }
}

impl MonitorRect {
    pub fn right(&self) -> i32 {
        self.left + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.top + self.height
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right() && y >= self.top && y < self.bottom()
    }
}

#[cfg(windows)]
mod imp {
    use super::MonitorRect;
    use crate::config::PointerMode;
    use crate::overlay_win::{NativeClockOverlay, NativeOverlay};
    use crate::state::SharedApp;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use winapi::shared::hidusage::{
        HID_USAGE_GENERIC_KEYBOARD, HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC,
    };
    use winapi::shared::minwindef::{BOOL, DWORD, LPARAM, LRESULT, TRUE, UINT, WPARAM};
    use winapi::shared::windef::{HDC, HICON, HMONITOR, HWND, POINT, RECT};
    use winapi::shared::winerror::ERROR_ALREADY_EXISTS;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::libloaderapi::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use winapi::um::processthreadsapi::{OpenProcess, TerminateProcess};
    use winapi::um::shellapi::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use winapi::um::synchapi::CreateMutexW;
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use winapi::um::wingdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, GetDeviceCaps, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS, LOGPIXELSX,
    };
    use winapi::um::winnt::{HANDLE, PROCESS_TERMINATE};
    use winapi::um::winuser::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumDisplayMonitors,
        FindWindowW, GetAsyncKeyState, GetCursorPos, GetDC, GetMessageW, GetMonitorInfoW,
        GetRawInputData, GetRawInputDeviceInfoW, GetWindowLongPtrW, IsWindowVisible, KillTimer,
        LoadIconW, MessageBoxW, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW,
        RegisterRawInputDevices, ReleaseDC, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
        ShowWindow, TrackPopupMenu, TranslateMessage, GIDC_ARRIVAL, GWLP_USERDATA, HRAWINPUT,
        ICONINFO, IDI_APPLICATION, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MF_SEPARATOR,
        MF_STRING, MONITORINFOEXW, MONITORINFOF_PRIMARY, MSG, PM_REMOVE, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDI_DEVICENAME, RID_INPUT,
        RIM_TYPEMOUSE, SW_HIDE,
        SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, VK_F9, VK_MBUTTON,
        WM_APP, WM_DESTROY, WM_DEVICECHANGE, WM_DISPLAYCHANGE, WM_INPUT, WM_INPUT_DEVICE_CHANGE,
        WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
    };

    const PBT_APMSUSPEND: usize = 0x0004;
    const PBT_APMRESUMESUSPEND: usize = 0x0007;
    const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
    const DBT_DEVNODES_CHANGED: usize = 0x0007;
    const DBT_DEVICEARRIVAL: usize = 0x8000;
    const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
    const DEVICE_NOTIFY_WINDOW_HANDLE: DWORD = 0x0000_0000;

    /// Dynamically register for Modern Standby (S0ix) & S3 suspend/resume notifications
    /// via `user32!RegisterSuspendResumeNotification` so Windows delivers `WM_POWERBROADCAST`
    /// reliably on Modern Standby laptops.
    unsafe fn register_suspend_resume(hwnd: HWND) -> HANDLE {
        type RegFn = unsafe extern "system" fn(HANDLE, DWORD) -> HANDLE;
        let dll = to_wide("user32.dll");
        let hmod = GetModuleHandleW(dll.as_ptr());
        if hmod.is_null() {
            return null_mut();
        }
        let proc = GetProcAddress(
            hmod,
            b"RegisterSuspendResumeNotification\0".as_ptr() as *const i8,
        );
        if proc.is_null() {
            return null_mut();
        }
        let f: RegFn = std::mem::transmute(proc);
        f(hwnd as HANDLE, DEVICE_NOTIFY_WINDOW_HANDLE)
    }

    unsafe fn unregister_suspend_resume(handle: HANDLE) {
        if handle.is_null() {
            return;
        }
        type UnregFn = unsafe extern "system" fn(HANDLE) -> BOOL;
        let dll = to_wide("user32.dll");
        let hmod = GetModuleHandleW(dll.as_ptr());
        if hmod.is_null() {
            return;
        }
        let proc = GetProcAddress(
            hmod,
            b"UnregisterSuspendResumeNotification\0".as_ptr() as *const i8,
        );
        if !proc.is_null() {
            let f: UnregFn = std::mem::transmute(proc);
            let _ = f(handle);
        }
    }

    const WM_TRAY_ICON: UINT = WM_APP + 1;
    const WM_OVERLAY_SYNC: UINT = WM_APP + 2;
    const WM_SHOW_SETTINGS: UINT = WM_APP + 3;
    const TIMER_POLL_ID: usize = 1;
    const TRAY_UID: UINT = 1001;
    const TRAY_CLASS_NAME: &str = "SpotlightPointerTrayWindow";
    const SETTINGS_WINDOW_TITLE: &str = "Spotlight Pointer Settings";

    /// Show, hide, or toggle the `eframe` Settings window directly via Win32
    /// `ShowWindow`. This is essential because `winit` skips `request_repaint()`
    /// while a window is hidden (`SW_HIDE`), so calling `ShowWindow(SW_SHOW)`
    /// directly wakes `eframe` immediately!
    unsafe fn set_settings_window_visible(mode: i32) {
        // mode: 1 = show, 0 = hide, -1 = toggle
        let title = to_wide(SETTINGS_WINDOW_TITLE);
        let hwnd = FindWindowW(null(), title.as_ptr());
        if hwnd.is_null() {
            return;
        }
        let want_show = match mode {
            1 => true,
            0 => false,
            _ => IsWindowVisible(hwnd) == 0,
        };
        if want_show {
            ShowWindow(hwnd, SW_RESTORE);
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }

    const MENU_TOGGLE_PANEL: usize = 2001;
    const MENU_TOGGLE_MODE: usize = 2002;
    const MENU_TOGGLE_CLOCK: usize = 2008;
    const MENU_TEST_DOT: usize = 2003;
    const MENU_TEST_MAG: usize = 2004;
    const MENU_RECENTER: usize = 2005;
    const MENU_RESYNC: usize = 2006;
    const MENU_OPEN_LOG: usize = 2009;
    const MENU_QUIT: usize = 2007;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Luid {
        low_part: u32,
        high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigDeviceInfoHeader {
        info_type: u32,
        size: u32,
        adapter_id: Luid,
        id: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DisplayConfigSourceDeviceName {
        header: DisplayConfigDeviceInfoHeader,
        view_gdi_device_name: [u16; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DisplayConfigTargetDeviceName {
        header: DisplayConfigDeviceInfoHeader,
        flags: u32,
        output_technology: u32,
        edid_manufacture_id: u16,
        edid_product_code_id: u16,
        connector_instance: u32,
        monitor_friendly_device_name: [u16; 64],
        monitor_device_path: [u16; 128],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigPathSourceInfo {
        adapter_id: Luid,
        id: u32,
        mode_info_idx: u32,
        status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigPathTargetInfo {
        adapter_id: Luid,
        id: u32,
        mode_info_idx: u32,
        output_technology: u32,
        rotation: u32,
        scaling: u32,
        refresh_num: u32,
        refresh_den: u32,
        scan_line_ordering: u32,
        target_available: i32,
        status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DisplayConfigPathInfo {
        source_info: DisplayConfigPathSourceInfo,
        target_info: DisplayConfigPathTargetInfo,
        flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DisplayConfigModeInfo {
        raw: [u8; 64],
    }

    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> BOOL;
        fn SetProcessDPIAware() -> BOOL;
        fn AttachConsole(dwProcessId: DWORD) -> BOOL;
        fn GetStdHandle(nStdHandle: DWORD) -> *mut winapi::ctypes::c_void;
        fn GetDisplayConfigBufferSizes(
            flags: u32,
            num_path_array_elements: *mut u32,
            num_mode_info_array_elements: *mut u32,
        ) -> i32;
        fn QueryDisplayConfig(
            flags: u32,
            num_path_array_elements: *mut u32,
            path_array: *mut DisplayConfigPathInfo,
            num_mode_info_array_elements: *mut u32,
            mode_info_array: *mut DisplayConfigModeInfo,
            current_topology_id: *mut winapi::ctypes::c_void,
        ) -> i32;
        fn DisplayConfigGetDeviceInfo(request_packet: *mut DisplayConfigDeviceInfoHeader) -> i32;
    }

    /// Map Win32 GDI device name (`\\.\DISPLAY1`) -> `(EDID friendly name, is_internal)`.
    fn query_edid_friendly_names() -> HashMap<String, (String, bool)> {
        let mut map = HashMap::new();
        const QDC_ONLY_ACTIVE_PATHS: u32 = 2;
        const DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME: u32 = 1;
        const DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME: u32 = 2;
        const DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL: u32 = 0x8000_0000;

        unsafe {
            let mut num_paths: u32 = 0;
            let mut num_modes: u32 = 0;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
                != 0
                || num_paths == 0
            {
                return map;
            }
            let mut paths = vec![DisplayConfigPathInfo::default(); num_paths as usize];
            let mut modes = vec![DisplayConfigModeInfo { raw: [0; 64] }; num_modes.max(1) as usize];
            if QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                null_mut(),
            ) != 0
            {
                return map;
            }

            for path in &paths[..num_paths as usize] {
                let mut src = DisplayConfigSourceDeviceName {
                    header: DisplayConfigDeviceInfoHeader {
                        info_type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: size_of::<DisplayConfigSourceDeviceName>() as u32,
                        adapter_id: path.source_info.adapter_id,
                        id: path.source_info.id,
                    },
                    view_gdi_device_name: [0; 32],
                };
                if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                    continue;
                }
                let gdi_len = src
                    .view_gdi_device_name
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(src.view_gdi_device_name.len());
                let gdi_name = String::from_utf16_lossy(&src.view_gdi_device_name[..gdi_len]);

                let mut tgt = DisplayConfigTargetDeviceName {
                    header: DisplayConfigDeviceInfoHeader {
                        info_type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                        size: size_of::<DisplayConfigTargetDeviceName>() as u32,
                        adapter_id: path.target_info.adapter_id,
                        id: path.target_info.id,
                    },
                    flags: 0,
                    output_technology: 0,
                    edid_manufacture_id: 0,
                    edid_product_code_id: 0,
                    connector_instance: 0,
                    monitor_friendly_device_name: [0; 64],
                    monitor_device_path: [0; 128],
                };
                if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                    continue;
                }
                let f_len = tgt
                    .monitor_friendly_device_name
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(tgt.monitor_friendly_device_name.len());
                let friendly =
                    String::from_utf16_lossy(&tgt.monitor_friendly_device_name[..f_len])
                        .trim()
                        .to_string();
                let is_internal = (tgt.output_technology & DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL)
                    != 0
                    || path.target_info.output_technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL;

                // If a GDI source is cloned to multiple targets (mirrored), prefer one with a friendly name.
                let entry = map.entry(gdi_name).or_insert((String::new(), is_internal));
                if !friendly.is_empty() && entry.0.is_empty() {
                    entry.0 = friendly;
                }
                if !is_internal {
                    entry.1 = false;
                }
            }
        }
        map
    }

    #[allow(dead_code)]
    pub fn is_wayland() -> bool {
        false
    }

    pub fn init_dpi_awareness() {
        const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
        unsafe {
            if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
                let _ = SetProcessDPIAware();
            }
        }
    }

    pub fn attach_parent_console_if_needed() {
        const ATTACH_PARENT_PROCESS: DWORD = 0xFFFF_FFFF;
        const STD_OUTPUT_HANDLE: DWORD = (-11i32) as DWORD;
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h.is_null() {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }

    pub fn post_overlay_sync(hwnd_raw: isize) {
        if hwnd_raw != 0 {
            unsafe {
                PostMessageW(hwnd_raw as HWND, WM_OVERLAY_SYNC, 0, 0);
            }
        }
    }

    /// Drain pending Win32 messages on the calling thread. Required after
    /// `eframe::run_native(..., run_and_return: true)` returns on Windows because
    /// `winit::window::Window::drop` posts `DESTROY_MSG_ID` via `PostMessageW`.
    pub fn pump_current_thread_messages() {
        unsafe {
            let mut msg: MSG = zeroed();
            for _ in 0..64 {
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    pub struct InstanceGuard {
        handle: HANDLE,
    }

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    /// Ensure only one GUI instance runs at a time. If another instance is already
    /// running, bring its Settings window forward AND let the user know it is already
    /// running via a clear info dialog, then return `None`.
    pub fn acquire_single_instance(notify_user: bool) -> Option<InstanceGuard> {
        unsafe {
            let name = to_wide("Local\\SpotlightPointerSingleInstanceMutex");
            let h = CreateMutexW(null_mut(), 0, name.as_ptr());
            if h.is_null() {
                return Some(InstanceGuard { handle: null_mut() });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let cls = to_wide(TRAY_CLASS_NAME);
                let existing = FindWindowW(cls.as_ptr(), null());
                if !existing.is_null() {
                    PostMessageW(existing, WM_SHOW_SETTINGS, 0, 0);
                }
                if notify_user {
                    let title = to_wide("Spotlight Pointer");
                    let msg = to_wide(
                        "Spotlight Pointer is already running.\n\n\
                         The existing Settings window has been opened (or click the red dot icon in the System Tray).",
                    );
                    MessageBoxW(
                        null_mut(),
                        msg.as_ptr(),
                        title.as_ptr(),
                        MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
                    );
                }
                CloseHandle(h);
                return None;
            }
            Some(InstanceGuard { handle: h })
        }
    }

    fn monitor_dpi_scale_pct(hmon: HMONITOR) -> u32 {
        type GetDpiForMonitorFn =
            unsafe extern "system" fn(HMONITOR, u32, *mut UINT, *mut UINT) -> i32;
        unsafe {
            let dll_name = to_wide("shcore.dll");
            let hmod = LoadLibraryW(dll_name.as_ptr());
            if !hmod.is_null() {
                let proc = GetProcAddress(hmod, b"GetDpiForMonitor\0".as_ptr() as *const i8);
                if !proc.is_null() {
                    let func: GetDpiForMonitorFn = std::mem::transmute(proc);
                    let mut dpi_x: UINT = 96;
                    let mut dpi_y: UINT = 96;
                    // MDT_EFFECTIVE_DPI = 0, S_OK = 0
                    if func(hmon, 0, &mut dpi_x, &mut dpi_y) == 0 && dpi_x > 0 {
                        return ((dpi_x as f32 / 96.0) * 100.0).round().clamp(100.0, 300.0) as u32;
                    }
                }
            }
        }
        system_dpi_scale_pct()
    }

    fn system_dpi_scale_pct() -> u32 {
        unsafe {
            let hdc = GetDC(null_mut());
            if hdc.is_null() {
                return 100;
            }
            let dpi = GetDeviceCaps(hdc, LOGPIXELSX);
            ReleaseDC(null_mut(), hdc);
            if dpi > 0 {
                ((dpi as f32 / 96.0) * 100.0).round().clamp(100.0, 300.0) as u32
            } else {
                100
            }
        }
    }

    struct EnumCtx {
        list: Vec<MonitorRect>,
        edid_map: HashMap<String, (String, bool)>,
    }

    unsafe extern "system" fn enum_monitors_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let ctx = &mut *(lparam as *mut EnumCtx);
        let mut info: MONITORINFOEXW = zeroed();
        info.cbSize = size_of::<MONITORINFOEXW>() as DWORD;
        if GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut _) != 0 {
            let r = info.rcMonitor;
            let is_primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
            let idx = ctx.list.len() + 1;
            let w = r.right - r.left;
            let h = r.bottom - r.top;

            let dev_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let gdi_dev = String::from_utf16_lossy(&info.szDevice[..dev_len]);

            let (friendly_name, is_internal) = ctx
                .edid_map
                .get(&gdi_dev)
                .cloned()
                .unwrap_or_else(|| (String::new(), is_primary));

            let name = match (friendly_name.is_empty(), is_primary) {
                (false, true) => format!("Display {} (Primary): {} {}x{}", idx, friendly_name, w, h),
                (false, false) => format!("Display {}: {} ({}x{})", idx, friendly_name, w, h),
                (true, true) => format!("Display {} (Primary) {}x{}", idx, w, h),
                (true, false) => format!("Display {} ({}x{})", idx, w, h),
            };
            ctx.list.push(MonitorRect {
                name,
                friendly_name,
                left: r.left,
                top: r.top,
                width: w,
                height: h,
                is_primary,
                is_internal,
                dpi_scale: monitor_dpi_scale_pct(hmon),
            });
        }
        TRUE
    }

    pub fn enumerate_monitors() -> Vec<MonitorRect> {
        let mut ctx = EnumCtx {
            list: Vec::new(),
            edid_map: query_edid_friendly_names(),
        };
        unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(enum_monitors_proc),
                &mut ctx as *mut EnumCtx as LPARAM,
            );
        }
        if ctx.list.is_empty() {
            ctx.list.push(MonitorRect::default());
        }
        ctx.list
    }

    pub fn find_competing_logi_processes() -> Vec<(u32, String)> {
        let mut found = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == winapi::um::handleapi::INVALID_HANDLE_VALUE {
                return found;
            }
            let mut entry: PROCESSENTRY32W = zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as DWORD;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    let lower = name.to_ascii_lowercase();
                    if lower == "logipresentation.exe"
                        || lower == "logipresentationmgr.exe"
                        || lower == "logipresentationui.exe"
                    {
                        found.push((entry.th32ProcessID, name));
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        found
    }

    pub fn stop_competing_logi_processes() -> usize {
        let procs = find_competing_logi_processes();
        let mut stopped = 0;
        for (pid, _) in procs {
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    if TerminateProcess(h, 0) != 0 {
                        stopped += 1;
                    }
                    CloseHandle(h);
                }
            }
        }
        stopped
    }

    fn is_spotlight_raw_device(hdevice: HANDLE) -> bool {
        unsafe {
            let mut chars: UINT = 0;
            GetRawInputDeviceInfoW(hdevice, RIDI_DEVICENAME, null_mut(), &mut chars);
            if chars == 0 {
                return false;
            }
            let mut buf = vec![0u16; chars as usize];
            let res = GetRawInputDeviceInfoW(
                hdevice,
                RIDI_DEVICENAME,
                buf.as_mut_ptr() as *mut _,
                &mut chars,
            );
            if res == UINT::MAX {
                return false;
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let up = String::from_utf16_lossy(&buf[..len]).to_ascii_uppercase();
            let has_logi =
                up.contains("VID_046D") || up.contains("VID&02046D") || up.contains("046D");
            has_logi
                && (up.contains("PID_B503")
                    || up.contains("PID&B503")
                    || up.contains("PID_B504")
                    || up.contains("PID&B504")
                    || up.contains("PID_B505")
                    || up.contains("PID&B505")
                    || up.contains("PID_C53E")
                    || up.contains("PID_C53F"))
        }
    }

    fn query_cursor_pos_px() -> Option<(i32, i32)> {
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                None
            } else {
                Some((pt.x, pt.y))
            }
        }
    }

    fn query_cursor_on_monitor(target: &MonitorRect) -> Option<(f32, f32)> {
        let (x, y) = query_cursor_pos_px()?;
        if target.width <= 0 || target.height <= 0 {
            return None;
        }
        let nx = ((x - target.left) as f32 / target.width as f32).clamp(0.0, 1.0);
        let ny = ((y - target.top) as f32 / target.height as f32).clamp(0.0, 1.0);
        Some((nx, ny))
    }

    unsafe fn create_red_dot_icon() -> (HICON, bool) {
        const SIZE: i32 = 16;
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as DWORD;
        bmi.bmiHeader.biWidth = SIZE;
        bmi.bmiHeader.biHeight = -SIZE;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut winapi::ctypes::c_void = null_mut();
        let color_bmp = CreateDIBSection(
            null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            null_mut(),
            0,
        );
        if color_bmp.is_null() || bits.is_null() {
            return (LoadIconW(null_mut(), IDI_APPLICATION), false);
        }

        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
        let center = (SIZE as f32 - 1.0) / 2.0;
        for y in 0..SIZE {
            for x in 0..SIZE {
                let dx = x as f32 - center;
                let dy = y as f32 - center;
                let d = (dx * dx + dy * dy).sqrt();
                let argb: u32 = if d <= 5.2 {
                    0xFF_EB_23_23
                } else if d <= 6.5 {
                    0xFF_FF_F5_F5
                } else if d <= 7.6 {
                    0x70_EB_23_23
                } else {
                    0x00_00_00_00
                };
                pixels[(y * SIZE + x) as usize] = argb;
            }
        }

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, null());
        let mut ii: ICONINFO = zeroed();
        ii.fIcon = 1;
        ii.hbmMask = mask_bmp;
        ii.hbmColor = color_bmp;

        let hicon = CreateIconIndirect(&mut ii);
        DeleteObject(color_bmp as *mut _);
        if !mask_bmp.is_null() {
            DeleteObject(mask_bmp as *mut _);
        }

        if hicon.is_null() {
            (LoadIconW(null_mut(), IDI_APPLICATION), false)
        } else {
            (hicon, true)
        }
    }

    struct TrayAndOverlayWorker {
        app: Arc<SharedApp>,
        overlay: Option<NativeOverlay>,
        clock_overlay: Option<NativeClockOverlay>,
        raw_device_cache: HashMap<usize, bool>,
        last_wake_emit: Option<Instant>,
        last_devchange_emit: Option<Instant>,
        last_power_resume_emit: Option<Instant>,
        post_wake_refresh_at: Option<Instant>,
        last_fallback_held: bool,
        last_cursor: Option<(f32, f32)>,
        last_config_save: Instant,
        fast_timer: bool,
    }

    impl TrayAndOverlayWorker {
        fn open_settings(&self) {
            if let Ok(mut st) = self.app.state.lock() {
                st.show_settings_requested = true;
                st.close_settings_requested = false;
            }
            if self.app.settings_open.load(Ordering::Acquire) {
                unsafe {
                    set_settings_window_visible(1);
                }
                self.app.notify_ui();
            } else {
                self.app.wake_main_ui();
            }
        }

        fn toggle_settings(&self) {
            if self.app.settings_open.load(Ordering::Acquire) {
                if let Ok(mut st) = self.app.state.lock() {
                    st.close_settings_requested = true;
                    st.show_settings_requested = false;
                }
                self.app.notify_ui();
            } else {
                self.open_settings();
            }
        }

        fn sync_overlay(&mut self) -> bool {
            // Double-clicking the clock brings up Settings even if hidden in the tray!
            if self
                .clock_overlay
                .as_mut()
                .map(|clk| clk.take_double_clicked())
                .unwrap_or(false)
            {
                crate::diag::log("Clock overlay double-clicked -> opening Settings");
                self.open_settings();
            }

            // If the user just finished dragging the clock overlay, immediately save its
            // new screen coordinates so they persist across restarts.
            if let Some(pos) = self
                .clock_overlay
                .as_mut()
                .and_then(|clk| clk.take_committed_pos())
            {
                if let Ok(mut st) = self.app.state.lock() {
                    st.config.clock_custom_pos = Some(pos);
                    st.config.save();
                    st.config_dirty = false;
                }
                self.last_config_save = Instant::now();
                self.app.notify_ui();
            }

            let (render_job, clock_job) = {
                if let Ok(mut st) = self.app.state.lock() {
                    let ptr_job = st.active_overlay_mode().map(|mode| {
                        let mut cfg = st.config.clone();
                        cfg.mode = mode;
                        let (cx, cy, mon_for_dpi, clip_all) = st.resolve_overlay_screen_pos();
                        (
                            st.monitors.clone(),
                            cx,
                            cy,
                            mon_for_dpi,
                            clip_all,
                            cfg,
                        )
                    });
                    let clk_job = (
                        st.clock_monitor.clone(),
                        st.monitors.clone(),
                        st.config.clone(),
                    );
                    (ptr_job, Some(clk_job))
                } else {
                    (None, None)
                }
            };

            let overlay_active = render_job.is_some();
            if let Some(ov) = self.overlay.as_mut() {
                if let Some((mons, cx, cy, mon_for_dpi, clip_all, cfg)) = render_job {
                    let scale = (mon_for_dpi.dpi_scale as f32 / 100.0).clamp(1.0, 3.0);
                    if clip_all {
                        ov.render_virtual(&mons, cx, cy, &cfg, scale);
                    } else {
                        ov.render_on_monitor(&mon_for_dpi, cx, cy, &cfg, scale);
                    }
                } else {
                    ov.hide();
                }
            }

            if let (Some(clk), Some((cmon, all_mons, ccfg))) =
                (self.clock_overlay.as_mut(), clock_job)
            {
                let scale = (cmon.dpi_scale as f32 / 100.0).clamp(1.0, 3.0);
                clk.update(&cmon, &all_mons, &ccfg, scale);
            }
            overlay_active
        }

        fn handle_raw_input(&mut self, lparam: LPARAM) {
            unsafe {
                let hraw = lparam as HRAWINPUT;
                let mut size: UINT = 0;
                if GetRawInputData(
                    hraw,
                    RID_INPUT,
                    null_mut(),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as UINT,
                ) != 0
                    || size == 0
                {
                    return;
                }
                let mut buf = vec![0u8; size as usize];
                let read = GetRawInputData(
                    hraw,
                    RID_INPUT,
                    buf.as_mut_ptr() as *mut _,
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as UINT,
                );
                if read == UINT::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
                    return;
                }
                let raw = &*(buf.as_ptr() as *const RAWINPUT);
                let hdev = raw.header.hDevice;
                if hdev.is_null() {
                    return;
                }
                let key = hdev as usize;
                let is_spot = *self
                    .raw_device_cache
                    .entry(key)
                    .or_insert_with(|| is_spotlight_raw_device(hdev));
                if is_spot {
                    let is_mouse = raw.header.dwType == RIM_TYPEMOUSE;
                    if is_mouse {
                        // Ignore stray mouse events emitted right during or immediately after
                        // an active diverted HID++ hold (e.g. micro-packet on button release).
                        let recently_diverted = self
                            .app
                            .state
                            .lock()
                            .map(|st| {
                                st.remote_held
                                    || st
                                        .last_hidpp_input_at
                                        .map(|t| t.elapsed() < Duration::from_millis(1200))
                                        .unwrap_or(false)
                            })
                            .unwrap_or(false);
                        if recently_diverted {
                            return;
                        }
                        // Spotlight ONLY emits OS mouse movement while idle when 0x00D8 lost
                        // its diversion (e.g. woke from deep BLE sleep). Force a clean
                        // handle reopen + re-diversion immediately (debounced 1.5s).
                        let should_notify = self
                            .last_wake_emit
                            .map(|t| t.elapsed() >= Duration::from_millis(1500))
                            .unwrap_or(true);
                        if should_notify {
                            self.last_wake_emit = Some(Instant::now());
                            crate::diag::log(
                                "Raw Input: Spotlight MOUSE event detected (diversion dropped) -> force reconnect",
                            );
                            self.app.request_force_reconnect();
                        }
                    } else {
                        // Next/Back slide keys fire on every slide change even when healthy:
                        // only do a lightweight diversion check at most once every 30s so
                        // normal slide navigation never collides with HID++ traffic.
                        let should_check = self
                            .last_wake_emit
                            .map(|t| t.elapsed() >= Duration::from_secs(30))
                            .unwrap_or(true);
                        if should_check {
                            self.last_wake_emit = Some(Instant::now());
                            self.app.request_resync();
                        }
                    }
                }
            }
        }

        fn poll(&mut self, hwnd: HWND) {
            if self.app.stop_requested.load(Ordering::Acquire) {
                if let Some(ov) = self.overlay.as_mut() {
                    ov.hide();
                }
                if let Some(clk) = self.clock_overlay.as_mut() {
                    clk.hide();
                }
                unsafe {
                    DestroyWindow(hwnd);
                }
                return;
            }

            let down = |vk: i32| unsafe { GetAsyncKeyState(vk) < 0 };
            let mut wake_ui = false;

            let (allow_mm, allow_f9, all_displays, mon) = if let Ok(st) = self.app.state.lock() {
                (
                    st.config.allow_middle_mouse_fallback,
                    st.config.allow_f9_fallback,
                    st.is_all_displays_mode(),
                    st.active_monitor.clone(),
                )
            } else {
                (true, true, false, MonitorRect::default())
            };

            let fallback_held = (allow_mm && down(VK_MBUTTON)) || (allow_f9 && down(VK_F9));
            if fallback_held != self.last_fallback_held {
                self.last_fallback_held = fallback_held;
                if let Ok(mut st) = self.app.state.lock() {
                    st.fallback_held = fallback_held;
                    if fallback_held {
                        st.preview_until = None;
                    } else {
                        st.persist_pointer_position();
                    }
                }
                wake_ui = true;
            }
            if fallback_held {
                if all_displays {
                    if let Some((px, py)) = query_cursor_pos_px() {
                        let pos = (px as f32, py as f32);
                        if self.last_cursor != Some(pos) {
                            self.last_cursor = Some(pos);
                            if let Ok(mut st) = self.app.state.lock() {
                                st.set_virtual_pos(pos.0, pos.1);
                            }
                        }
                    }
                } else if let Some((nx, ny)) = query_cursor_on_monitor(&mon) {
                    if self.last_cursor != Some((nx, ny)) {
                        self.last_cursor = Some((nx, ny));
                        if let Ok(mut st) = self.app.state.lock() {
                            st.pointer_pos = (nx.clamp(0.01, 0.99), ny.clamp(0.01, 0.99));
                        }
                    }
                }
            }

            // Delayed post-wake display & remote refresh (~2s after Modern Standby resume
            // once Bluetooth & HDMI/projector displays finish re-enumerating).
            if let Some(when) = self.post_wake_refresh_at {
                if Instant::now() >= when {
                    self.post_wake_refresh_at = None;
                    if let Ok(mut st) = self.app.state.lock() {
                        st.refresh_monitors();
                    }
                    self.app.request_force_reconnect();
                    wake_ui = true;
                }
            }

            // Debounced config save even when Settings window is hidden in tray
            if self.last_config_save.elapsed() >= Duration::from_millis(600) {
                if let Ok(mut st) = self.app.state.lock() {
                    if st.config_dirty {
                        st.config.save();
                        st.config_dirty = false;
                        self.last_config_save = Instant::now();
                    }
                }
            }

            // Render or hide the native UpdateLayeredWindow overlay, switching between
            // 60 FPS (16 ms) while active and low-power 20 Hz (50 ms) while idle!
            let overlay_active = self.sync_overlay();
            let want_fast = overlay_active || fallback_held;
            if want_fast != self.fast_timer {
                self.fast_timer = want_fast;
                unsafe {
                    SetTimer(hwnd, TIMER_POLL_ID, if want_fast { 16 } else { 50 }, None);
                }
            }

            if wake_ui {
                self.app.notify_ui();
            }
        }

        fn show_menu(&mut self, hwnd: HWND) {
            unsafe {
                let menu = CreatePopupMenu();
                if menu.is_null() {
                    return;
                }
                let t_panel = to_wide("Open / Hide Settings");
                let t_mode = to_wide("Switch Laser Pointer / Magnifier");
                let t_clock = to_wide("Show / Hide Clock Overlay");
                let t_dot = to_wide("Preview Laser Pointer (2s)");
                let t_mag = to_wide("Preview Magnifier (2s)");
                let t_center = to_wide("Re-center Pointer");
                let t_resync = to_wide("Re-sync Spotlight Remote");
                let t_log = to_wide("Open Diagnostic Log");
                let t_quit = to_wide("Quit Spotlight Pointer");

                AppendMenuW(menu, MF_STRING, MENU_TOGGLE_PANEL, t_panel.as_ptr());
                AppendMenuW(menu, MF_STRING, MENU_TOGGLE_MODE, t_mode.as_ptr());
                AppendMenuW(menu, MF_STRING, MENU_TOGGLE_CLOCK, t_clock.as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, MENU_TEST_DOT, t_dot.as_ptr());
                AppendMenuW(menu, MF_STRING, MENU_TEST_MAG, t_mag.as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, MENU_RECENTER, t_center.as_ptr());
                AppendMenuW(menu, MF_STRING, MENU_RESYNC, t_resync.as_ptr());
                AppendMenuW(menu, MF_STRING, MENU_OPEN_LOG, t_log.as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, MENU_QUIT, t_quit.as_ptr());

                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(hwnd);
                let cmd = TrackPopupMenu(
                    menu,
                    TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    null(),
                ) as usize;
                DestroyMenu(menu);

                match cmd {
                    MENU_TOGGLE_PANEL => {
                        self.toggle_settings();
                    }
                    MENU_TOGGLE_MODE => {
                        if let Ok(mut st) = self.app.state.lock() {
                            st.toggle_mode();
                        }
                        self.sync_overlay();
                        self.app.notify_ui();
                    }
                    MENU_TOGGLE_CLOCK => {
                        if let Ok(mut st) = self.app.state.lock() {
                            st.config.clock_enabled = !st.config.clock_enabled;
                            st.config_dirty = true;
                        }
                        self.sync_overlay();
                        self.app.notify_ui();
                    }
                    MENU_TEST_DOT => {
                        if let Ok(mut st) = self.app.state.lock() {
                            st.preview_until = Some((
                                PointerMode::RedDot,
                                Instant::now() + Duration::from_secs(2),
                            ));
                        }
                        self.sync_overlay();
                    }
                    MENU_TEST_MAG => {
                        if let Ok(mut st) = self.app.state.lock() {
                            st.preview_until = Some((
                                PointerMode::Magnifier,
                                Instant::now() + Duration::from_secs(2),
                            ));
                        }
                        self.sync_overlay();
                    }
                    MENU_RECENTER => {
                        if let Ok(mut st) = self.app.state.lock() {
                            st.recenter_pointer();
                        }
                        self.sync_overlay();
                    }
                    MENU_RESYNC => {
                        crate::diag::log("Tray menu: user requested Re-sync");
                        self.app.request_force_reconnect();
                    }
                    MENU_OPEN_LOG => {
                        crate::diag::open_log_file();
                    }
                    MENU_QUIT => {
                        crate::diag::log("Tray menu: Quit requested");
                        if let Ok(mut st) = self.app.state.lock() {
                            st.quit_requested = true;
                            st.config.save();
                        }
                        self.app.stop_requested.store(true, Ordering::Release);
                        self.app.wake_hid_worker();
                        self.app.wake_main_ui();
                        self.app.notify_ui();
                    }
                    _ => {}
                }
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: UINT,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayAndOverlayWorker;
        if !ptr.is_null() {
            let worker = &mut *ptr;
            match msg {
                WM_OVERLAY_SYNC => {
                    worker.sync_overlay();
                    return 0;
                }
                WM_SHOW_SETTINGS => {
                    worker.open_settings();
                    return 0;
                }
                WM_DISPLAYCHANGE => {
                    if let Ok(mut st) = worker.app.state.lock() {
                        st.refresh_monitors();
                        crate::diag::log(&format!(
                            "WM_DISPLAYCHANGE: {} display(s), active={}",
                            st.monitors.len(),
                            st.active_monitor.name
                        ));
                    }
                    worker.sync_overlay();
                    worker.app.notify_ui();
                    return 0;
                }
                WM_POWERBROADCAST => {
                    match wparam {
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                            // Deduplicate back-to-back 0x12 + 0x7 resume broadcasts within 2s.
                            let should_handle = worker
                                .last_power_resume_emit
                                .map(|t| t.elapsed() >= Duration::from_secs(2))
                                .unwrap_or(true);
                            if should_handle {
                                worker.last_power_resume_emit = Some(Instant::now());
                                crate::diag::log(&format!(
                                    "WM_POWERBROADCAST resume (0x{:X}) -> refresh displays & force reconnect",
                                    wparam
                                ));
                                worker.raw_device_cache.clear();
                                if let Ok(mut st) = worker.app.state.lock() {
                                    st.refresh_monitors();
                                }
                                worker.app.request_force_reconnect();
                                // Schedule a follow-up refresh 2.5s later for BLE/HDMI settle time.
                                worker.post_wake_refresh_at =
                                    Some(Instant::now() + Duration::from_millis(2500));
                                worker.sync_overlay();
                                worker.app.notify_ui();
                            }
                        }
                        PBT_APMSUSPEND => {
                            crate::diag::log("WM_POWERBROADCAST suspend");
                            if let Some(ov) = worker.overlay.as_mut() {
                                ov.hide();
                            }
                        }
                        _ => {}
                    }
                    return 1;
                }
                WM_DEVICECHANGE => {
                    if matches!(
                        wparam,
                        DBT_DEVNODES_CHANGED | DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE
                    ) {
                        worker.raw_device_cache.clear();
                        // Windows broadcasts DBT_DEVNODES_CHANGED for any PnP device:
                        // debounce aggressively (5s) and only do a lightweight check when
                        // connected, or silently wake backoff when offline.
                        let should_emit = worker
                            .last_devchange_emit
                            .map(|t| t.elapsed() >= Duration::from_secs(5))
                            .unwrap_or(true);
                        let (is_held, is_connected) = worker
                            .app
                            .state
                            .lock()
                            .map(|st| (st.remote_held, st.remote.is_some()))
                            .unwrap_or((false, false));
                        if should_emit && !is_held {
                            worker.last_devchange_emit = Some(Instant::now());
                            if is_connected {
                                worker.app.request_resync();
                            } else {
                                worker.app.wake_hid_worker();
                            }
                        }
                    }
                    return 1;
                }
                WM_INPUT => {
                    worker.handle_raw_input(lparam);
                    return 0;
                }
                WM_INPUT_DEVICE_CHANGE => {
                    worker.raw_device_cache.clear();
                    if wparam as DWORD == GIDC_ARRIVAL {
                        let hdev = lparam as HANDLE;
                        if !hdev.is_null() && is_spotlight_raw_device(hdev) {
                            let should_reopen = worker
                                .last_devchange_emit
                                .map(|t| t.elapsed() >= Duration::from_secs(2))
                                .unwrap_or(true);
                            if should_reopen {
                                worker.last_devchange_emit = Some(Instant::now());
                                crate::diag::log(
                                    "WM_INPUT_DEVICE_CHANGE: Spotlight arrival -> force reconnect",
                                );
                                worker.app.request_force_reconnect();
                            }
                        }
                    }
                    return 0;
                }
                WM_TIMER => {
                    if wparam == TIMER_POLL_ID {
                        worker.poll(hwnd);
                    }
                    return 0;
                }
                WM_TRAY_ICON => {
                    let event = (lparam & 0xFFFF) as UINT;
                    if event == WM_LBUTTONUP {
                        worker.toggle_settings();
                    } else if event == WM_RBUTTONUP {
                        worker.show_menu(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    KillTimer(hwnd, TIMER_POLL_ID);
                    PostQuitMessage(0);
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn start_platform_worker(app: Arc<SharedApp>) {
        std::thread::spawn(move || unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide(TRAY_CLASS_NAME);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as UINT,
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);

            let title = to_wide("Spotlight Pointer Tray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            );
            if hwnd.is_null() {
                return;
            }

            let overlay = NativeOverlay::new(true);
            let clock_overlay = NativeClockOverlay::new();
            app.overlay_wake_hwnd
                .store(hwnd as isize, Ordering::Release);

            let worker = Box::new(TrayAndOverlayWorker {
                app: Arc::clone(&app),
                overlay,
                clock_overlay,
                raw_device_cache: HashMap::new(),
                last_wake_emit: None,
                last_devchange_emit: None,
                last_power_resume_emit: None,
                post_wake_refresh_at: None,
                last_fallback_held: false,
                last_cursor: None,
                last_config_save: Instant::now(),
                fast_timer: false,
            });
            let worker_ptr = Box::into_raw(worker);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, worker_ptr as isize);

            let power_notify = register_suspend_resume(hwnd);

            // Raw Input wake detector for BLE Spotlight sleep recovery
            let raw_devs = [
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_MOUSE,
                    dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
                    hwndTarget: hwnd,
                },
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_KEYBOARD,
                    dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
                    hwndTarget: hwnd,
                },
            ];
            let _ = RegisterRawInputDevices(
                raw_devs.as_ptr(),
                raw_devs.len() as UINT,
                size_of::<RAWINPUTDEVICE>() as UINT,
            );

            let (tray_icon, owns_icon) = create_red_dot_icon();
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as DWORD;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_ICON;
            nid.hIcon = tray_icon;
            let tip = to_wide("Spotlight Pointer (Click: settings, Right-click: menu)");
            for (dst, &src) in nid.szTip.iter_mut().zip(tip.iter()) {
                *dst = src;
            }
            let tray_added = Shell_NotifyIconW(NIM_ADD, &mut nid) != 0;

            // Adaptive timer: 50 ms (20 Hz) while idle, switches automatically to 16 ms (60 FPS)
            // whenever the Laser Dot or live Magnifier is active (and WM_OVERLAY_SYNC wakes immediately).
            SetTimer(hwnd, TIMER_POLL_ID, 50, None);

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            app.overlay_wake_hwnd.store(0, Ordering::Release);
            unregister_suspend_resume(power_notify);
            if tray_added {
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
            }
            if owns_icon && !tray_icon.is_null() {
                DestroyIcon(tray_icon);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(worker_ptr));
        });
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::MonitorRect;
    use crate::state::SharedApp;
    use std::sync::Arc;
    use x11rb::connection::Connection;
    use std::fs::File;
    use std::os::unix::io::AsRawFd;
    use x11rb::protocol::randr::ConnectionExt as RandrExt;

    pub struct InstanceGuard {
        _file: Option<File>,
    }

    pub fn acquire_single_instance(notify_user: bool) -> Option<InstanceGuard> {
        let uid = unsafe { libc::getuid() };
        let lock_path = format!("/tmp/spotlight-pointer-{}.lock", uid);
        let Ok(file) = File::options()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            return Some(InstanceGuard { _file: None });
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            if notify_user {
                eprintln!("Spotlight Pointer is already running.");
                let _ = std::process::Command::new("notify-send")
                    .args([
                        "Spotlight Pointer",
                        "Spotlight Pointer is already running.",
                    ])
                    .spawn();
            }
            return None;
        }
        Some(InstanceGuard { _file: Some(file) })
    }

    pub fn is_wayland() -> bool {
        std::env::var_os("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || std::env::var("XDG_SESSION_TYPE")
                .map(|s| s.eq_ignore_ascii_case("wayland"))
                .unwrap_or(false)
    }

    pub fn init_dpi_awareness() {}
    pub fn attach_parent_console_if_needed() {}

    fn enumerate_mutter_wayland_monitors() -> Vec<MonitorRect> {
        let out = std::process::Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.gnome.Mutter.DisplayConfig",
                "--object-path",
                "/org/gnome/Mutter/DisplayConfig",
                "--method",
                "org.gnome.Mutter.DisplayConfig.GetCurrentState",
            ])
            .output();
        let Ok(out) = out else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        super::parse_mutter_display_state(&text)
    }

    pub fn enumerate_monitors() -> Vec<MonitorRect> {
        if is_wayland() {
            let mutter_mons = enumerate_mutter_wayland_monitors();
            if !mutter_mons.is_empty() {
                return mutter_mons;
            }
        }
        let mut mons = Vec::new();
        if let Ok((conn, screen_num)) = x11rb::connect(None) {
            let screen = &conn.setup().roots[screen_num];
            let root = screen.root;
            let primary_output = conn
                .randr_get_output_primary(root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.output);

            if let Ok(res_cookie) = conn.randr_get_screen_resources_current(root) {
                if let Ok(res) = res_cookie.reply() {
                    for &output in &res.outputs {
                        if let Ok(info_cookie) =
                            conn.randr_get_output_info(output, res.config_timestamp)
                        {
                            if let Ok(info) = info_cookie.reply() {
                                if info.crtc == 0 {
                                    continue;
                                }
                                if let Ok(crtc_cookie) =
                                    conn.randr_get_crtc_info(info.crtc, res.config_timestamp)
                                {
                                    if let Ok(crtc) = crtc_cookie.reply() {
                                        if crtc.width == 0 || crtc.height == 0 {
                                            continue;
                                        }
                                        let is_primary = primary_output == Some(output);
                                        let raw_name =
                                            String::from_utf8_lossy(&info.name).to_string();
                                        let is_internal = raw_name.starts_with("eDP")
                                            || raw_name.starts_with("LVDS")
                                            || raw_name.starts_with("DSI");
                                        let edid_name = read_x11_edid_name(&conn, output);
                                        let label_part = if !edid_name.is_empty() {
                                            format!("{} ({})", edid_name, raw_name)
                                        } else {
                                            raw_name.clone()
                                        };
                                        let name = if is_primary {
                                            format!(
                                                "{} (Primary) {}x{}",
                                                label_part, crtc.width, crtc.height
                                            )
                                        } else {
                                            format!("{} ({}x{})", label_part, crtc.width, crtc.height)
                                        };
                                        mons.push(MonitorRect {
                                            name,
                                            friendly_name: edid_name,
                                            left: crtc.x as i32,
                                            top: crtc.y as i32,
                                            width: crtc.width as i32,
                                            height: crtc.height as i32,
                                            is_primary,
                                            is_internal,
                                            dpi_scale: 100,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if mons.is_empty() {
                mons.push(MonitorRect {
                    name: format!(
                        "Display 1 (Primary) {}x{}",
                        screen.width_in_pixels, screen.height_in_pixels
                    ),
                    friendly_name: String::new(),
                    left: 0,
                    top: 0,
                    width: screen.width_in_pixels as i32,
                    height: screen.height_in_pixels as i32,
                    is_primary: true,
                    is_internal: true,
                    dpi_scale: 100,
                });
            }
        }
        if mons.is_empty() {
            mons.push(MonitorRect::default());
        }
        mons
    }

    fn read_x11_edid_name(conn: &x11rb::rust_connection::RustConnection, output: u32) -> String {
        use x11rb::protocol::xproto::ConnectionExt as XprotoExt;
        let Ok(atom_cookie) = conn.intern_atom(false, b"EDID") else {
            return String::new();
        };
        let Ok(atom_reply) = atom_cookie.reply() else {
            return String::new();
        };
        let Ok(prop_cookie) = conn.randr_get_output_property(
            output,
            atom_reply.atom,
            x11rb::protocol::xproto::AtomEnum::ANY,
            0,
            128,
            false,
            false,
        )
        else {
            return String::new();
        };
        let Ok(prop) = prop_cookie.reply() else {
            return String::new();
        };
        parse_edid_monitor_name(&prop.data)
    }

    fn parse_edid_monitor_name(edid: &[u8]) -> String {
        if edid.len() < 128 {
            return String::new();
        }
        // Standard 18-byte descriptor blocks live at offsets 54, 72, 90, 108.
        // Tag 0xFC = Monitor Name ASCII string (up to 13 bytes, terminated by 0x0A).
        for off in [54usize, 72, 90, 108] {
            let blk = &edid[off..off + 18];
            if blk[0] == 0 && blk[1] == 0 && blk[2] == 0 && blk[3] == 0xFC {
                let raw = &blk[5..18];
                let end = raw.iter().position(|&b| b == 0x0A || b == 0x00).unwrap_or(raw.len());
                return String::from_utf8_lossy(&raw[..end]).trim().to_string();
            }
        }
        String::new()
    }

    pub fn find_competing_logi_processes() -> Vec<(u32, String)> {
        Vec::new()
    }

    pub fn stop_competing_logi_processes() -> usize {
        0
    }

    pub fn start_platform_worker(app: Arc<SharedApp>) {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        // Initialize synchronously (~2 ms) so `linux_overlay_ready` / `linux_clock_ready`
        // are guaranteed true before `eframe` renders frame 1.
        let mut overlay = crate::overlay_linux::NativeLinuxOverlay::new();
        let mut clock = crate::overlay_linux::NativeLinuxClockOverlay::new();
        if overlay.is_some() {
            app.linux_overlay_ready.store(true, Ordering::Release);
        } else {
            crate::diag::log(
                "Linux platform worker: native ARGB overlay unavailable; falling back to egui viewport",
            );
        }
        if clock.is_some() {
            app.linux_clock_ready.store(true, Ordering::Release);
        }
        if overlay.is_none() && clock.is_none() {
            return;
        }

        std::thread::spawn(move || {
            while !app.stop_requested.load(Ordering::Acquire) {
                let snapshot = app.state.lock().ok().map(|mut st| {
                    let pointer_job = st.active_overlay_mode().map(|mode| {
                        let (cx, cy, mon, _all) = st.resolve_overlay_screen_pos();
                        (mode, mon, cx, cy)
                    });
                    (
                        pointer_job,
                        st.clock_monitor.clone(),
                        st.monitors.clone(),
                        st.config.clone(),
                    )
                });

                let mut pointer_active = false;
                let mut clock_enabled = false;
                let mut clock_dragging = false;

                if let Some((pointer_job, clock_mon, all_mons, cfg)) = snapshot {
                    clock_enabled = cfg.clock_enabled;
                    if let Some(ov) = overlay.as_mut() {
                        if let Some((mode, mon, cx, cy)) = pointer_job {
                            ov.render(mode, &mon, cx, cy, &cfg);
                            pointer_active = true;
                        } else {
                            ov.hide();
                        }
                    }

                    if let Some(clk) = clock.as_mut() {
                        clk.update(&clock_mon, &all_mons, &cfg);
                        clock_dragging = clk.is_dragging();

                        if let Some(pos) = clk.take_committed_pos() {
                            if let Ok(mut st) = app.state.lock() {
                                st.config.clock_custom_pos = Some(pos);
                                st.config.save();
                                st.config_dirty = false;
                            }
                            app.notify_ui();
                        }
                        if clk.take_double_clicked() {
                            crate::diag::log("Native clock overlay double-clicked -> opening Settings");
                            if let Ok(mut st) = app.state.lock() {
                                st.show_settings_requested = true;
                            }
                            app.notify_ui();
                        }
                    }
                }

                let wait_dur = if clock_dragging {
                    Duration::from_millis(8)
                } else if pointer_active {
                    Duration::from_millis(16)
                } else if clock_enabled && clock.is_some() {
                    Duration::from_millis(33)
                } else {
                    Duration::from_millis(250)
                };

                if let Ok(mut woken) = app.linux_overlay_wake.0.lock() {
                    if *woken {
                        *woken = false;
                    } else {
                        let (mut guard, _) = app
                            .linux_overlay_wake
                            .1
                            .wait_timeout(woken, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        *guard = false;
                    }
                } else {
                    std::thread::sleep(wait_dur);
                }
            }

            if let Some(ov) = overlay.as_mut() {
                ov.hide();
            }
            if let Some(clk) = clock.as_mut() {
                clk.hide();
            }
            app.linux_overlay_ready.store(false, Ordering::Release);
            app.linux_clock_ready.store(false, Ordering::Release);
        });
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::MonitorRect;
    use crate::state::SharedApp;
    use std::sync::Arc;

    pub struct InstanceGuard;
    pub fn acquire_single_instance(_notify_existing_panel: bool) -> Option<InstanceGuard> {
        Some(InstanceGuard)
    }

    #[allow(dead_code)]
    pub fn is_wayland() -> bool {
        false
    }

    pub fn init_dpi_awareness() {}
    pub fn attach_parent_console_if_needed() {}
    pub fn enumerate_monitors() -> Vec<MonitorRect> {
        vec![MonitorRect::default()]
    }
    pub fn find_competing_logi_processes() -> Vec<(u32, String)> {
        Vec::new()
    }
    pub fn stop_competing_logi_processes() -> usize {
        0
    }
    pub fn start_platform_worker(_app: Arc<SharedApp>) {}
}

#[cfg(not(windows))]
pub use imp::is_wayland;
pub use imp::{
    acquire_single_instance, attach_parent_console_if_needed, enumerate_monitors,
    find_competing_logi_processes, init_dpi_awareness, start_platform_worker,
    stop_competing_logi_processes,
};
#[cfg(windows)]
pub use imp::{post_overlay_sync, pump_current_thread_messages};

// ---------------------------------------------------------------------------
// GNOME Mutter Wayland `DisplayConfig.GetCurrentState` GVariant parser
// (compiled on all targets so unit tests validate it on both Windows & Linux)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "linux", test))]
fn split_gvariant_items(s: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'\'' => in_str = true,
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth -= 1,
            b',' if depth == 0 => {
                let part = s[start..i].trim();
                if !part.is_empty() {
                    items.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        items.push(tail);
    }
    items
}

#[cfg(any(target_os = "linux", test))]
fn strip_delims(s: &str, open: char, close: char) -> Option<&str> {
    let t = s.trim();
    if t.starts_with(open) && t.ends_with(close) && t.len() >= 2 {
        Some(&t[open.len_utf8()..t.len() - close.len_utf8()])
    } else {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn unquote_gvariant_str(s: &str) -> String {
    let t = s.trim();
    let inner = strip_delims(t, '\'', '\'').unwrap_or(t);
    inner.replace("\\'", "'").replace("\\\\", "\\")
}

#[cfg(any(target_os = "linux", test))]
fn extract_gvariant_prop<'a>(props_dict: &'a str, key: &str) -> Option<&'a str> {
    let inner = strip_delims(props_dict, '{', '}')?;
    let needle = format!("'{}'", key);
    for entry in split_gvariant_items(inner) {
        if let Some(colon) = entry.find(':') {
            if entry[..colon].trim() == needle {
                let val = entry[colon + 1..].trim();
                return Some(strip_delims(val, '<', '>').unwrap_or(val).trim());
            }
        }
    }
    None
}

/// Parse `gdbus call ... org.gnome.Mutter.DisplayConfig.GetCurrentState` output into
/// `MonitorRect`s with EDID display names, primary/built-in flags, and DPI scale.
#[cfg(any(target_os = "linux", test))]
pub fn parse_mutter_display_state(raw: &str) -> Vec<MonitorRect> {
    use std::collections::HashMap;

    let Some(outer) = strip_delims(raw.trim(), '(', ')') else {
        return Vec::new();
    };
    let top = split_gvariant_items(outer);
    if top.len() < 3 {
        return Vec::new();
    }

    struct PhysInfo {
        width: i32,
        height: i32,
        friendly_name: String,
        is_builtin: bool,
    }

    let mut phys_map: HashMap<String, PhysInfo> = HashMap::new();
    if let Some(phys_arr) = strip_delims(top[1], '[', ']') {
        for mon_str in split_gvariant_items(phys_arr) {
            let Some(mon_inner) = strip_delims(mon_str, '(', ')') else {
                continue;
            };
            let parts = split_gvariant_items(mon_inner);
            if parts.len() < 3 {
                continue;
            }
            let Some(id_inner) = strip_delims(parts[0], '(', ')') else {
                continue;
            };
            let id_parts = split_gvariant_items(id_inner);
            if id_parts.len() < 3 {
                continue;
            }
            let connector = unquote_gvariant_str(id_parts[0]);
            let product = unquote_gvariant_str(id_parts[2]);

            let mut width = 1920i32;
            let mut height = 1080i32;
            if let Some(modes_inner) = strip_delims(parts[1], '[', ']') {
                let mut found_current = false;
                for (idx, mode_str) in split_gvariant_items(modes_inner).into_iter().enumerate() {
                    let Some(m_inner) = strip_delims(mode_str, '(', ')') else {
                        continue;
                    };
                    let m_parts = split_gvariant_items(m_inner);
                    if m_parts.len() < 7 {
                        continue;
                    }
                    let is_cur = extract_gvariant_prop(m_parts[6], "is-current") == Some("true");
                    if is_cur || (idx == 0 && !found_current) {
                        if let (Ok(w), Ok(h)) = (
                            m_parts[1].trim().parse::<i32>(),
                            m_parts[2].trim().parse::<i32>(),
                        ) {
                            width = w;
                            height = h;
                            if is_cur {
                                found_current = true;
                            }
                        }
                    }
                }
            }

            let display_name = extract_gvariant_prop(parts[2], "display-name")
                .map(unquote_gvariant_str)
                .unwrap_or_default();
            let friendly_name = if !display_name.is_empty()
                && !display_name.eq_ignore_ascii_case("built-in display")
            {
                display_name
            } else if !product.is_empty() && !product.starts_with("0x") {
                product
            } else {
                String::new()
            };
            let is_builtin = extract_gvariant_prop(parts[2], "is-builtin") == Some("true")
                || connector.starts_with("eDP")
                || connector.starts_with("LVDS")
                || connector.starts_with("DSI");

            phys_map.insert(
                connector,
                PhysInfo {
                    width,
                    height,
                    friendly_name,
                    is_builtin,
                },
            );
        }
    }

    let mut out = Vec::new();
    if let Some(log_arr) = strip_delims(top[2], '[', ']') {
        for lmon_str in split_gvariant_items(log_arr) {
            let Some(l_inner) = strip_delims(lmon_str, '(', ')') else {
                continue;
            };
            let parts = split_gvariant_items(l_inner);
            if parts.len() < 6 {
                continue;
            }
            let Ok(left) = parts[0].trim().parse::<i32>() else {
                continue;
            };
            let Ok(top_y) = parts[1].trim().parse::<i32>() else {
                continue;
            };
            let scale = parts[2].trim().parse::<f32>().unwrap_or(1.0).clamp(0.5, 4.0);
            let transform = parts[3]
                .trim()
                .strip_prefix("uint32 ")
                .unwrap_or(parts[3].trim())
                .trim()
                .parse::<u32>()
                .unwrap_or(0);
            let is_primary = parts[4].trim() == "true";

            let mut connector = String::new();
            if let Some(conns_inner) = strip_delims(parts[5], '[', ']') {
                if let Some(first_conn) = split_gvariant_items(conns_inner).first() {
                    if let Some(c_inner) = strip_delims(first_conn, '(', ')') {
                        if let Some(c0) = split_gvariant_items(c_inner).first() {
                            connector = unquote_gvariant_str(c0);
                        }
                    }
                }
            }

            let phys = phys_map.get(&connector);
            let (raw_w, raw_h, friendly_name, is_internal) = match phys {
                Some(p) => (p.width, p.height, p.friendly_name.clone(), p.is_builtin),
                None => (
                    1920,
                    1080,
                    String::new(),
                    connector.starts_with("eDP") || connector.starts_with("LVDS"),
                ),
            };
            // Mutter transforms 1, 3, 5, 7 represent 90° / 270° rotations (swapped width/height).
            let (phys_w, phys_h) = if transform % 2 == 1 {
                (raw_h, raw_w)
            } else {
                (raw_w, raw_h)
            };
            let width = ((phys_w as f32) / scale).round().max(320.0) as i32;
            let height = ((phys_h as f32) / scale).round().max(240.0) as i32;
            let label_part = if !friendly_name.is_empty() {
                format!("{} ({})", friendly_name, connector)
            } else if !connector.is_empty() {
                connector.clone()
            } else {
                format!("Display {}", out.len() + 1)
            };
            let name = if is_primary {
                format!("{} (Primary) {}x{}", label_part, phys_w, phys_h)
            } else {
                format!("{} ({}x{})", label_part, phys_w, phys_h)
            };

            out.push(MonitorRect {
                name,
                friendly_name,
                left,
                top: top_y,
                width,
                height,
                is_primary,
                is_internal,
                dpi_scale: (scale * 100.0).round() as u32,
            });
        }
    }
    out
}

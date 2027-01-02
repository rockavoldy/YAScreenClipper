//! Safe Rust wrappers around `native/macos_bridge.m` (ScreenCaptureKit,
//! VideoToolbox, AVFoundation, AppKit, IOKit, Mach).

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct YscMonitorInfo {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub primary: i32,
    pub name: [c_char; 128],
}

#[repr(C)]
pub struct YscPacket {
    pub data: *const u8,
    pub len: usize,
    pub pts_hns: i64,
    pub dur_hns: i64,
    pub keyframe: i32,
}

pub type YscVideoPacketFn = extern "C" fn(
    ctx: *mut c_void,
    data: *const u8,
    len: usize,
    pts_hns: i64,
    dur_hns: i64,
    keyframe: i32,
);

pub type YscAudioPacketFn = extern "C" fn(
    ctx: *mut c_void,
    data: *const u8,
    len: usize,
    pts_hns: i64,
    dur_hns: i64,
);

pub type YscHeaderFn = extern "C" fn(
    ctx: *mut c_void,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    codec: u8,
    seq_hdr: *const u8,
    seq_len: usize,
);

pub type YscStatusFn = extern "C" fn(ctx: *mut c_void, is_error: i32, msg: *const c_char);

unsafe extern "C" {
    pub fn ysc_window_set_topmost(ns_view_ptr: *mut c_void, topmost: i32);
    pub fn ysc_window_hide(ns_view_ptr: *mut c_void);
    pub fn ysc_window_show(ns_view_ptr: *mut c_void);
    pub fn ysc_window_set_capture_excluded(ns_view_ptr: *mut c_void, excluded: i32);
    pub fn ysc_copy_files_to_clipboard(
        paths_utf8: *const *const c_char,
        count: usize,
        err_out: *mut c_char,
        err_cap: usize,
    ) -> i32;
    pub fn ysc_foreground_app(
        exe_out: *mut c_char,
        exe_cap: usize,
        fills_monitor_out: *mut i32,
    ) -> i32;
    pub fn ysc_read_power_state(
        on_battery: *mut i32,
        battery_pct: *mut i32,
        avail_ram: *mut u64,
        total_ram: *mut u64,
    ) -> i32;
    pub fn ysc_process_memory(rss_out: *mut u64, private_out: *mut u64);
    pub fn ysc_enumerate_monitors(out: *mut YscMonitorInfo, max_count: usize) -> usize;

    #[allow(clippy::too_many_arguments)]
    pub fn ysc_capture_start(
        monitor_index: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: u8,
        rate_control: u8,
        gop_seconds: u32,
        quality_level: u32,
        capture_sys_audio: i32,
        capture_mic: i32,
        game_gain_permille: *mut u32,
        mic_gain_permille: *mut u32,
        ctx: *mut c_void,
        on_video: YscVideoPacketFn,
        on_audio: YscAudioPacketFn,
        on_header: YscHeaderFn,
        on_status: YscStatusFn,
        adapter_out: *mut c_char,
        adapter_cap: usize,
        encoder_out: *mut c_char,
        encoder_cap: usize,
        is_hardware_out: *mut i32,
    ) -> *mut c_void;
    pub fn ysc_capture_force_keyframe(handle: *mut c_void);
    pub fn ysc_capture_stop(handle: *mut c_void);

    #[allow(clippy::too_many_arguments)]
    pub fn ysc_mux_mp4(
        path_utf8: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        codec: u8,
        seq_hdr: *const u8,
        seq_len: usize,
        video: *const YscPacket,
        video_count: usize,
        audio: *const YscPacket,
        audio_count: usize,
        err_out: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ysc_probe_mp4(
        path_utf8: *const c_char,
        duration_out: *mut f32,
        w_out: *mut u32,
        h_out: *mut u32,
        fps_out: *mut u32,
        has_audio_out: *mut i32,
        err_out: *mut c_char,
        err_cap: usize,
    ) -> i32;

    pub fn ysc_extract_frame_bgra(
        path_utf8: *const c_char,
        at_seconds: f32,
        max_width: u32,
        buf_out: *mut *mut u8,
        w_out: *mut u32,
        h_out: *mut u32,
        err_out: *mut c_char,
        err_cap: usize,
    ) -> i32;
    pub fn ysc_free_buffer(buf: *mut u8);

    pub fn ysc_trim_mp4(
        src_utf8: *const c_char,
        dst_utf8: *const c_char,
        start_s: f32,
        end_s: f32,
        dur_out: *mut f32,
        snapped_out: *mut f32,
        err_out: *mut c_char,
        err_cap: usize,
    ) -> i32;
}

/// Converts a NUL-terminated C string buffer into a Rust `String`.
pub fn cstr_buf(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() }
}

/// Converts a filesystem path into a UTF-8 `CString`.
pub fn path_cstr(path: &Path) -> Result<CString, String> {
    CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())
}

//! Files the app makes: naming and retention, reading a frame, and lossless
//! (stream-copy) trimming.
//!
//! Trimming never re-encodes. We pull *compressed* samples out of an
//! `IMFSourceReader` and push them straight into an `IMFSinkWriter` whose input
//! type equals its output type, which makes the sink writer a pure remuxer.
//! A 60 s 1080p60 clip trims in ~120 ms on an NVMe drive.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[cfg(windows)]
use super::recorder::HNS_PER_SECOND;
use super::recorder::{RecorderError, RResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrimResult {
    pub path: String,
    pub file_name: String,
    pub duration_seconds: f32,
    pub size_bytes: u64,
    pub elapsed_ms: f32,
    /// Stream copy can only cut on key frames; this is where we actually cut.
    pub snapped_start_seconds: f32,
}

/// How many folders below the output folder clips are looked for.
const MAX_SCAN_DEPTH: u32 = 2;

const CLIP_NAME_PREFIX: &str = "YAScreenClipper_";
const CLIP_NAME_TIME: &str = "%Y-%m-%d_%H-%M-%S";

/// The file name a clip saved at `at` gets.
pub fn clip_file_name(at: chrono::NaiveDateTime) -> String {
    format!("{CLIP_NAME_PREFIX}{}.mp4", at.format(CLIP_NAME_TIME))
}

/// Whether the app itself chose this name. Retention only deletes files that
/// pass, so everything else in the output folder is safe from it, including
/// clips the user renamed.
pub fn is_generated_clip_name(name: &str) -> bool {
    name.strip_prefix(CLIP_NAME_PREFIX)
        .and_then(|rest| rest.strip_suffix(".mp4"))
        .and_then(|time| chrono::NaiveDateTime::parse_from_str(time, CLIP_NAME_TIME).ok())
        // The parser also accepts unpadded numbers; the app never writes them.
        .is_some_and(|at| clip_file_name(at) == name)
}

/// Clips the app created before `cutoff_unix_ms`, in `dir` and its per-game
/// folders. Looks at names and timestamps only, so no video file is opened.
pub fn generated_clips_before(dir: &Path, cutoff_unix_ms: i64) -> RResult<Vec<PathBuf>> {
    fn walk(dir: &Path, depth: u32, cutoff: i64, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)?.flatten() {
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_dir() {
                if depth < MAX_SCAN_DEPTH {
                    // An unreadable subfolder only hides its own clips.
                    let _ = walk(&entry.path(), depth + 1, cutoff, out);
                }
                continue;
            }
            if !file_type.is_file()
                || !is_generated_clip_name(&entry.file_name().to_string_lossy())
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            // Unknown age: keep it.
            if created_ms(&meta).is_some_and(|created| created < cutoff) {
                out.push(entry.path());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, 0, cutoff_unix_ms, &mut out)?;
    Ok(out)
}

pub fn delete_clip(path: &Path) -> RResult<()> {
    std::fs::remove_file(path)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeResult {
    pub duration_seconds: f32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
}

/// Creation time in ms, falling back to the modified time.
fn created_ms(meta: &std::fs::Metadata) -> Option<i64> {
    meta.created()
        .or_else(|_| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
}

impl Default for ProbeResult {
    fn default() -> Self {
        Self {
            duration_seconds: 0.0,
            width: 0,
            height: 0,
            fps: 0,
            has_audio: false,
        }
    }
}

pub fn suggested_trim_path(source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "clip".into());
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    let mut candidate = dir.join(format!("{stem}_trim.mp4"));
    let mut n = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}_trim{n}.mp4"));
        n += 1;
    }
    candidate
}

// ===========================================================================
//                        WINDOWS IMPLEMENTATION
// ===========================================================================

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    struct Mf;
    impl Mf {
        fn enter() -> RResult<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                    .map_err(|e| RecorderError::Win(e.message().to_string()))?;
            }
            Ok(Mf)
        }
    }
    impl Drop for Mf {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
        }
    }

    fn wide(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn err(e: windows::core::Error) -> RecorderError {
        RecorderError::Win(format!("{} (0x{:08X})", e.message(), e.code().0 as u32))
    }

    unsafe fn open_reader(path: &Path, compressed: bool) -> RResult<IMFSourceReader> {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4).map_err(err)?;
        let attrs = attrs.ok_or_else(|| RecorderError::Other("reader attrs".into()))?;
        if !compressed {
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                .map_err(err)?;
        }
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .map_err(err)?;
        let w = wide(path);
        MFCreateSourceReaderFromURL(PCWSTR(w.as_ptr()), &attrs).map_err(err)
    }

    pub(super) fn probe(path: &Path) -> RResult<ProbeResult> {
        let _mf = Mf::enter()?;
        unsafe {
            let reader = open_reader(path, true)?;
            let mut out = ProbeResult::default();

            if let Ok(v) = reader.GetPresentationAttribute(
                MF_SOURCE_READER_MEDIASOURCE.0 as u32,
                &MF_PD_DURATION,
            ) {
                if let Ok(hval) = windows::Win32::System::Com::StructuredStorage::PropVariantToInt64(&v) {
                    out.duration_seconds = hval as f32 / HNS_PER_SECOND as f32;
                }
            }

            if let Ok(t) = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            {
                if let Ok(size) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
                    out.width = (size >> 32) as u32;
                    out.height = (size & 0xFFFF_FFFF) as u32;
                }
                if let Ok(rate) = t.GetUINT64(&MF_MT_FRAME_RATE) {
                    let num = (rate >> 32) as u32;
                    let den = (rate & 0xFFFF_FFFF) as u32;
                    out.fps = num.checked_div(den).unwrap_or(num);
                }
            }
            out.has_audio = reader
                .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
                .is_ok();
            Ok(out)
        }
    }

    pub(super) fn extract_frame_png(
        path: &Path,
        at_seconds: f32,
        max_width: u32,
    ) -> RResult<Vec<u8>> {
        let _mf = Mf::enter()?;
        unsafe {
            let reader = open_reader(path, false)?;

            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(err)?;
            reader
                .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
                .map_err(err)?;

            let rgb = MFCreateMediaType().map_err(err)?;
            rgb.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err)?;
            rgb.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(err)?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &rgb,
                )
                .map_err(err)?;

            // Seek (key-frame accurate is fine for a thumbnail).
            let pos = (at_seconds as f64 * HNS_PER_SECOND as f64) as i64;
            let var = windows::core::PROPVARIANT::from(pos);
            let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &var);

            let current = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                .map_err(err)?;
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE).map_err(err)?;
            let w = (size >> 32) as u32;
            let h = (size & 0xFFFF_FFFF) as u32;
            if w == 0 || h == 0 {
                return Err(RecorderError::Other("thumbnail: zero frame size".into()));
            }

            // Pull frames until we get a real one (first reads can be empty).
            let mut sample: Option<IMFSample> = None;
            for _ in 0..24 {
                let mut stream_index = 0u32;
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut s: Option<IMFSample> = None;
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        Some(&mut stream_index),
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut s),
                    )
                    .map_err(err)?;
                if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    break;
                }
                if s.is_some() {
                    sample = s;
                    break;
                }
            }

            let sample = sample.ok_or_else(|| RecorderError::Other("thumbnail: no frame".into()))?;
            let buffer = sample.ConvertToContiguousBuffer().map_err(err)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut len)).map_err(err)?;
            let src = std::slice::from_raw_parts(ptr, len as usize);

            // Box-filter downscale (<= max_width px wide; 0 = native size) and
            // swap BGRA ➜ RGB.
            let target_w = if max_width == 0 { w } else { max_width.min(w) };
            let target_h = ((target_w as f32) * h as f32 / w as f32).round().max(1.0) as u32;
            let mut rgb_buf = vec![0u8; (target_w * target_h * 3) as usize];
            let stride = (w * 4) as usize;
            for y in 0..target_h {
                let sy = (y as u64 * h as u64 / target_h as u64) as usize;
                for x in 0..target_w {
                    let sx = (x as u64 * w as u64 / target_w as u64) as usize;
                    let si = sy * stride + sx * 4;
                    if si + 2 < src.len() {
                        let di = ((y * target_w + x) * 3) as usize;
                        rgb_buf[di] = src[si + 2];
                        rgb_buf[di + 1] = src[si + 1];
                        rgb_buf[di + 2] = src[si];
                    }
                }
            }
            let _ = buffer.Unlock();

            let mut png = Vec::new();
            {
                let encoder = image::codecs::png::PngEncoder::new_with_quality(
                    &mut png,
                    image::codecs::png::CompressionType::Fast,
                    image::codecs::png::FilterType::Adaptive,
                );
                image::ImageEncoder::write_image(
                    encoder,
                    &rgb_buf,
                    target_w,
                    target_h,
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| RecorderError::Other(format!("png encode: {e}")))?;
            }

            Ok(png)
        }
    }

    /// Key-frame accurate stream copy - no decode, no encode.
    pub(super) fn trim(
        source: &Path,
        dest: &Path,
        start: f32,
        end: f32,
    ) -> RResult<(f32, f32)> {
        let _mf = Mf::enter()?;
        unsafe {
            let reader = open_reader(source, true)?;
            let mut video_stream_idx = None;
            let mut audio_stream_idx = None;
            for i in 0..16 {
                if let Ok(st) = reader.GetNativeMediaType(i, 0) {
                    if let Ok(major) = st.GetGUID(&MF_MT_MAJOR_TYPE) {
                        if major == MFMediaType_Video && video_stream_idx.is_none() {
                            video_stream_idx = Some(i);
                        } else if major == MFMediaType_Audio && audio_stream_idx.is_none() {
                            audio_stream_idx = Some(i);
                        }
                    }
                }
            }
            let video_stream_idx =
                video_stream_idx.ok_or_else(|| RecorderError::Other("no video stream".into()))?;

            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(err)?;
            reader
                .SetStreamSelection(video_stream_idx, true)
                .map_err(err)?;

            let video_type = reader
                .GetNativeMediaType(video_stream_idx, 0)
                .map_err(err)?;

            let audio_type = if let Some(idx) = audio_stream_idx {
                let _ = reader.SetStreamSelection(idx, true);
                reader.GetNativeMediaType(idx, 0).ok()
            } else {
                None
            };

            // ---- sink ----
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 4).map_err(err)?;
            let attrs = attrs.ok_or_else(|| RecorderError::Other("sink attrs".into()))?;
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(err)?;
            let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

            let w = wide(dest);
            let writer =
                MFCreateSinkWriterFromURL(PCWSTR(w.as_ptr()), None, &attrs).map_err(err)?;

            let v_out = writer.AddStream(&video_type).map_err(err)?;
            writer
                .SetInputMediaType(v_out, &video_type, None)
                .map_err(err)?; // identical ⇒ pass-through

            let a_out = match audio_type.as_ref() {
                Some(t) => {
                    let s = writer.AddStream(t).map_err(err)?;
                    writer.SetInputMediaType(s, t, None).map_err(err)?;
                    Some(s)
                }
                None => None,
            };

            writer.BeginWriting().map_err(err)?;

            // ---- seek: MF snaps backwards to the closest key frame ----
            let start_hns = (start.max(0.0) as f64 * HNS_PER_SECOND as f64) as i64;
            let end_hns = (end.max(0.0) as f64 * HNS_PER_SECOND as f64) as i64;
            let var = windows::core::PROPVARIANT::from(start_hns);
            reader
                .SetCurrentPosition(&windows::core::GUID::zeroed(), &var)
                .map_err(err)?;

            let mut base: Option<i64> = None;
            let mut snapped = start;
            let mut last_end = start_hns;

            loop {
                let mut stream_index = 0u32;
                let mut flags = 0u32;
                let mut ts = 0i64;
                let mut sample: Option<IMFSample> = None;
                reader
                    .ReadSample(
                        MF_SOURCE_READER_ANY_STREAM.0 as u32,
                        0,
                        Some(&mut stream_index),
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .map_err(err)?;

                if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    break;
                }
                let Some(sample) = sample else { continue };
                if ts > end_hns {
                    break;
                }

                if base.is_none() {
                    base = Some(ts);
                    snapped = ts as f32 / HNS_PER_SECOND as f32;
                }
                let rebased = (ts - base.unwrap()).max(0);
                sample.SetSampleTime(rebased).map_err(err)?;
                last_end = ts + sample.GetSampleDuration().unwrap_or(0);

                let target = if stream_index == video_stream_idx {
                    Some(v_out)
                } else if Some(stream_index) == audio_stream_idx {
                    a_out
                } else {
                    None
                };
                if let Some(t) = target {
                    writer.WriteSample(t, &sample).map_err(err)?;
                }
            }

            writer.Finalize().map_err(err)?;
            let duration = (last_end - base.unwrap_or(start_hns)).max(0) as f32
                / HNS_PER_SECOND as f32;
            Ok((duration, snapped))
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::platform::macos;
    use std::ffi::c_char;

    pub(super) fn probe(path: &Path) -> RResult<ProbeResult> {
        let cpath = macos::path_cstr(path).map_err(RecorderError::Other)?;
        let mut dur = 0f32;
        let mut w = 0u32;
        let mut h = 0u32;
        let mut fps = 0u32;
        let mut has_audio = 0i32;
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            macos::ysc_probe_mp4(
                cpath.as_ptr(),
                &mut dur,
                &mut w,
                &mut h,
                &mut fps,
                &mut has_audio,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc != 0 {
            return Err(RecorderError::Other(macos::cstr_buf(&err)));
        }
        Ok(ProbeResult {
            duration_seconds: dur,
            width: w,
            height: h,
            fps,
            has_audio: has_audio != 0,
        })
    }

    pub(super) fn extract_frame_png(
        path: &Path,
        at_seconds: f32,
        max_width: u32,
    ) -> RResult<Vec<u8>> {
        let cpath = macos::path_cstr(path).map_err(RecorderError::Other)?;
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut w = 0u32;
        let mut h = 0u32;
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            macos::ysc_extract_frame_bgra(
                cpath.as_ptr(),
                at_seconds,
                max_width,
                &mut buf,
                &mut w,
                &mut h,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc != 0 || buf.is_null() {
            return Err(RecorderError::Other(macos::cstr_buf(&err)));
        }
        let byte_len = (w as usize) * (h as usize) * 4;
        let bgra = unsafe { std::slice::from_raw_parts(buf, byte_len).to_vec() };
        unsafe { macos::ysc_free_buffer(buf) };

        let mut rgba = Vec::with_capacity(byte_len);
        for px in bgra.chunks_exact(4) {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        image::ImageEncoder::write_image(
            encoder,
            &rgba,
            w,
            h,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| RecorderError::Other(format!("png encode: {e}")))?;
        Ok(out)
    }

    pub(super) fn trim(source: &Path, dest: &Path, start: f32, end: f32) -> RResult<(f32, f32)> {
        let csrc = macos::path_cstr(source).map_err(RecorderError::Other)?;
        let cdst = macos::path_cstr(dest).map_err(RecorderError::Other)?;
        let mut dur = 0f32;
        let mut snapped = start;
        let mut err = [0 as c_char; 256];
        let rc = unsafe {
            macos::ysc_trim_mp4(
                csrc.as_ptr(),
                cdst.as_ptr(),
                start,
                end,
                &mut dur,
                &mut snapped,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if rc != 0 {
            return Err(RecorderError::Other(macos::cstr_buf(&err)));
        }
        Ok((dur, snapped))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::*;

    pub(super) fn probe(path: &Path) -> RResult<ProbeResult> {
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration:stream=codec_type,width,height,r_frame_rate",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .map_err(|e| RecorderError::Other(format!("ffprobe unavailable: {e}")))?;
        if !out.status.success() {
            return Err(RecorderError::Other(format!("ffprobe exited {}", out.status)));
        }
        let v: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|e| RecorderError::Other(e.to_string()))?;
        let duration_seconds = v
            .get("format")
            .and_then(|f| f.get("duration"))
            .and_then(|d| d.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let mut width = 0;
        let mut height = 0;
        let mut fps = 0;
        let mut has_audio = false;
        if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
            for s in streams {
                match s.get("codec_type").and_then(|t| t.as_str()) {
                    Some("video") if width == 0 => {
                        width = s.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                        height = s.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                        if let Some(r) = s.get("r_frame_rate").and_then(|x| x.as_str()) {
                            if let Some((n, d)) = r.split_once('/') {
                                let n: f32 = n.parse().unwrap_or(0.0);
                                let d: f32 = d.parse::<f32>().unwrap_or(1.0).max(1.0);
                                fps = (n / d).round() as u32;
                            }
                        }
                    }
                    Some("audio") => has_audio = true,
                    _ => {}
                }
            }
        }
        Ok(ProbeResult {
            duration_seconds,
            width,
            height,
            fps,
            has_audio,
        })
    }

    pub(super) fn extract_frame_png(
        path: &Path,
        at_seconds: f32,
        max_width: u32,
    ) -> RResult<Vec<u8>> {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-v", "error", "-ss", &format!("{at_seconds:.3}"), "-i"])
            .arg(path)
            .args(["-frames:v", "1"]);
        if max_width > 0 {
            cmd.args(["-vf", &format!("scale='min({max_width},iw)':-2")]);
        }
        let out = cmd
            .args(["-f", "image2pipe", "-vcodec", "png", "-"])
            .output()
            .map_err(|e| RecorderError::Other(format!("ffmpeg unavailable: {e}")))?;
        if !out.status.success() || out.stdout.is_empty() {
            return Err(RecorderError::Other("ffmpeg frame extract failed".into()));
        }
        Ok(out.stdout)
    }

    pub(super) fn trim(source: &Path, dest: &Path, start: f32, end: f32) -> RResult<(f32, f32)> {
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-ss", &format!("{start:.3}"), "-to", &format!("{end:.3}"), "-i"])
            .arg(source)
            .args(["-c", "copy", "-movflags", "+faststart"])
            .arg(dest)
            .status()
            .map_err(|e| RecorderError::Other(format!("ffmpeg unavailable: {e}")))?;
        if !status.success() {
            return Err(RecorderError::Other(format!("ffmpeg trim exited {status}")));
        }
        Ok((end - start, start))
    }
}

// ---------------------------------------------------------------------------
// Public dispatch
// ---------------------------------------------------------------------------

pub fn probe(path: &Path) -> RResult<ProbeResult> {
    imp::probe(path)
}

/// PNG at any requested width (`0` = native resolution), as raw bytes.
pub fn extract_frame_png_bytes(path: &Path, at_seconds: f32, max_width: u32) -> RResult<Vec<u8>> {
    imp::extract_frame_png(path, at_seconds, max_width)
}

pub fn trim_stream_copy(
    source: &Path,
    dest: &Path,
    start: f32,
    end: f32,
) -> RResult<TrimResult> {
    if end <= start {
        return Err(RecorderError::Other(
            "trim end must be greater than trim start".into(),
        ));
    }
    if !source.exists() {
        return Err(RecorderError::Io(format!(
            "source clip not found: {}",
            source.display()
        )));
    }
    let t0 = std::time::Instant::now();
    let (duration, snapped) = imp::trim(source, dest, start, end)?;
    let size_bytes = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);

    Ok(TrimResult {
        path: dest.to_string_lossy().to_string(),
        file_name: dest
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        duration_seconds: duration,
        size_bytes,
        elapsed_ms: t0.elapsed().as_secs_f32() * 1000.0,
        snapped_start_seconds: snapped,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        clip_file_name, is_generated_clip_name, suggested_trim_path,
    };

    /// Unique temp dir per test process so parallel runs never collide.
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yascreenclipper-lib-test-{}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_names_the_app_generates_are_recognised() {
        let now = chrono::Local::now().naive_local();
        assert!(is_generated_clip_name(&clip_file_name(now)));
        assert!(is_generated_clip_name("YAScreenClipper_2026-12-30_09-05-07.mp4"));
        for other in [
            "holiday.mp4",
            "ClipFlow_2025-01-02_03-04-05.mp4",
            "YAScreenClipper_best round.mp4",
            "YAScreenClipper_2026-12-30_09-05-07_trim.mp4",
            "YAScreenClipper_2026-12-30_09-05-07.mkv",
            "YAScreenClipper_2026-13-30_09-05-07.mp4",
            "YAScreenClipper_2026-12-3_9-5-7.mp4",
            "my YAScreenClipper_2026-12-30_09-05-07.mp4",
        ] {
            assert!(!is_generated_clip_name(other), "{other}");
        }
    }

    #[test]
    fn suggests_basename_trim_mp4_when_free() {
        let dir = temp_dir("free");
        let src = dir.join("clutch.mp4");
        std::fs::write(&src, b"x").unwrap();
        let got = suggested_trim_path(&src);
        assert_eq!(got, dir.join("clutch_trim.mp4"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn never_reuses_an_existing_trim_file() {
        let dir = temp_dir("collision");
        let src = dir.join("clutch.mp4");
        std::fs::write(&src, b"x").unwrap();

        // Simulate an existing trim from a previous edit.
        std::fs::write(dir.join("clutch_trim.mp4"), b"x").unwrap();
        assert_eq!(
            suggested_trim_path(&src),
            dir.join("clutch_trim2.mp4")
        );

        // Both slots taken -> keeps bumping.
        std::fs::write(dir.join("clutch_trim2.mp4"), b"x").unwrap();
        assert_eq!(
            suggested_trim_path(&src),
            dir.join("clutch_trim3.mp4")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn split_halves_get_distinct_names() {
        // The split flow calls suggested_trim_path twice back-to-back; the
        // first result existing on disk must force the second to differ, so
        // part A can never overwrite part B.
        let dir = temp_dir("split");
        let src = dir.join("match.mp4");
        std::fs::write(&src, b"x").unwrap();

        let part_a = suggested_trim_path(&src);
        std::fs::write(&part_a, b"x").unwrap(); // part A lands on disk
        let part_b = suggested_trim_path(&src);
        assert_ne!(part_a, part_b);
        assert_eq!(part_a, dir.join("match_trim.mp4"));
        assert_eq!(part_b, dir.join("match_trim2.mp4"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn handles_sources_without_parent_or_stem() {
        // A bare relative file name still gets a sane sibling path.
        let got = suggested_trim_path(Path::new("bare.mp4"));
        assert_eq!(got, PathBuf::from("bare_trim.mp4"));
    }
}

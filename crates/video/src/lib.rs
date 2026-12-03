//! Decoding of H.264 / HEVC access units into NV12 frames, using the platform's hardware
//! decoder when available (VA-API / CUDA on Linux, VideoToolbox on macOS, D3D11VA / DXVA2
//! on Windows) and falling back to software decoding otherwise.
//!
//! Input is one access unit per call (Annex-B, exactly as a camera's I/P frame arrives).
//! Output is always NV12 (a full-resolution Y plane plus a half-resolution interleaved UV
//! plane, tightly packed) so the renderer needs a single shader path.

use std::ffi::c_void;
use std::sync::Once;

use ff::ffi;
use ff::format::Pixel;
pub use ffmpeg_next as ff;

mod audio;
mod mp4;
pub use audio::{ADPCM_HIGH_NIBBLE_FIRST, AdpcmEncoder, AudioCodec, AudioDecoder, Pcm};
pub use mp4::{AUDIO_WAIT_MS, AacConfig, Mp4Writer, adts_payload, parameter_sets};

/// Video codec of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
}

/// Whether to try hardware decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwMode {
    Auto,
    Off,
}

/// YUV → RGB matrix to use for a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    Bt601,
    Bt709,
}

/// A decoded picture in tightly packed NV12.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// `width * height` luma bytes.
    pub y: Vec<u8>,
    /// `chroma_width() * chroma_height()` interleaved Cb,Cr pairs (2 bytes each).
    pub uv: Vec<u8>,
    pub color: ColorSpace,
    pub full_range: bool,
    pub pts_us: Option<i64>,
    /// True when the frame came out of a hardware decoder.
    pub hw: bool,
}

impl Frame {
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }
    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ffmpeg: {0}")]
    Ffmpeg(#[from] ff::Error),
    #[error("no {0:?} decoder in this FFmpeg build")]
    NoDecoder(Codec),
    #[error("no AAC decoder in this FFmpeg build")]
    NoAudioDecoder,
    #[error("copying a frame out of the hardware decoder failed ({0})")]
    HwTransfer(i32),
}

/// Owned reference to an FFmpeg hardware device context.
struct HwDevice(*mut ffi::AVBufferRef);
// SAFETY: AVBufferRef is reference counted with atomic ops; we only unref it on drop.
unsafe impl Send for HwDevice {}
impl Drop for HwDevice {
    fn drop(&mut self) {
        unsafe { ffi::av_buffer_unref(&mut self.0) };
    }
}

pub struct Decoder {
    dec: ff::decoder::Video,
    codec: Codec,
    _hw_device: Option<HwDevice>,
    hw_fmt: Option<ffi::AVPixelFormat>,
    hw_name: Option<&'static str>,
    raw: ff::frame::Video,
    sw: ff::frame::Video,
    scaler: Option<(ff::software::scaling::Context, Pixel, u32, u32)>,
}

// SAFETY: the decoder is only ever used from one thread at a time (moved, never shared).
unsafe impl Send for Decoder {}

pub(crate) static INIT: Once = Once::new();

fn hw_candidates() -> Vec<(ffi::AVHWDeviceType, &'static str)> {
    use ffi::AVHWDeviceType::*;
    // Allow forcing a backend (or disabling) for debugging: NVRLINK_HWACCEL=vaapi|cuda|none…
    if let Ok(force) = std::env::var("NVRLINK_HWACCEL") {
        let t = match force.to_ascii_lowercase().as_str() {
            "vaapi" => Some((AV_HWDEVICE_TYPE_VAAPI, "VA-API")),
            "cuda" | "nvdec" => Some((AV_HWDEVICE_TYPE_CUDA, "NVDEC")),
            "videotoolbox" => Some((AV_HWDEVICE_TYPE_VIDEOTOOLBOX, "VideoToolbox")),
            "d3d11va" => Some((AV_HWDEVICE_TYPE_D3D11VA, "D3D11VA")),
            "dxva2" => Some((AV_HWDEVICE_TYPE_DXVA2, "DXVA2")),
            _ => None,
        };
        return t.into_iter().collect();
    }
    if cfg!(target_os = "macos") {
        vec![(AV_HWDEVICE_TYPE_VIDEOTOOLBOX, "VideoToolbox")]
    } else if cfg!(target_os = "windows") {
        vec![
            (AV_HWDEVICE_TYPE_D3D11VA, "D3D11VA"),
            (AV_HWDEVICE_TYPE_DXVA2, "DXVA2"),
        ]
    } else {
        vec![
            (AV_HWDEVICE_TYPE_VAAPI, "VA-API"),
            (AV_HWDEVICE_TYPE_CUDA, "NVDEC"),
        ]
    }
}

/// `get_format` callback: pick the hardware format stored in `opaque`, else the first
/// software format FFmpeg offers (which makes the decoder fall back to software).
unsafe extern "C" fn get_hw_format(
    s: *mut ffi::AVCodecContext,
    fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    unsafe {
        let want = (*s).opaque as isize as i32;
        let mut p = fmts;
        let mut first_sw = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == want {
                return *p;
            }
            let desc = ffi::av_pix_fmt_desc_get(*p);
            let is_hw =
                !desc.is_null() && ((*desc).flags & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0;
            if !is_hw && first_sw == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                first_sw = *p;
            }
            p = p.add(1);
        }
        log::warn!("hardware format not offered by decoder; falling back to software");
        first_sw
    }
}

impl Decoder {
    pub fn new(codec: Codec, mode: HwMode) -> Result<Self, Error> {
        INIT.call_once(|| {
            let _ = ff::init();
            ff::util::log::set_level(ff::util::log::Level::Error);
        });
        let id = match codec {
            Codec::H264 => ff::codec::Id::H264,
            Codec::Hevc => ff::codec::Id::HEVC,
        };
        let av_codec = ff::decoder::find(id).ok_or(Error::NoDecoder(codec))?;
        let mut ctx = ff::codec::Context::new_with_codec(av_codec);

        let mut hw_device = None;
        let mut hw_fmt = None;
        let mut hw_name = None;
        unsafe {
            let p = ctx.as_mut_ptr();
            (*p).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*p).flags2 |= ffi::AV_CODEC_FLAG2_FAST;
            // Slice threads only: frame threading adds a frame of latency per thread.
            (*p).thread_type = ffi::FF_THREAD_SLICE;

            if mode == HwMode::Auto {
                for (dev_type, name) in hw_candidates() {
                    let Some(fmt) = find_hw_pix_fmt(av_codec.as_ptr(), dev_type) else {
                        continue;
                    };
                    let mut buf: *mut ffi::AVBufferRef = std::ptr::null_mut();
                    let r = ffi::av_hwdevice_ctx_create(
                        &mut buf,
                        dev_type,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    );
                    if r < 0 || buf.is_null() {
                        log::info!("{name} not available ({r})");
                        continue;
                    }
                    (*p).hw_device_ctx = ffi::av_buffer_ref(buf);
                    (*p).opaque = fmt as i32 as isize as *mut c_void;
                    (*p).get_format = Some(get_hw_format);
                    hw_device = Some(HwDevice(buf));
                    hw_fmt = Some(fmt);
                    hw_name = Some(name);
                    break;
                }
            }
        }
        let dec = ctx.decoder().video()?;
        Ok(Self {
            dec,
            codec,
            _hw_device: hw_device,
            hw_fmt,
            hw_name,
            raw: ff::frame::Video::empty(),
            sw: ff::frame::Video::empty(),
            scaler: None,
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Name of the hardware backend this decoder was set up with, if any. Whether a given
    /// frame really came out of it is reported per frame in [`Frame::hw`].
    pub fn hw_backend(&self) -> Option<&'static str> {
        self.hw_name
    }

    /// Feed one access unit; returns any frames that became available.
    pub fn decode(&mut self, au: &[u8], pts_us: Option<i64>) -> Result<Vec<Frame>, Error> {
        let mut pkt = ff::Packet::copy(au);
        pkt.set_pts(pts_us);
        let mut out = Vec::new();
        match self.dec.send_packet(&pkt) {
            Ok(()) => {}
            // Decoder full: drain, then retry once.
            Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                self.drain(&mut out)?;
                self.dec.send_packet(&pkt)?;
            }
            Err(e) => return Err(e.into()),
        }
        self.drain(&mut out)?;
        Ok(out)
    }

    /// Signal end of stream and return the frames still buffered in the decoder.
    pub fn flush(&mut self) -> Result<Vec<Frame>, Error> {
        let mut out = Vec::new();
        self.dec.send_eof()?;
        self.drain(&mut out)?;
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<Frame>) -> Result<(), Error> {
        loop {
            match self.dec.receive_frame(&mut self.raw) {
                Ok(()) => out.push(self.convert()?),
                Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                    return Ok(());
                }
                Err(ff::Error::Eof) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn convert(&mut self) -> Result<Frame, Error> {
        let raw_fmt: ffi::AVPixelFormat = self.raw.format().into();
        let pts = self.raw.pts();
        let is_hw = Some(raw_fmt) == self.hw_fmt;
        if is_hw {
            unsafe {
                ffi::av_frame_unref(self.sw.as_mut_ptr());
                let r = ffi::av_hwframe_transfer_data(self.sw.as_mut_ptr(), self.raw.as_ptr(), 0);
                if r < 0 {
                    return Err(Error::HwTransfer(r));
                }
                // Keep colour metadata from the original frame.
                (*self.sw.as_mut_ptr()).color_range = (*self.raw.as_ptr()).color_range;
                (*self.sw.as_mut_ptr()).colorspace = (*self.raw.as_ptr()).colorspace;
            }
            let src = std::mem::replace(&mut self.sw, ff::frame::Video::empty());
            let f = self.nv12_from(&src, pts, true);
            self.sw = src;
            f
        } else {
            let src = std::mem::replace(&mut self.raw, ff::frame::Video::empty());
            let f = self.nv12_from(&src, pts, false);
            self.raw = src;
            f
        }
    }

    fn nv12_from(
        &mut self,
        f: &ff::frame::Video,
        pts: Option<i64>,
        hw: bool,
    ) -> Result<Frame, Error> {
        let (w, h) = (f.width(), f.height());
        let fmt = f.format();
        let full_range = f.color_range() == ff::color::Range::JPEG || fmt == Pixel::YUVJ420P;
        let color = match f.color_space() {
            ff::color::Space::BT709 => ColorSpace::Bt709,
            ff::color::Space::BT470BG | ff::color::Space::SMPTE170M => ColorSpace::Bt601,
            _ if h >= 720 => ColorSpace::Bt709,
            _ => ColorSpace::Bt601,
        };
        let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
        let mut frame = Frame {
            width: w,
            height: h,
            y: Vec::with_capacity(w as usize * h as usize),
            uv: Vec::with_capacity(cw * ch * 2),
            color,
            full_range,
            pts_us: pts,
            hw,
        };
        match fmt {
            Pixel::NV12 => {
                copy_plane(f, 0, w as usize, h as usize, &mut frame.y);
                copy_plane(f, 1, cw * 2, ch, &mut frame.uv);
            }
            Pixel::YUV420P | Pixel::YUVJ420P => {
                copy_plane(f, 0, w as usize, h as usize, &mut frame.y);
                let (us, vs) = (f.stride(1), f.stride(2));
                let (ud, vd) = (f.data(1), f.data(2));
                for row in 0..ch {
                    let (u, v) = (&ud[row * us..row * us + cw], &vd[row * vs..row * vs + cw]);
                    for i in 0..cw {
                        frame.uv.push(u[i]);
                        frame.uv.push(v[i]);
                    }
                }
            }
            other => {
                // Anything else (10-bit, 4:2:2, …): convert to NV12 with swscale.
                let rebuild = !matches!(&self.scaler, Some((_, p, sw, sh)) if *p == other && *sw == w && *sh == h);
                if rebuild {
                    let ctx = ff::software::scaling::Context::get(
                        other,
                        w,
                        h,
                        Pixel::NV12,
                        w,
                        h,
                        ff::software::scaling::Flags::BILINEAR,
                    )?;
                    self.scaler = Some((ctx, other, w, h));
                }
                let mut conv = ff::frame::Video::empty();
                self.scaler.as_mut().unwrap().0.run(f, &mut conv)?;
                copy_plane(&conv, 0, w as usize, h as usize, &mut frame.y);
                copy_plane(&conv, 1, cw * 2, ch, &mut frame.uv);
            }
        }
        Ok(frame)
    }
}

fn copy_plane(
    f: &ff::frame::Video,
    plane: usize,
    row_bytes: usize,
    rows: usize,
    dst: &mut Vec<u8>,
) {
    let stride = f.stride(plane);
    let data = f.data(plane);
    for r in 0..rows {
        dst.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
    }
}

unsafe fn find_hw_pix_fmt(
    codec: *const ffi::AVCodec,
    dev: ffi::AVHWDeviceType,
) -> Option<ffi::AVPixelFormat> {
    let mut i = 0;
    loop {
        let cfg = unsafe { ffi::avcodec_get_hw_config(codec, i) };
        if cfg.is_null() {
            return None;
        }
        let cfg = unsafe { &*cfg };
        if cfg.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            && cfg.device_type == dev
        {
            return Some(cfg.pix_fmt);
        }
        i += 1;
    }
}

/// Detect the codec of an Annex-B access unit from its first parameter-set NAL.
/// Returns `None` when no SPS/PPS/VPS is present (e.g. a P-frame).
pub fn sniff_codec(au: &[u8]) -> Option<Codec> {
    let mut i = 0;
    while i + 4 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let b = au[i + 3];
            if b & 0x80 == 0 {
                let hevc = (b >> 1) & 0x3f;
                if matches!(hevc, 32..=34) && au[i + 4] == 1 {
                    return Some(Codec::Hevc);
                }
                if matches!(b & 0x1f, 7 | 8) {
                    return Some(Codec::H264);
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_h264_and_hevc() {
        assert_eq!(
            sniff_codec(&[0, 0, 0, 1, 0x67, 0x42, 0x00]),
            Some(Codec::H264)
        );
        assert_eq!(sniff_codec(&[0, 0, 1, 0x68, 0xce, 0x38]), Some(Codec::H264));
        assert_eq!(
            sniff_codec(&[0, 0, 0, 1, 0x40, 0x01, 0x0c]),
            Some(Codec::Hevc)
        );
        assert_eq!(
            sniff_codec(&[0, 0, 0, 1, 0x42, 0x01, 0x01]),
            Some(Codec::Hevc)
        );
        // A P-slice alone has no parameter sets.
        assert_eq!(sniff_codec(&[0, 0, 0, 1, 0x41, 0x9a, 0x00]), None);
    }
}

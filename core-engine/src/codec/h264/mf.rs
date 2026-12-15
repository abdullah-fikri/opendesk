//! H.264 through Media Foundation: hardware encoder MFT when available (NVENC/QSV/AMF expose async MFTs),
//! the Microsoft software MFT otherwise; the viewer decodes with the Microsoft H.264 decoder MFT, on the GPU
//! (DXVA through a D3D11 device manager) when the driver allows, else in software.
//! Colour conversion is BT.709 limited range on both ends, done on the CPU.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, S_OK, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use super::{EncoderTuning, bgra_to_nv12, nal_types, nv12_to_rgba};

type Result<T> = windows::core::Result<T>;

pub(super) fn fail() -> windows::core::Error {
    windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
}

/// COM (MTA) for the calling thread plus process-wide MFStartup.
fn ensure_mf() -> Result<()> {
    static STARTED: OnceLock<bool> = OnceLock::new();
    unsafe {
        // S_FALSE / RPC_E_CHANGED_MODE are fine: COM is usable on this thread either way.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    if *STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() }) { Ok(()) } else { Err(fail()) }
}

fn var_u32(v: u32) -> VARIANT {
    let mut x = VARIANT::default();
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    x
}

fn var_bool(v: bool) -> VARIANT {
    let mut x = VARIANT::default();
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL(if v { -1 } else { 0 });
    }
    x
}

/// False when `OPENDESK_ENCODER_TUNING=0` asks for the encoder settings without quality-vs-speed and VBV tuning
/// (the behaviour before they existed); read once.
fn tuning_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("OPENDESK_ENCODER_TUNING").map(|v| v != "0").unwrap_or(true))
}

/// VBV buffer size in bits for `bitrate` bits per second at `fps` with `vbv_frames` frames of headroom.
fn vbv_bits(bitrate: u32, fps: u32, vbv_frames: u32) -> u32 {
    (bitrate as u64 * vbv_frames.max(1) as u64 / fps.max(1) as u64).min(u32::MAX as u64) as u32
}

/// True only when the encoder answers S_OK: the generated `ICodecAPI::IsSupported` wrapper also maps S_FALSE
/// ("not supported") to `Ok`.
fn supports(c: &ICodecAPI, api: &GUID) -> bool {
    // SAFETY: a COM call on a live interface pointer with a GUID that outlives it, as the wrapper itself makes.
    unsafe { (Interface::vtable(c).IsSupported)(Interface::as_raw(c), api) == S_OK }
}

/// Applies the tuning settings `c` supports, each one only when `IsSupported` says so; a setting that is
/// unsupported or rejected is skipped and the encoder runs as without it. Returns a summary for the log and
/// whether the VBV limit is in place (then it follows bitrate changes).
fn apply_tuning(c: &ICodecAPI, bitrate: u32, fps: u32, tuning: EncoderTuning) -> (String, bool) {
    let set = |api: &GUID, value: u32| supports(c, api) && unsafe { c.SetValue(api, &var_u32(value)) }.is_ok();
    let speed = set(&CODECAPI_AVEncCommonQualityVsSpeed, tuning.quality_vs_speed);
    let vbv = set(&CODECAPI_AVEncCommonBufferSize, vbv_bits(bitrate, fps, tuning.vbv_frames));
    let (mut applied, mut skipped) = (Vec::new(), Vec::new());
    for (ok, label) in [
        (speed, format!("quality-vs-speed {}", tuning.quality_vs_speed)),
        (vbv, format!("vbv {} frames", tuning.vbv_frames)),
    ] {
        if ok { applied.push(label) } else { skipped.push(label) }
    }
    let mut summary = format!("tuning: {}", if applied.is_empty() { "none".into() } else { applied.join(", ") });
    if !skipped.is_empty() {
        summary += &format!("; not supported: {}", skipped.join(", "));
    }
    (summary, vbv)
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(t)
    }
}

/// Memory buffer kept across frames so each one does not allocate a new buffer; replaced only when a frame needs
/// more room. Owned by its encoder/decoder, so a rebuilt transform starts with a fresh one.
#[derive(Default)]
struct BufferCache(Option<IMFMediaBuffer>);

impl BufferCache {
    /// A buffer of at least `size` bytes with its current length reset to 0.
    fn get(&mut self, size: u32) -> Result<IMFMediaBuffer> {
        unsafe {
            if let Some(b) = &self.0
                && b.GetMaxLength()? >= size
            {
                b.SetCurrentLength(0)?;
                return Ok(b.clone());
            }
            let b = MFCreateMemoryBuffer(size)?;
            self.0 = Some(b.clone());
            Ok(b)
        }
    }
}

// Input samples stay one per frame: the Microsoft and hardware H.264 MFTs do not set
// MFT_INPUT_STREAM_DOES_NOT_ADDREF, so they may still hold the previous input when the next frame arrives.
fn sample_from(bytes: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    unsafe {
        let buf = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        buf.Unlock()?;
        buf.SetCurrentLength(bytes.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(time)?;
        s.SetSampleDuration(duration)?;
        Ok(s)
    }
}

fn sample_bytes(s: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let v = std::slice::from_raw_parts(p, len as usize).to_vec();
        buf.Unlock()?;
        Ok(v)
    }
}

/// Runs ProcessOutput once; supplies the output sample (buffer from `cache`) when the MFT does not provide its own.
/// The returned sample is read before the next call, so the cached buffer is free again by then.
fn process_output(mft: &IMFTransform, cache: &mut BufferCache) -> Result<IMFSample> {
    unsafe {
        let info = mft.GetOutputStreamInfo(0)?;
        let provides = (info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32)
            != 0;
        let own = if provides {
            None
        } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&cache.get(info.cbSize.max(1 << 20))?)?;
            Some(s)
        };
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(own),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let r = mft.ProcessOutput(0, &mut out, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
        drop(std::mem::ManuallyDrop::take(&mut out[0].pEvents));
        r?;
        sample.ok_or_else(fail)
    }
}

/// H.264 encoder (Media Foundation transform), hardware when available.
pub struct H264Encoder {
    /// Encoded width.
    pub width: u32,
    /// Encoded height.
    pub height: u32,
    /// Name of the transform, for logs. Unless `OPENDESK_ENCODER_TUNING=0`, followed by the tuning applied
    /// (" (tuning: ...)"), which the viewer's overlay drops with everything after the first " (".
    pub name: String,
    /// True for a hardware encoder.
    pub hardware: bool,
    mft: IMFTransform,
    /// Hardware encoders come from an activation object that must be shut down to free the driver's surfaces
    /// and threads; dropping the transform alone keeps them alive.
    activate: Option<IMFActivate>,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    /// NeedInput events not yet answered (async MFTs only).
    credits: u32,
    fps: u32,
    frame_index: i64,
    bitrate: u32,
    /// The VBV buffer was set at creation, so it is resized with the bitrate.
    vbv: bool,
    vbv_frames: u32,
    sequence_header: Vec<u8>,
    nv12: Vec<u8>,
    out_buf: BufferCache,
    /// Access units taken from an async MFT and not returned yet, oldest first.
    ready: VecDeque<Vec<u8>>,
    /// `encode` returns earlier frames' output instead of waiting for its own (see [`Self::set_pipelined`]).
    pipelined: bool,
    /// Zero-copy input (see [`Self::new_gpu`]): the converter and the device manager the encoder uses.
    gpu: Option<(super::gpu::GpuConverter, IMFDXGIDeviceManager)>,
}

unsafe impl Send for H264Encoder {}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(act) = self.activate.take() {
                let _ = act.ShutdownObject();
            }
        }
    }
}

impl H264Encoder {
    /// Hardware MFT first (unless `allow_hw` is false), then the Microsoft software encoder.
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32, allow_hw: bool) -> Result<Self> {
        Self::new_tuned(width, height, fps, bitrate, allow_hw, EncoderTuning::default())
    }

    /// Same as [`Self::new`] with explicit quality-vs-speed and VBV tuning.
    pub fn new_tuned(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        allow_hw: bool,
        tuning: EncoderTuning,
    ) -> Result<Self> {
        ensure_mf()?;
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(fail());
        }
        if allow_hw && let Ok(list) = Self::hardware_mfts() {
            // Activated one at a time: each activation allocates driver resources, freed only by ShutdownObject.
            for (act, name) in list {
                let Ok(mft) = (unsafe { act.ActivateObject::<IMFTransform>() }) else { continue };
                match Self::configure(mft, Some(act.clone()), name, true, width, height, fps, bitrate, tuning, None) {
                    Ok(e) => return Ok(e),
                    Err(_) => unsafe {
                        let _ = act.ShutdownObject();
                    },
                }
            }
        }
        let mft: IMFTransform = unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::configure(
            mft,
            None,
            "Microsoft H.264 (software)".into(),
            false,
            width,
            height,
            fps,
            bitrate,
            tuning,
            None,
        )
    }

    /// Hardware encoder that reads D3D11 textures of `device` (the capture device): frames go in with
    /// [`Self::encode_texture`], scaled from `src_w` x `src_h` and converted to NV12 on the GPU. Fails when no
    /// hardware encoder of that adapter accepts the device; the caller then uses [`Self::new`].
    pub fn new_gpu(
        device: &ID3D11Device,
        src_w: u32,
        src_h: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        Self::new_gpu_tuned(device, src_w, src_h, width, height, fps, bitrate, EncoderTuning::default())
    }

    /// Same as [`Self::new_gpu`] with explicit quality-vs-speed and VBV tuning.
    #[allow(clippy::too_many_arguments)]
    pub fn new_gpu_tuned(
        device: &ID3D11Device,
        src_w: u32,
        src_h: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        tuning: EncoderTuning,
    ) -> Result<Self> {
        ensure_mf()?;
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(fail());
        }
        // The encoder works on the device from its own threads.
        unsafe {
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let converter = super::gpu::GpuConverter::new(device, src_w, src_h, width, height, fps)?;
        let manager = unsafe {
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(fail)?;
            manager.ResetDevice(device, token)?;
            manager
        };
        for (act, name) in Self::hardware_mfts()? {
            let Ok(mft) = (unsafe { act.ActivateObject::<IMFTransform>() }) else { continue };
            let aware = unsafe { mft.GetAttributes().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE)) }.unwrap_or(0) != 0;
            let made = if aware {
                Self::configure(mft, Some(act.clone()), name, true, width, height, fps, bitrate, tuning, Some(&manager))
            } else {
                Err(fail())
            };
            match made {
                Ok(mut e) => {
                    e.name = format!("{} [zero-copy]", e.name);
                    e.gpu = Some((converter, manager));
                    return Ok(e);
                }
                Err(_) => unsafe {
                    let _ = act.ShutdownObject();
                },
            }
        }
        Err(fail())
    }

    /// True for an encoder made by [`Self::new_gpu`].
    pub fn is_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    /// Hardware H.264 encoders, best first, not activated yet.
    fn hardware_mfts() -> Result<Vec<(IMFActivate, String)>> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut arr,
                &mut n,
            )?;
            let mut out = Vec::new();
            for i in 0..n as usize {
                if let Some(act) = std::ptr::read(arr.add(i)) {
                    let mut name = String::from("hardware H.264");
                    let mut p = windows::core::PWSTR::null();
                    let mut len = 0;
                    if act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_ok() {
                        name = p.to_string().unwrap_or(name);
                        CoTaskMemFree(Some(p.0 as *const _));
                    }
                    out.push((act, name));
                }
            }
            CoTaskMemFree(Some(arr as *const _));
            Ok(out)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn configure(
        mft: IMFTransform,
        activate: Option<IMFActivate>,
        name: String,
        hardware: bool,
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        tuning: EncoderTuning,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self> {
        unsafe {
            let mut events = None;
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    events = Some(mft.cast::<IMFMediaEventGenerator>()?);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Some(m) = manager {
                // Before the media types: the encoder then allocates on (and reads textures of) this device.
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)?;
            }
            let codec = mft.cast::<ICodecAPI>().ok();
            if let Some(c) = &codec {
                // Settings an encoder does not support are skipped; low latency + CBR matter most.
                let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &var_bool(true));
                let _ = c
                    .SetValue(&CODECAPI_AVEncCommonRateControlMode, &var_u32(eAVEncCommonRateControlMode_CBR.0 as u32));
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bitrate));
                let _ = c.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &var_u32(0));
                // Long GOP: key frames only on demand (start, viewer request), P-frames otherwise.
                let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &var_u32(fps * 60));
            }
            let mut vbv = false;
            let mut name = name;
            if let Some(c) = &codec
                && tuning_enabled()
            {
                let (summary, applied) = apply_tuning(c, bitrate, fps, tuning);
                vbv = applied;
                name = format!("{name} ({summary})");
            }
            let out_t = video_type(&MFVideoFormat_H264, w, h, fps)?;
            out_t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out_t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            mft.SetOutputType(0, &out_t, 0)?;
            let in_t = video_type(&MFVideoFormat_NV12, w, h, fps)?;
            mft.SetInputType(0, &in_t, 0)?;
            let mut sequence_header = Vec::new();
            if let Ok(cur) = mft.GetOutputCurrentType(0)
                && let Ok(n) = cur.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
            {
                sequence_header.resize(n as usize, 0);
                if cur.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sequence_header, None).is_err() {
                    sequence_header.clear();
                }
            }
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                width: w,
                height: h,
                name,
                hardware,
                mft,
                activate,
                events,
                codec,
                credits: 0,
                fps,
                frame_index: 0,
                bitrate,
                vbv,
                vbv_frames: tuning.vbv_frames,
                sequence_header,
                nv12: Vec::new(),
                out_buf: BufferCache::default(),
                ready: VecDeque::new(),
                pipelined: false,
                gpu: None,
            })
        }
    }

    /// Current target bitrate in bits per second.
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Changes the CBR target on the fly (adaptive quality); ignored by encoders that cannot.
    pub fn set_bitrate(&mut self, bps: u32) {
        if let Some(c) = &self.codec
            && unsafe { c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps)) }.is_ok()
        {
            self.bitrate = bps;
            if self.vbv {
                // Encoders that cannot resize it mid-stream keep the old buffer, which is still a bound.
                let _ = unsafe {
                    c.SetValue(&CODECAPI_AVEncCommonBufferSize, &var_u32(vbv_bits(bps, self.fps, self.vbv_frames)))
                };
            }
        }
    }

    /// Next encoded frame is an IDR.
    pub fn force_keyframe(&mut self) {
        if let Some(c) = &self.codec {
            unsafe {
                let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1));
            }
        }
    }

    /// Drops output still queued inside an async MFT (stale frames after leaving H.264 mode).
    pub fn discard_pending(&mut self) {
        let _ = self.pump(Duration::ZERO, false);
        self.ready.clear();
    }

    /// Pipelined mode (async hardware MFTs): `encode` hands frame N to the encoder and returns whatever earlier
    /// frame is finished, instead of waiting ~8 ms for frame N itself. One frame more latency, but a frame costs
    /// only the colour conversion on the capture thread, which is what makes rates above 60 FPS reachable.
    pub fn set_pipelined(&mut self, on: bool) {
        self.pipelined = on;
    }

    /// The next finished access unit without feeding a frame (pipelined mode: the last frame of a motion burst).
    pub fn take_ready(&mut self) -> Result<Option<(Vec<u8>, bool)>> {
        if self.events.is_some() {
            ensure_mf()?;
            self.pump(Duration::ZERO, false)?;
        }
        Ok(self.ready.pop_front().map(|au| self.finish_au(au)))
    }

    /// IDR detection, plus SPS/PPS in band for encoders that only put them in the media type.
    fn finish_au(&self, mut au: Vec<u8>) -> (Vec<u8>, bool) {
        let types = nal_types(&au);
        let idr = types.contains(&5);
        if idr && !types.contains(&7) && !self.sequence_header.is_empty() {
            let mut with = self.sequence_header.clone();
            with.extend_from_slice(&au);
            au = with;
        }
        (au, idr)
    }

    /// Encodes one frame. Returns (Annex-B access unit, is_idr) when the encoder produced output.
    pub fn encode(&mut self, bgra: &[u32], stride: usize) -> Result<Option<(Vec<u8>, bool)>> {
        // The encoder may have been created on another thread; this one needs COM too.
        ensure_mf()?;
        let mut nv12 = std::mem::take(&mut self.nv12);
        bgra_to_nv12(bgra, stride, self.width as usize, self.height as usize, &mut nv12);
        let dur = 10_000_000 / self.fps as i64;
        let sample = sample_from(&nv12, self.frame_index * dur, dur);
        self.nv12 = nv12;
        self.feed(sample?)
    }

    /// Encodes one captured desktop texture (encoders made by [`Self::new_gpu`] only): scaled and converted on
    /// the GPU, read by the encoder from video memory. Returns what [`Self::encode`] returns.
    pub fn encode_texture(&mut self, bgra: &ID3D11Texture2D) -> Result<Option<(Vec<u8>, bool)>> {
        ensure_mf()?;
        let (conv, _) = self.gpu.as_mut().ok_or_else(fail)?;
        let nv12 = conv.convert(bgra)?;
        let dur = 10_000_000 / self.fps as i64;
        let sample = unsafe {
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                buf.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(self.frame_index * dur)?;
            s.SetSampleDuration(dur)?;
            s
        };
        self.feed(sample)
    }

    /// Hands one input sample to the encoder and collects output (see [`Self::encode`]).
    fn feed(&mut self, sample: IMFSample) -> Result<Option<(Vec<u8>, bool)>> {
        self.frame_index += 1;

        let au = if self.events.is_some() {
            // Async (hardware) MFT: input only when it asked for it; wait briefly for the matching output, unless
            // pipelined (the output then goes out with a later call).
            self.pump(Duration::ZERO, false)?;
            if self.credits == 0 {
                self.pump(Duration::from_millis(20), false)?;
            }
            if self.credits > 0 {
                self.credits -= 1;
                unsafe { self.mft.ProcessInput(0, &sample, 0)? };
                if self.ready.is_empty() && !self.pipelined {
                    self.pump(Duration::from_millis(40), true)?;
                }
            }
            self.ready.pop_front()
        } else {
            unsafe { self.mft.ProcessInput(0, &sample, 0)? };
            let mut au: Option<Vec<u8>> = None;
            loop {
                match process_output(&self.mft, &mut self.out_buf) {
                    Ok(s) => au.get_or_insert_with(Vec::new).extend(sample_bytes(&s)?),
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e),
                }
            }
            au
        };
        Ok(au.map(|au| self.finish_au(au)))
    }

    /// Handles async MFT events, queueing outputs in `ready`, until an output arrives (when `until_output`), a
    /// NeedInput arrives (when waiting for one), or `wait` elapses.
    fn pump(&mut self, wait: Duration, until_output: bool) -> Result<()> {
        let Some(events) = self.events.clone() else { return Ok(()) };
        let deadline = Instant::now() + wait;
        loop {
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let t = unsafe { ev.GetType()? };
                    if t == METransformNeedInput.0 as u32 {
                        self.credits += 1;
                        if !until_output && wait > Duration::ZERO {
                            return Ok(());
                        }
                    } else if t == METransformHaveOutput.0 as u32 {
                        match process_output(&self.mft, &mut self.out_buf) {
                            Ok(s) => {
                                self.ready.push_back(sample_bytes(&s)?);
                                if until_output {
                                    return Ok(());
                                }
                            }
                            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                                let t = self.mft.GetOutputAvailableType(0, 0)?;
                                self.mft.SetOutputType(0, &t, 0)?;
                            },
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= deadline {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// A GPU decode failed once in this process: later decoders go straight to software (a broken driver would
/// otherwise fail every key frame).
static HW_DECODE_BROKEN: AtomicBool = AtomicBool::new(false);

/// `OPENDESK_HW_DECODE=0` keeps the software decoder.
fn hw_decode_enabled() -> bool {
    !HW_DECODE_BROKEN.load(Ordering::Relaxed) && std::env::var("OPENDESK_HW_DECODE").map_or(true, |v| v != "0")
}

/// GPU decoding state: the device the decoder MFT renders with, and our staging copy of its output.
struct Gpu {
    /// Kept alive for the decoder (it holds the device through it).
    _manager: IMFDXGIDeviceManager,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// CPU-readable NV12 copy of one decoded picture; recreated when the size changes.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

/// A D3D11 video device wrapped in an MF device manager, for DXVA decoding.
fn d3d_manager() -> Result<Gpu> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
                D3D_FEATURE_LEVEL_9_3,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let (device, context) = (device.ok_or_else(fail)?, context.ok_or_else(fail)?);
        // The decoder MFT uses the device from its own threads.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(fail)?;
        manager.ResetDevice(&device, token)?;
        Ok(Gpu { _manager: manager, device, context, staging: None })
    }
}

/// H.264 decoder (Media Foundation transform) producing RGBA.
pub struct H264Decoder {
    mft: IMFTransform,
    /// Device of a GPU (DXVA) decoder; None for the software decoder.
    gpu: Option<Gpu>,
    out_w: u32,
    out_h: u32,
    pitch: usize,
    rgba: Vec<u8>,
    frame_index: i64,
    out_buf: BufferCache,
}

unsafe impl Send for H264Decoder {}

impl H264Decoder {
    /// Creates a decoder for `width` x `height` streams: on the GPU when possible, else in software.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if hw_decode_enabled() {
            match Self::create(width, height, true) {
                Ok(d) => return Ok(d),
                Err(_) => HW_DECODE_BROKEN.store(true, Ordering::Relaxed),
            }
        }
        Self::create(width, height, false)
    }

    /// True when this decoder runs on the GPU (DXVA).
    pub fn is_hardware(&self) -> bool {
        self.gpu.is_some()
    }

    fn create(width: u32, height: u32, gpu: bool) -> Result<Self> {
        ensure_mf()?;
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attrs = mft.GetAttributes().ok();
            if let Some(attrs) = &attrs {
                // No frame reordering delay: output as soon as a frame is decoded.
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let manager = if gpu {
                let aware = attrs.as_ref().and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok()) == Some(1);
                if !aware {
                    return Err(fail());
                }
                let gpu = d3d_manager()?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu._manager.as_raw() as usize)?;
                Some(gpu)
            } else {
                None
            };
            let in_t = video_type(&MFVideoFormat_H264, width, height, 60)?;
            mft.SetInputType(0, &in_t, 0)?;
            let mut d = Self {
                mft,
                gpu: manager,
                out_w: width,
                out_h: height,
                pitch: width as usize,
                rgba: Vec::new(),
                frame_index: 0,
                out_buf: BufferCache::default(),
            };
            d.pick_output()?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    fn pick_output(&mut self) -> Result<()> {
        unsafe {
            let mut i = 0;
            loop {
                let t = self.mft.GetOutputAvailableType(0, i)?;
                i += 1;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &t, 0)?;
                    let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    self.out_w = (size >> 32) as u32;
                    self.out_h = size as u32;
                    self.pitch = t
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .map(|s| s as i32 as usize)
                        .unwrap_or(self.out_w as usize)
                        .max(self.out_w as usize);
                    return Ok(());
                }
            }
        }
    }

    /// Decodes one access unit; returns RGBA cropped to `width` x `height` when a picture came out.
    pub fn decode(&mut self, au: &[u8], width: u32, height: u32) -> Result<Option<&[u8]>> {
        let mut out = std::mem::take(&mut self.rgba);
        let got = self.decode_into(au, width, height, &mut out);
        self.rgba = out;
        Ok(if got? { Some(&self.rgba) } else { None })
    }

    /// Like `decode` but converts straight into `out` (e.g. the viewer framebuffer), saving a frame copy.
    pub fn decode_into(&mut self, au: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> Result<bool> {
        let sample = sample_from(au, self.frame_index * 166_666, 166_666)?;
        self.frame_index += 1;
        unsafe { self.mft.ProcessInput(0, &sample, 0)? };
        let mut got = false;
        loop {
            match process_output(&self.mft, &mut self.out_buf) {
                Ok(s) => {
                    self.convert(&s, width.min(self.out_w), height.min(self.out_h), out)?;
                    got = true;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.pick_output()?,
                Err(e) => {
                    if self.gpu.is_some() {
                        HW_DECODE_BROKEN.store(true, Ordering::Relaxed);
                    }
                    return Err(e);
                }
            }
        }
        Ok(got)
    }

    /// GPU output: copies the decoded surface to our staging texture and converts from there. Reading the
    /// decoder's surface through `Lock2D` is several times slower (uncached GPU memory).
    fn convert_gpu(&mut self, s: &IMFSample, w: u32, h: u32, out: &mut Vec<u8>) -> Result<bool> {
        let Some(gpu) = self.gpu.as_mut() else { return Ok(false) };
        unsafe {
            let Ok(dxgi) = s.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>() else { return Ok(false) };
            let mut tex: Option<ID3D11Texture2D> = None;
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut *mut core::ffi::c_void)?;
            let tex = tex.ok_or_else(fail)?;
            let index = dxgi.GetSubresourceIndex()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if gpu.staging.as_ref().is_none_or(|(_, sw, sh)| (*sw, *sh) != (desc.Width, desc.Height)) {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: desc.SampleDesc,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                gpu.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                gpu.staging = Some((staging.ok_or_else(fail)?, desc.Width, desc.Height));
            }
            let (staging, _, tex_h) = gpu.staging.as_ref().unwrap();
            gpu.context.CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, index, None);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let pitch = map.RowPitch as usize;
            let rows = *tex_h as usize;
            let data = std::slice::from_raw_parts(map.pData as *const u8, pitch * rows * 3 / 2);
            let (yp, uv) = data.split_at(pitch * rows);
            nv12_to_rgba(yp, uv, pitch, w as usize, h as usize, out);
            gpu.context.Unmap(staging, 0);
            Ok(true)
        }
    }

    fn convert(&mut self, s: &IMFSample, w: u32, h: u32, out: &mut Vec<u8>) -> Result<()> {
        if self.convert_gpu(s, w, h, out)? {
            return Ok(());
        }
        unsafe {
            let buf = s.ConvertToContiguousBuffer()?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut pitch)?;
                let pitch = pitch.unsigned_abs() as usize;
                let total = pitch * self.out_h as usize * 3 / 2;
                let data = std::slice::from_raw_parts(p, total);
                let (yp, uv) = data.split_at(pitch * self.out_h as usize);
                nv12_to_rgba(yp, uv, pitch, w as usize, h as usize, out);
                b2.Unlock2D()?;
            } else {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(p, len as usize);
                let split = (self.pitch * self.out_h as usize).min(data.len());
                let (yp, uv) = data.split_at(split);
                nv12_to_rgba(yp, uv, self.pitch, w as usize, h as usize, out);
                buf.Unlock()?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::h264::test_pattern as pattern;

    #[test]
    fn software_encode_decode_roundtrip() {
        let (w, h) = (320u32, 192u32);
        let mut enc = match H264Encoder::new(w, h, 30, 2_000_000, false) {
            Ok(e) => e,
            Err(_) => return, // N editions of Windows ship without the Media Foundation codecs.
        };
        let mut dec = H264Decoder::new(w, h).unwrap();
        let mut shown = 0;
        for t in 0..10 {
            let frame = pattern(w as usize, h as usize, t);
            if let Some((au, idr)) = enc.encode(&frame, w as usize).unwrap() {
                if t == 0 {
                    assert!(idr, "stream starts with an IDR");
                }
                if let Some(rgba) = dec.decode(&au, w, h).unwrap() {
                    assert_eq!(rgba.len(), (w * h * 4) as usize);
                    shown += 1;
                }
            }
        }
        assert!(shown >= 8, "low-latency decode should not buffer ({shown} of 10 shown)");
    }

    /// GPU and software decoders give the same picture (within rounding) for the same stream.
    #[test]
    fn gpu_decoder_matches_software() {
        let (w, h) = (320u32, 192u32);
        let Ok(mut enc) = H264Encoder::new(w, h, 30, 2_000_000, false) else { return };
        let Ok(mut gpu) = H264Decoder::create(w, h, true) else {
            eprintln!("no DXVA decoder here; skipped");
            return;
        };
        let mut sw = H264Decoder::create(w, h, false).unwrap();
        assert!(gpu.is_hardware() && !sw.is_hardware());
        let mut compared = 0;
        for t in 0..10 {
            let frame = pattern(w as usize, h as usize, t);
            let Some((au, _)) = enc.encode(&frame, w as usize).unwrap() else { continue };
            let a = gpu.decode(&au, w, h).unwrap().map(<[u8]>::to_vec);
            let b = sw.decode(&au, w, h).unwrap().map(<[u8]>::to_vec);
            if let (Some(a), Some(b)) = (a, b) {
                let worst = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
                assert!(worst <= 2, "frame {t}: GPU and software differ by {worst}");
                compared += 1;
            }
        }
        assert!(compared >= 8, "GPU decoder buffered frames ({compared} of 10 compared)");
    }

    /// Zero-copy host path on this machine's GPU: the captured desktop texture is encoded without a readback,
    /// decodes to the same picture as the captured pixels, and costs far less CPU than readback + CPU NV12:
    /// `cargo test --release zero_copy -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn zero_copy_encode_matches_the_captured_desktop() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(h: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        }
        let cpu = || {
            let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
            Duration::from_nanos((k + u) * 100)
        };
        let mon = crate::capture::enumerate_monitors()[0];
        for max_w in [0, 1280] {
            let mut cap = crate::capture::dxgi::DxgiCapturer::new_for_monitor(mon, max_w).unwrap();
            let t = Instant::now();
            while !cap.has_image() && t.elapsed() < Duration::from_secs(2) {
                cap.grab(100).unwrap();
            }
            let device = cap.enable_gpu_frames().unwrap();
            let (sw, sh, w, h) =
                (cap.screen_width as u32, cap.screen_height as u32, cap.width as u32, cap.height as u32);
            let (w, h) = (w & !1, h & !1);
            let mut enc = H264Encoder::new_gpu(&device, sw, sh, w, h, 60, 12_000_000).unwrap();
            let tex = cap.gpu_texture().unwrap().clone();
            // The same GPU image read back (BGRX, scaled on the CPU) is the reference for both paths.
            // No cursor in the reference: the GPU image never has one painted in.
            cap.set_cpu_frames(false);
            cap.read_back_all_for_bench();
            cap.set_cpu_frames(true);
            let reference = cap.pixels().to_vec();
            let stride = cap.width as usize;
            let psnr = |out: &[u8]| {
                let (mut se, mut n) = (0f64, 0f64);
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let p = reference[y * stride + x];
                        let o = &out[(y * w as usize + x) * 4..][..3];
                        for (c, shift) in o.iter().zip([16, 8, 0]) {
                            let d = *c as f64 - ((p >> shift) & 0xFF) as f64;
                            se += d * d;
                            n += 1.0;
                        }
                    }
                }
                10.0 * (255.0f64 * 255.0 / (se / n).max(1e-9)).log10()
            };
            let decode_last = |aus: Vec<Vec<u8>>| {
                let mut dec = H264Decoder::create(w, h, false).unwrap();
                let mut out = Vec::new();
                let decoded = aus.iter().filter(|au| dec.decode_into(au, w, h, &mut out).unwrap()).count();
                assert!(decoded > 0, "no picture came out");
                psnr(&out)
            };
            if (w, h) != (sw, sh) {
                // Scaler check without the codec: the GPU area average against the CPU's, same source pixels.
                let mut scaler = super::super::gpu::AreaScaler::new(&device, sw, sh, w, h).unwrap();
                let scaled = read_bgra(&device, &scaler.run(&tex).unwrap(), w, h);
                let (mut sum, mut worst) = (0u64, 0u8);
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let p = reference[y * stride + x];
                        let g = &scaled[(y * w as usize + x) * 4..][..3];
                        for (c, shift) in g.iter().zip([16, 8, 0]) {
                            let d = c.abs_diff(((p >> shift) & 0xFF) as u8);
                            sum += u64::from(d);
                            worst = worst.max(d);
                        }
                    }
                }
                let mean = sum as f64 / (w as f64 * h as f64 * 3.0);
                println!("GPU area scale vs CPU: mean |d| {mean:.3}, max {worst}");
                assert!(mean < 0.25 && worst <= 2, "GPU scaler differs: mean {mean:.3}, max {worst}");
            }
            if (w, h) == (sw, sh) {
                // Colour check without the codec: GPU NV12 against the CPU conversion of the same pixels, on a
                // test card with saturated colours (greys alone would hide a wrong matrix).
                let card: Vec<u32> = (0..(w * h) as usize)
                    .map(|i| {
                        let (x, y) = (i % w as usize, i / w as usize);
                        [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0x00FF_FF00, 0x0000_FFFF, 0x00FF_00FF, 0x00FF_FFFF, 0]
                            [(x / 64 + y / 64) % 8]
                            | ((x * 255 / w as usize) as u32 & 0x7F)
                    })
                    .collect();
                let card_tex = upload_bgra(&device, &card, w, h);
                let (conv, _) = enc.gpu.as_mut().unwrap();
                let gpu_nv12 = read_nv12(&device, &conv.convert(&card_tex).unwrap(), w, h);
                let mut cpu_nv12 = Vec::new();
                bgra_to_nv12(&card, w as usize, w as usize, h as usize, &mut cpu_nv12);
                let (ys, uvs) = (w as usize * h as usize, w as usize * h as usize / 2);
                let mean = |a: &[u8], b: &[u8]| {
                    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as f64).sum::<f64>() / a.len() as f64
                };
                let (dy, duv) =
                    (mean(&gpu_nv12[..ys], &cpu_nv12[..ys]), mean(&gpu_nv12[ys..ys + uvs], &cpu_nv12[ys..]));
                println!("NV12 GPU vs CPU on a colour card: mean |dY| {dy:.2}, mean |dUV| {duv:.2}");
                assert!(dy < 1.5 && duv < 3.0, "GPU colour conversion differs: dY {dy:.2}, dUV {duv:.2}");
            }
            let gpu_aus = (0..30).filter_map(|_| enc.encode_texture(&tex).unwrap().map(|(au, _)| au)).collect();
            let psnr_gpu = decode_last(gpu_aus);
            let mut old = H264Encoder::new(w, h, 60, 12_000_000, true).unwrap();
            let cpu_aus = (0..30).filter_map(|_| old.encode(&reference, stride).unwrap().map(|(au, _)| au)).collect();
            let psnr_cpu = decode_last(cpu_aus);

            let (c0, t0) = (cpu(), Instant::now());
            for _ in 0..120 {
                enc.encode_texture(&tex).unwrap();
            }
            let gpu_ms = (cpu() - c0).as_secs_f64() * 1000.0 / 120.0;
            let gpu_wall = t0.elapsed().as_secs_f64() * 1000.0 / 120.0;
            // The path it replaces: full readback + CPU scaling + CPU NV12 + memory upload.
            let (c0, t0) = (cpu(), Instant::now());
            for _ in 0..120 {
                cap.set_cpu_frames(false);
                cap.set_cpu_frames(true);
                cap.read_back_all_for_bench();
                old.encode(cap.pixels(), stride).unwrap();
            }
            let cpu_ms = (cpu() - c0).as_secs_f64() * 1000.0 / 120.0;
            let cpu_wall = t0.elapsed().as_secs_f64() * 1000.0 / 120.0;
            println!(
                "{sw}x{sh} -> {w}x{h} {}: PSNR {psnr_gpu:.1} dB (CPU path {psnr_cpu:.1}); zero-copy CPU {gpu_ms:.2} ms (wall {gpu_wall:.2}) \
                 vs readback path CPU {cpu_ms:.2} ms (wall {cpu_wall:.2}) per frame",
                enc.name
            );
            // The same picture within encoder noise, native or scaled (the checks above compare the colour
            // conversion and the scaler exactly).
            assert!(psnr_gpu > psnr_cpu - 3.0, "GPU path {psnr_gpu:.1} dB vs CPU path {psnr_cpu:.1} dB");
        }
    }

    fn upload_bgra(device: &ID3D11Device, px: &[u32], w: u32, h: u32) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 };
        let mut t = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut t)).unwrap() };
        t.unwrap()
    }

    /// Tightly packed NV12 bytes of a GPU texture.
    /// A BGRA or RGBA texture read back as R, G, B, A bytes, `w` x `h`.
    fn read_bgra(device: &ID3D11Device, tex: &ID3D11Texture2D, w: u32, h: u32) -> Vec<u8> {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut st = None;
            device.CreateTexture2D(&desc, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            let ctx = device.GetImmediateContext().unwrap();
            ctx.CopyResource(&st, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let pitch = m.RowPitch as usize;
            let src = std::slice::from_raw_parts(m.pData as *const u8, pitch * h as usize);
            let mut out: Vec<u8> =
                src.chunks(pitch).take(h as usize).flat_map(|row| &row[..w as usize * 4]).copied().collect();
            ctx.Unmap(&st, 0);
            if bgra {
                out.chunks_mut(4).for_each(|p| p.swap(0, 2));
            }
            out
        }
    }

    fn read_nv12(device: &ID3D11Device, tex: &ID3D11Texture2D, w: u32, h: u32) -> Vec<u8> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut st = None;
            device.CreateTexture2D(&desc, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            let ctx = device.GetImmediateContext().unwrap();
            ctx.CopyResource(&st, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let pitch = m.RowPitch as usize;
            let src = std::slice::from_raw_parts(m.pData as *const u8, pitch * h as usize * 3 / 2);
            let out = src.chunks(pitch).take(h as usize * 3 / 2).flat_map(|row| &row[..w as usize]).copied().collect();
            ctx.Unmap(&st, 0);
            out
        }
    }

    /// Process CPU (decoder worker threads included) and wall time per 1080p frame, GPU vs software decode:
    /// `cargo test --release decode_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn decode_cost_gpu_vs_software() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(h: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        }
        let cpu = || {
            let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
            Duration::from_nanos((k + u) * 100)
        };
        let (w, h) = (1920u32, 1080u32);
        let mut enc = H264Encoder::new(w, h, 60, 8_000_000, true).unwrap();
        let mut aus = Vec::new();
        for t in 0..120 {
            if let Some((au, _)) = enc.encode(&pattern(w as usize, h as usize, t), w as usize).unwrap() {
                aus.push(au);
            }
        }
        for gpu in [false, true] {
            let Ok(mut dec) = H264Decoder::create(w, h, gpu) else { continue };
            let mut out = Vec::new();
            let (c0, t0) = (cpu(), Instant::now());
            let mut n = 0;
            for au in &aus {
                n += dec.decode_into(au, w, h, &mut out).unwrap() as u32;
            }
            let (c, t) = (cpu() - c0, t0.elapsed());
            println!(
                "{}: {n} frames, CPU {:.2} ms/frame, wall {:.2} ms/frame",
                if gpu { "GPU (DXVA)" } else { "software" },
                c.as_secs_f64() * 1000.0 / n as f64,
                t.as_secs_f64() * 1000.0 / n as f64
            );
        }
    }

    /// Host side, 1080p hardware encode: process CPU and wall per frame, and the colour conversion alone:
    /// `cargo test --release encode_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn encode_cost_hardware() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(h: isize, c: *mut u64, e: *mut u64, k: *mut u64, u: *mut u64) -> i32;
        }
        let cpu = || {
            let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
            Duration::from_nanos((k + u) * 100)
        };
        let (w, h) = (1920usize, 1080usize);
        let frames: Vec<Vec<u32>> = (0..8).map(|t| pattern(w, h, t)).collect();
        let mut nv12 = Vec::new();
        let (c0, t0) = (cpu(), Instant::now());
        for i in 0..120 {
            bgra_to_nv12(&frames[i % 8], w, w, h, &mut nv12);
        }
        println!(
            "bgra_to_nv12: CPU {:.2} ms, wall {:.2} ms per frame",
            (cpu() - c0).as_secs_f64() * 1000.0 / 120.0,
            t0.elapsed().as_secs_f64() * 1000.0 / 120.0
        );
        for pipelined in [false, true] {
            let mut enc = H264Encoder::new(w as u32, h as u32, 60, 8_000_000, true).unwrap();
            enc.set_pipelined(pipelined);
            let _ = enc.encode(&frames[0], w);
            let (c0, t0) = (cpu(), Instant::now());
            let mut n = 0;
            for i in 0..120 {
                n += enc.encode(&frames[i % 8], w).unwrap().is_some() as u32;
            }
            println!(
                "{} (pipelined={pipelined}): {n} AUs, CPU {:.2} ms, wall {:.2} ms per frame",
                enc.name,
                (cpu() - c0).as_secs_f64() * 1000.0 / 120.0,
                t0.elapsed().as_secs_f64() * 1000.0 / 120.0
            );
        }
    }

    #[test]
    fn vbv_is_two_frames_of_the_target_bitrate() {
        assert_eq!(vbv_bits(6_000_000, 60, 2), 200_000);
        assert_eq!(vbv_bits(6_000_000, 60, 6), 600_000);
        assert_eq!(vbv_bits(10_000_000, 0, 2), 20_000_000, "fps 0 must not divide by zero");
        assert_eq!(vbv_bits(u32::MAX, 1, 2), u32::MAX, "saturates instead of wrapping");
    }

    #[test]
    fn software_encoder_reports_its_tuning_and_still_encodes() {
        let Ok(mut enc) = H264Encoder::new(320, 192, 30, 2_000_000, false) else { return };
        assert_eq!(enc.name.contains(" (tuning: "), tuning_enabled(), "{}", enc.name);
        enc.set_bitrate(1_000_000);
        assert_eq!(enc.bitrate(), 1_000_000);
        let frame = pattern(320, 192, 0);
        assert!(enc.encode(&frame, 320).unwrap().is_some_and(|(_, idr)| idr));
    }

    /// Private bytes of this process (PROCESS_MEMORY_COUNTERS.PagefileUsage).
    fn private_bytes() -> usize {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set: usize,
            working_set: usize,
            quota_peak_paged: usize,
            quota_paged: usize,
            quota_peak_non_paged: usize,
            quota_non_paged: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
        let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.pagefile_usage
    }

    /// A rebuilt pipeline (every viewer resize) must not keep the old hardware encoder's memory.
    /// Needs a GPU encoder: `cargo test --release encoder_rebuild -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn encoder_rebuild_releases_hardware_memory() {
        let (w, h) = (1920u32, 1080u32);
        let frame = pattern(w as usize, h as usize, 0);
        let build = || {
            let mut enc = H264Encoder::new(w, h, 60, 8_000_000, true).unwrap();
            for _ in 0..3 {
                let _ = enc.encode(&frame, w as usize);
            }
            enc.name.clone()
        };
        let name = build();
        let before = private_bytes();
        for _ in 0..20 {
            build();
        }
        let grown = private_bytes().saturating_sub(before) / (1024 * 1024);
        println!("{name}: +{grown} MB private after 20 rebuilds");
        assert!(grown < 60, "{name} leaked {grown} MB over 20 rebuilds");
    }

    /// Pipelined mode loses nothing: every frame's access unit comes out once, in order, and decodes, the last
    /// ones through `take_ready`. Calls are paced like the capture loop at 144 FPS; prints the time the capture
    /// thread spends in `encode` against the waiting mode.
    /// Needs a GPU encoder: `cargo test --release pipelined -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pipelined_hardware_encode_keeps_every_frame() {
        let (w, h) = (1728u32, 1080u32);
        let frames: Vec<Vec<u32>> = (0..8).map(|t| pattern(w as usize, h as usize, t * 7)).collect();
        let n = 240;
        let mut per_call = [0.0; 2];
        for (mode, pipelined) in [false, true].into_iter().enumerate() {
            let mut enc = H264Encoder::new(w, h, 144, 6_000_000, true).unwrap();
            if !enc.hardware {
                println!("no hardware encoder ({}): nothing to pipeline", enc.name);
                return;
            }
            enc.set_pipelined(pipelined);
            let mut out = Vec::new();
            let tick = Duration::from_micros(1_000_000 / 144);
            let mut busy = Duration::ZERO;
            for i in 0..n {
                let t0 = Instant::now();
                out.extend(enc.encode(&frames[i % 8], w as usize).unwrap());
                let spent = t0.elapsed();
                busy += spent;
                if let Some(rest) = tick.checked_sub(spent) {
                    std::thread::sleep(rest);
                }
            }
            per_call[mode] = busy.as_secs_f64() * 1000.0 / n as f64;
            // The screen goes still: the frames still inside the encoder come out without new input.
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                match enc.take_ready().unwrap() {
                    Some(au) => out.push(au),
                    None => std::thread::sleep(Duration::from_millis(2)),
                }
            }
            assert!(out.first().is_some_and(|(_, idr)| *idr), "stream starts with an IDR");
            let mut dec = H264Decoder::new(w, h).unwrap();
            let aus = out.len();
            let decoded = out.iter().filter(|(au, _)| dec.decode(au, w, h).unwrap().is_some()).count();
            println!(
                "{} pipelined={pipelined}: {:.2} ms per frame, {aus} of {n} out, {decoded} decoded",
                enc.name, per_call[mode]
            );
            assert_eq!(aus, n, "every frame comes out exactly once");
            assert!(decoded >= n - 2, "decodes in order ({decoded} of {n})");
        }
        assert!(per_call[1] < per_call[0], "pipelining makes a frame cheaper ({per_call:?})");
    }
}

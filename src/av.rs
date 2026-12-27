//! Bounded user-initiated media preview. Media Foundation is optional. Open
//! a memory byte stream, never a URL, a file association, or any media path.
mod acceleration;
mod player;
use crate::preview::Display;
use anyhow::{Context, Result, bail, ensure};
pub use player::{Movie, MovieEvent};
use std::{
    ffi::c_void,
    sync::{Arc, OnceLock},
    time::Instant,
};
use windows::{
    Media::{Core::MediaSource, Playback::MediaPlayer},
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
    Win32::{
        Media::MediaFoundation::*,
        System::{
            Com::StructuredStorage::PROPVARIANT,
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
    },
    core::{GUID, HRESULT, HSTRING, Interface, PCSTR, w},
};
/// Hold one reference across the entire viewer lifetime. Short-lived MTA
/// workers may otherwise release COM services while a codec is still unwinding.
pub struct Runtime(windows::Win32::System::Com::CO_MTA_USAGE_COOKIE);
impl Runtime {
    pub fn start() -> Result<Self> {
        Ok(Self(unsafe {
            windows::Win32::System::Com::CoIncrementMTAUsage()?
        }))
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Com::CoDecrementMTAUsage(self.0);
        }
    }
}
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
type Raw = *mut c_void;
type NewApi = unsafe extern "system" fn(*mut Raw) -> HRESULT;
type Boot = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Stop = unsafe extern "system" fn() -> HRESULT;
type NewStream = unsafe extern "system" fn(Raw, *mut Raw) -> HRESULT;
type NewAttr = unsafe extern "system" fn(*mut Raw, u32) -> HRESULT;
type NewReader = unsafe extern "system" fn(Raw, Raw, *mut Raw) -> HRESULT;
struct Api {
    begin: Boot,
    end: Stop,
    byte_stream: NewStream,
    attributes: NewAttr,
    reader: NewReader,
    media_type: NewApi,
}
impl Api {
    fn new() -> Option<Self> {
        // Keep both system DLLs for the full process lifetime. Function pointers
        // have exactly the ABI of the corresponding Windows SDK entry points.
        unsafe {
            let p = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let r =
                LoadLibraryExW(w!("mfreadwrite.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            macro_rules! proc {
                ($lib:expr,$name:literal,$ty:ty) => {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(
                        GetProcAddress($lib, PCSTR(concat!($name, "\0").as_ptr()))?,
                    )
                };
            }
            Some(Self {
                begin: proc!(p, "MFStartup", Boot),
                end: proc!(p, "MFShutdown", Stop),
                byte_stream: proc!(p, "MFCreateMFByteStreamOnStreamEx", NewStream),
                attributes: proc!(p, "MFCreateAttributes", NewAttr),
                reader: proc!(r, "MFCreateSourceReaderFromByteStream", NewReader),
                media_type: proc!(p, "MFCreateMediaType", NewApi),
            })
        }
    }
}
struct Session {
    api: &'static Api,
}
impl Session {
    fn start() -> Result<Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        let api = API
            .get_or_init(Api::new)
            .as_ref()
            .context("系统没有可用的媒体解码组件")?;
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
            if let Err(e) = (api.begin)(MF_VERSION, MFSTARTUP_NOSOCKET).ok() {
                RoUninitialize();
                return Err(e.into());
            }
        }
        Ok(Self { api })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.api.end)();
            RoUninitialize()
        }
    }
}
fn memory(b: &[u8]) -> Result<InMemoryRandomAccessStream> {
    ensure!(
        !b.is_empty() && b.len() <= 32 << 20,
        "媒体预览上限为 32 MiB"
    );
    let input = InMemoryRandomAccessStream::new()?;
    let wr = DataWriter::CreateDataWriter(&input.GetOutputStreamAt(0)?)?;
    wr.WriteBytes(b)?;
    wr.StoreAsync()?.join()?;
    wr.FlushAsync()?.join()?;
    wr.DetachStream()?;
    input.Seek(0)?;
    Ok(input)
}
struct Decoder {
    reader: IMFSourceReader,
    _source: IMFByteStream,
    _memory: InMemoryRandomAccessStream,
    _device: Option<acceleration::VideoDevice>,
    // The session must be released *after* the COM references above.
    session: Session,
}
fn create<T: Interface>(f: impl FnOnce(*mut Raw) -> HRESULT) -> Result<T> {
    let mut ptr = std::ptr::null_mut();
    f(&mut ptr).ok()?;
    ensure!(!ptr.is_null(), "Windows 返回空的多媒体对象");
    Ok(unsafe { T::from_raw(ptr) })
}
impl Decoder {
    fn new(b: &[u8]) -> Result<Self> {
        Self::configured(b, false)
    }
    fn configured(b: &[u8], gpu: bool) -> Result<Self> {
        let session = Session::start()?;
        let input = memory(b)?;
        let api = session.api;
        unsafe {
            let stream: IMFByteStream = create(|out| (api.byte_stream)(input.as_raw(), out))?;
            let opts: IMFAttributes = create(|out| (api.attributes)(out, 5))?;
            let device = if gpu {
                Some(acceleration::VideoDevice::configure(&opts)?)
            } else {
                opts.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
                opts.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0)?;
                None
            };
            let reader: IMFSourceReader =
                create(|out| (api.reader)(stream.as_raw(), opts.as_raw(), out))?;
            Ok(Self {
                reader,
                _source: stream,
                _memory: input,
                _device: device,
                session,
            })
        }
    }
    fn duration(&self) -> Option<u64> {
        let data = unsafe {
            self.reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        }
        .ok()?;
        u64::try_from(&data)
            .ok()
            .filter(|n| *n > 0 && *n <= 7 * 24 * 3600 * 10_000_000)
    }
    fn select(&self, video: bool) -> Result<IMFMediaType> {
        let index = if video { VIDEO } else { AUDIO };
        unsafe {
            let input = self.reader.GetNativeMediaType(index, 0)?;
            if video {
                frame_size(&input)?;
            }
            self.reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            self.reader.SetStreamSelection(index, true)?;
            let dst: IMFMediaType = create(|out| (self.session.api.media_type)(out))?;
            dst.SetGUID(
                &MF_MT_MAJOR_TYPE,
                if video {
                    &MFMediaType_Video
                } else {
                    &MFMediaType_Audio
                },
            )?;
            dst.SetGUID(
                &MF_MT_SUBTYPE,
                if video {
                    &MFVideoFormat_RGB32
                } else {
                    &MFAudioFormat_PCM
                },
            )?;
            self.reader.SetCurrentMediaType(index, None, &dst)?;
            Ok(self.reader.GetCurrentMediaType(index)?)
        }
    }
    fn next(&self, index: u32) -> Result<Option<(i64, IMFSample)>> {
        for _ in 0..16 {
            let mut flags = 0u32;
            let mut time = 0i64;
            let mut sample = None;
            unsafe {
                self.reader.ReadSample(
                    index,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )?
            };
            ensure!(flags & MF_SOURCE_READERF_ERROR.0 as u32 == 0, "解码器中断");
            // GPU video conversion can announce a negotiated output type
            // with its first sample. Check the actual video type on each
            // frame below. Audio still uses a fixed PCM layout.
            ensure!(
                index == VIDEO || flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 == 0,
                "音频输出格式发生变化"
            );
            if let Some(s) = sample {
                return Ok(Some((time, s)));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
        }
        bail!("流中没有形成可用的媒体样本")
    }
    fn seek(&self, ticks: u64) -> Result<()> {
        if ticks > 0 {
            unsafe {
                self.reader
                    .SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(ticks as i64))?
            }
        }
        Ok(())
    }
    fn video_type(&self) -> Result<IMFMediaType> {
        unsafe {
            let ty = self.reader.GetCurrentMediaType(VIDEO)?;
            ensure!(
                ty.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video
                    && ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_RGB32,
                "视频输出不再是 RGB32"
            );
            frame_size(&ty)?;
            Ok(ty)
        }
    }
    /// MP4 decode order can shift the first returned timestamp away from
    /// zero. Expose positions relative to the first displayable frame.
    /// Seek in presentation time, then advance from the nearest key frame.
    fn video_start(&self, ticks: u64) -> Result<(i64, u64, IMFSample)> {
        let (origin, first) = self.next(VIDEO)?.context("没有可读画面")?;
        if ticks == 0 {
            return Ok((origin, 0, first));
        }
        drop(first);
        self.seek(ticks)?;
        let start = Instant::now();
        let mut previous = None;
        for _ in 0..512 {
            let Some((t, frame)) = self.next(VIDEO)? else {
                return previous.context("该处没有可解码的画面");
            };
            let pts = t.saturating_sub(origin).max(0) as u64;
            if pts >= ticks {
                return Ok((origin, pts, frame));
            }
            previous = Some((origin, pts, frame));
            ensure!(
                start.elapsed().as_secs() < 5,
                "定位耗时较长，请选择附近的时间点"
            );
        }
        bail!("定位范围超出预览上限")
    }
}
fn frame_size(t: &IMFMediaType) -> Result<(usize, usize)> {
    let raw = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE)? };
    let (w, h) = ((raw >> 32) as usize, (raw as u32) as usize);
    ensure!(
        w > 0 && h > 0 && w <= 8192 && h <= 8192 && w * h <= 12_000_000,
        "视频分辨率超出预览上限"
    );
    Ok((w, h))
}
struct Locked(IMFMediaBuffer);
impl Drop for Locked {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Unlock();
        }
    }
}
fn with_sample<T>(s: &IMFSample, read: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    let buf = unsafe { s.ConvertToContiguousBuffer()? };
    let mut ptr = std::ptr::null_mut();
    let mut n = 0;
    let mut max = 0;
    unsafe { buf.Lock(&mut ptr, Some(&mut max), Some(&mut n))? };
    let _lock = Locked(buf);
    ensure!(
        n > 0 && n <= max && n <= 80 << 20 && !ptr.is_null(),
        "媒体样本长度异常"
    );
    // Borrowed only while Lock is held, and bounded by the reported current size.
    read(unsafe { std::slice::from_raw_parts(ptr, n as usize) })
}
fn show_time(ticks: u64) -> String {
    let s = ticks / 10_000_000;
    format!(
        "{:02}:{:02}.{:01}",
        s / 60,
        s % 60,
        (ticks / 1_000_000) % 10
    )
}
fn picture(sample: &IMFSample, t: &IMFMediaType, caption: &str) -> Result<Display> {
    let (w, h) = frame_size(t)?;
    let stride = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|n| n as i32)
        .unwrap_or_else(|_| {
            if acceleration::surface(sample) {
                w as i32 * 4
            } else {
                -(w as i32) * 4
            }
        });
    let pitch = stride.unsigned_abs() as usize;
    ensure!(pitch >= w * 4 && pitch <= w * 4 + 4096, "视频行宽无效");
    let shrink = (w as f32 / 1152.).max(h as f32 / 768.).max(1.);
    let width = ((w as f32 / shrink) as usize).max(1);
    let height = ((h as f32 / shrink) as usize).max(1);
    let rgba = with_sample(sample, |raw| {
        ensure!(raw.len() >= (h - 1) * pitch + w * 4, "视频帧被截断");
        let mut out = vec![0u8; 4 * width * height];
        for y in 0..height {
            let sy = y * h / height;
            let sy = if stride < 0 { h - 1 - sy } else { sy };
            let row = &raw[sy * pitch..sy * pitch + w * 4];
            for x in 0..width {
                let p = (x * w / width) * 4;
                let start = (y * width + x) * 4;
                out[start..start + 4].copy_from_slice(&[row[p + 2], row[p + 1], row[p], 255]);
            }
        }
        Ok(out)
    })?;
    Ok(Display::Image {
        rgba,
        width,
        height,
        caption: format!("{w} × {h}  ·  {caption}"),
    })
}
fn waveform(dec: &Decoder, duration: Option<u64>) -> Result<Display> {
    let ty = dec.select(false)?;
    let (hz, ch, bits) = unsafe {
        (
            ty.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?,
            ty.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?,
            ty.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)?,
        )
    };
    ensure!(
        (4000..=384000).contains(&hz) && (1..=16).contains(&ch) && matches!(bits, 8 | 16 | 24 | 32),
        "不支持输出的 PCM 格式"
    );
    let atom = bits as usize / 8;
    let mut peaks = Vec::new();
    let mut frames = 0usize;
    let start = Instant::now();
    let step = (hz as usize / 100).max(1);
    for _ in 0..2800 {
        if frames >= hz as usize * 24 || start.elapsed().as_secs() > 6 {
            break;
        }
        let Some((_, sample)) = dec.next(AUDIO)? else {
            break;
        };
        with_sample(&sample, |data| {
            for frame in data
                .chunks_exact(atom * ch as usize)
                .take(hz as usize * 24 - frames)
            {
                let amplitude = frame
                    .chunks_exact(atom)
                    .map(|v| {
                        if atom == 1 {
                            (v[0] as i16 - 128).unsigned_abs() as u32 * 256
                        } else {
                            i16::from_le_bytes([v[atom - 2], v[atom - 1]]).unsigned_abs() as u32
                        }
                    })
                    .max()
                    .unwrap_or_default();
                if frames.is_multiple_of(step) {
                    peaks.push(0u32)
                }
                if let Some(p) = peaks.last_mut() {
                    *p = (*p).max(amplitude)
                }
                frames += 1;
            }
            Ok(())
        })?;
    }
    ensure!(!peaks.is_empty(), "未解码出音频数据");
    let (width, height) = (1056, 240);
    let mut rgba = [20u8, 35, 58, 255].repeat(width * height);
    for x in 0..width {
        let a = x * peaks.len() / width;
        let b = ((x + 1) * peaks.len()).div_ceil(width);
        let peak = peaks[a..b.min(peaks.len())]
            .iter()
            .copied()
            .max()
            .unwrap_or_default() as usize;
        let len = 1 + peak * 104 / 32768;
        let mid = height / 2;
        for y in 0..height {
            let c = if y.abs_diff(mid) <= len {
                [72, 214, 188, 255]
            } else if x % 88 == 0 || y % 60 == 0 {
                [38, 59, 88, 255]
            } else {
                continue;
            };
            let i = (y * width + x) * 4;
            rgba[i..i + 4].copy_from_slice(&c)
        }
    }
    let total = duration.map(show_time).unwrap_or_else(|| "时长未知".into());
    Ok(Display::Image {
        width,
        height,
        rgba,
        caption: format!(
            "音频  ·  {total}  ·  {hz} Hz  ·  {ch} 声道  ·  波形取前 {:.1} 秒",
            frames as f64 / hz as f64
        ),
    })
}
#[derive(Clone)]
pub struct Clip {
    pub data: Arc<Vec<u8>>,
    pub mime: &'static str,
    pub duration: u64,
    pub video: bool,
}
impl Clip {
    pub fn render(&self, fraction: f64) -> Result<Display> {
        ensure!(fraction.is_finite(), "无效的时间点");
        let d = Decoder::new(&self.data)?;
        d.select(true)?;
        let ticks = (fraction.clamp(0., 0.995) * self.duration as f64) as u64;
        let (_, pts, s) = d.video_start(ticks)?;
        picture(
            &s,
            &d.video_type()?,
            &format!(
                "定位帧  ·  {} / {}",
                show_time(pts),
                show_time(self.duration)
            ),
        )
    }
}
pub fn detect(data: &[u8]) -> Option<&'static str> {
    if data.len() < 16 {
        return None;
    }
    if &data[4..8] == b"ftyp" {
        return Some(if &data[8..12] == b"M4A " {
            "audio/mp4"
        } else {
            "video/mp4"
        });
    }
    if data.starts_with(b"RIFF") {
        return match &data[8..12] {
            b"WAVE" => Some("audio/wav"),
            b"AVI " => Some("video/avi"),
            _ => None,
        };
    }
    if data.starts_with(b"\0\0\x01\xba") {
        return Some("video/mpeg");
    }
    if data[0] == 255 && data[1] & 0xf6 == 0xf0 {
        return Some("audio/aac");
    }
    if data.starts_with(b"OggS\0") {
        return Some("audio/ogg");
    }
    if data.starts_with(b"FORM") && matches!(&data[8..12], b"AIFF" | b"AIFC") {
        return Some("audio/aiff");
    }
    if data.starts_with(b"ID3") || data[0] == 255 && matches!(data[1] & 0xfe, 0xfa | 0xf2 | 0xe2) {
        return Some("audio/mpeg");
    }
    if data.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("video/webm");
    }
    None
}
pub fn decode(data: &[u8], mime: &'static str) -> Result<(Display, u64, bool)> {
    let d = Decoder::new(data)?;
    let duration = d.duration();
    if mime.starts_with("video/")
        && d.select(true).is_ok()
        && let Some((_, frame)) = d.next(VIDEO)?
    {
        let total = duration.map(show_time).unwrap_or_else(|| "时长未知".into());
        return Ok((
            picture(
                &frame,
                &d.video_type()?,
                &format!("视频  ·  {} / {total}", show_time(0)),
            )?,
            duration.unwrap_or(0),
            true,
        ));
    }
    Ok((waveform(&d, duration)?, duration.unwrap_or(0), false))
}
/// Playback is opt-in, separate from decoding a thumbnail. Never adjust the system mixer.
pub struct Sound {
    player: MediaPlayer,
    _source: MediaSource,
    _stream: InMemoryRandomAccessStream,
}
impl Sound {
    pub fn start(clip: &Clip, position: f64) -> Result<Self> {
        let stream = memory(&clip.data)?;
        let src = MediaSource::CreateFromStream(&stream, &HSTRING::from(clip.mime))?;
        let player = MediaPlayer::new()?;
        player.SetAutoPlay(false)?;
        player.SetVolume(0.32)?;
        player.SetSource(&src)?;
        let sound = Self {
            player,
            _source: src,
            _stream: stream,
        };
        if position > 0. && clip.duration > 0 {
            let _ = sound
                .player
                .PlaybackSession()?
                .SetPosition(windows::Foundation::TimeSpan {
                    Duration: (clip.duration as f64 * position) as i64,
                });
        }
        sound.player.Play()?;
        Ok(sound)
    }
    pub fn position(&self) -> Option<u64> {
        self.player
            .PlaybackSession()
            .ok()?
            .Position()
            .ok()
            .map(|x| x.Duration.max(0) as u64)
    }
}
impl Drop for Sound {
    fn drop(&mut self) {
        let _ = self.player.Pause();
        let _ = self.player.Close();
        let _ = self._source.Close();
    }
}

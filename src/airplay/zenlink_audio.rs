//! ZenLink AAC-ELD decoding and Windows audio output.
//!
//! AirPlay delivers encrypted AAC-ELD access units through zenlink-airplay.
//! The receiver decrypts and reorders packets before invoking Sink::audio;
//! this module decodes those access units with ZenLink's zlaac.dll and feeds
//! the PCM samples to ZenLink's WASAPI jitter-buffered player.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

use libloading::Library;

type Open = unsafe extern "C" fn(*const u8, i32, i32, i32, i32) -> *mut c_void;
type Decode = unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut i16, i32) -> i32;
type Close = unsafe extern "C" fn(*mut c_void);

const OUTPUT_RATE: i32 = 48_000;
const OUTPUT_CHANNELS: i32 = 2;
const MAX_OUTPUT_FRAMES: usize = 8192;

pub(super) fn play(receiver: Receiver<Vec<u8>>) {
    let Ok(first) = receiver.recv() else {
        return;
    };

    let mut decoder = match AacDecoder::new() {
        Ok(decoder) => decoder,
        Err(error) => {
            tracing::warn!(%error, "AAC-ELD decoder unavailable; continuing with video only");
            drain_until_session_ends(receiver);
            return;
        }
    };
    let mut player = match ::zenlink_audio::Player::start() {
        Ok(player) => player,
        Err(error) => {
            tracing::warn!(%error, "Windows audio output unavailable; continuing with video only");
            drain_until_session_ends(receiver);
            return;
        }
    };

    // Match ZenLink's Wi-Fi playback tuning: smooth clock correction and a
    // 60 ms jitter floor prevent short WLAN bursts from causing audible gaps.
    player.set_smooth(true);
    player.set_jitter_ms(60.0);
    tracing::info!("AirPlay AAC-ELD audio decoder and WASAPI output are ready");

    for access_unit in std::iter::once(first).chain(receiver) {
        let pcm = decoder.decode(&access_unit);
        if !pcm.is_empty() {
            player.feed(pcm);
        }
    }
    tracing::info!("AirPlay audio session ended");
}

fn drain_until_session_ends(receiver: Receiver<Vec<u8>>) {
    for _ in receiver {}
}

struct AacDecoder {
    _library: Library,
    handle: *mut c_void,
    decode_fn: Decode,
    close_fn: Close,
    output: Vec<i16>,
}

// The decoder is created and used exclusively by the audio worker thread.
unsafe impl Send for AacDecoder {}

impl AacDecoder {
    fn new() -> Result<Self, String> {
        let dll = zlaac_dll_path()?;
        // SAFETY: the DLL path is resolved to the application directory or
        // this repository's pinned ZenLink submodule, never a bare search name.
        let library = unsafe { Library::new(&dll) }
            .map_err(|error| format!("加载 {} 失败：{error}", dll.display()))?;
        // SAFETY: these three C ABI signatures are the exports documented by
        // ZenLink's zlaac.c wrapper and its Rust AAC adapter.
        let open_fn: Open = unsafe {
            *library
                .get::<Open>(b"zl_aac_open\\0")
                .map_err(|error| format!("缺少 AAC 解码入口：{error}"))?
        };
        let decode_fn: Decode = unsafe {
            *library
                .get::<Decode>(b"zl_aac_decode\\0")
                .map_err(|error| format!("缺少 AAC 解码函数：{error}"))?
        };
        let close_fn: Close = unsafe {
            *library
                .get::<Close>(b"zl_aac_close\\0")
                .map_err(|error| format!("缺少 AAC 释放函数：{error}"))?
        };
        let asc = &zenlink_airplay::audio::ASC;
        let handle = unsafe {
            open_fn(
                asc.as_ptr(),
                asc.len() as i32,
                zenlink_airplay::audio::RATE,
                OUTPUT_CHANNELS,
                OUTPUT_RATE,
            )
        };
        if handle.is_null() {
            return Err("AAC-ELD 解码器无法使用当前音频配置启动".into());
        }
        Ok(Self {
            _library: library,
            handle,
            decode_fn,
            close_fn,
            output: vec![0; MAX_OUTPUT_FRAMES * OUTPUT_CHANNELS as usize],
        })
    }

    fn decode(&mut self, access_unit: &[u8]) -> &[u8] {
        if access_unit.is_empty() {
            return &[];
        }
        let frames = unsafe {
            (self.decode_fn)(
                self.handle,
                access_unit.as_ptr(),
                access_unit.len() as i32,
                self.output.as_mut_ptr(),
                MAX_OUTPUT_FRAMES as i32,
            )
        };
        if frames <= 0 {
            return &[];
        }
        let bytes = (frames as usize)
            .min(MAX_OUTPUT_FRAMES)
            .saturating_mul(OUTPUT_CHANNELS as usize)
            .saturating_mul(std::mem::size_of::<i16>());
        // SAFETY: the decoder wrote at most MAX_OUTPUT_FRAMES stereo i16
        // samples into output; the returned byte slice stays within that Vec.
        unsafe { std::slice::from_raw_parts(self.output.as_ptr().cast::<u8>(), bytes) }
    }
}

impl Drop for AacDecoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.close_fn)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn zlaac_dll_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("zlaac.dll")))
        .filter(|path| path.is_file())
    {
        return Ok(path);
    }

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("vendor/zenlink/ZenshiroDev/resources/windows/native/zlaac/zlaac.dll");
    if source.is_file() {
        return Ok(source);
    }

    Err(format!("找不到 AAC 解码库：{}", source.display()))
}

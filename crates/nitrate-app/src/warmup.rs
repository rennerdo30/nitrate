//! Touches macOS frameworks that are slow on first use, on workers, while the
//! rest of the app starts. mpv sets up decoding and audio one after the other
//! and only once the graphics context exists; by then these are connected.
//!
//! Measured (Apple M6, 1080p30 H.264, 14 interleaved runs each): first video
//! frame 159 ms without, 137 ms with.

use std::ffi::c_void;

const CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const AUDIO_SYSTEM_OBJECT: u32 = 1;

#[repr(C)]
struct AudioPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const DEFAULT_OUTPUT: AudioPropertyAddress =
    AudioPropertyAddress { selector: u32::from_be_bytes(*b"dOut"), scope: u32::from_be_bytes(*b"glob"), element: 0 };

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const AudioPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

fn video_decoder() {
    // SAFETY: a plain query; loading the decoder service is its side effect.
    unsafe { VTIsHardwareDecodeSupported(CODEC_H264) };
}

fn audio_service() {
    let mut device = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the property is one AudioObjectID (u32), and `size` says so. The
    // answer does not matter: mpv asks again and reports errors.
    unsafe {
        AudioObjectGetPropertyData(
            AUDIO_SYSTEM_OBJECT,
            &DEFAULT_OUTPUT,
            0,
            std::ptr::null(),
            &mut size,
            (&raw mut device).cast(),
        )
    };
}

/// Starts both and returns at once. Without them startup is only slower.
pub fn start() {
    for (name, touch) in [("nitrate-warm-video", video_decoder as fn()), ("nitrate-warm-audio", audio_service)] {
        if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(touch) {
            eprintln!("nitrate: {name}: {e}");
        }
    }
}

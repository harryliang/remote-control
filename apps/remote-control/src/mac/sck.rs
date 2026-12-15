//! macOS: screen (and system sound) capture with ScreenCaptureKit (macOS
//! 12.3+; sound 13+). The system scales the display to the picture size and
//! converts it to NV12 on the GPU; frames arrive on a dispatch queue and the
//! newest one waits in `Shared` for the capture loop. The pointer is left out
//! (the viewer draws its own, as with WGC on Windows).

#![allow(dead_code)]

use std::{
    ffi::c_void,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_core_media::{CMSampleBuffer, CMTime as ObjcCMTime};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};

use crate::macmedia::*;

/// A captured picture: a retained NV12 `CVPixelBuffer` and when it was shown
/// (host clock, nanoseconds).
pub struct Frame {
    pub pixels: Cf,
    pub at_ns: u64,
}

impl Frame {
    pub fn pixel_buffer(&self) -> CVPixelBufferRef {
        self.pixels.ptr() as CVPixelBufferRef
    }
}

/// Sound from the system: interleaved f32 samples.
pub struct Sound {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Frame>>,
    cv: Condvar,
    stopped: AtomicBool,
    error: Mutex<Option<String>>,
    sound: Mutex<Option<Box<dyn FnMut(Sound) + Send>>>,
}

struct Ivars {
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[name = "RcScreenCaptureOutput"]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let sb = sample as *const CMSampleBuffer as CMSampleBufferRef;
            if kind == SCStreamOutputType::Screen {
                on_screen(&self.ivars().shared, sb);
            } else if kind == SCStreamOutputType::Audio {
                on_sound(&self.ivars().shared, sb);
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            let shared = &self.ivars().shared;
            *shared.error.lock().unwrap() = Some(error.localizedDescription().to_string());
            shared.stopped.store(true, Ordering::SeqCst);
            shared.cv.notify_all();
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { shared });
        unsafe { msg_send![super(this), init] }
    }
}

/// `SCFrameStatusComplete`: a new picture (the others are idle, blank, ...).
const FRAME_COMPLETE: i64 = 0;

fn frame_status(sb: CMSampleBufferRef) -> Option<i64> {
    unsafe {
        let arr = CMSampleBufferGetSampleAttachmentsArray(sb, false);
        if arr.is_null() || CFArrayGetCount(arr) == 0 {
            return None;
        }
        let d = CFArrayGetValueAtIndex(arr, 0);
        let key = objc2_screen_capture_kit::SCStreamFrameInfoStatus;
        let v = CFDictionaryGetValue(d, key as *const _ as *const c_void);
        if v.is_null() {
            return None;
        }
        let mut n = 0i64;
        CFNumberGetValue(v, kCFNumberSInt64Type, &mut n as *mut i64 as *mut c_void).then_some(n)
    }
}

fn on_screen(shared: &Shared, sb: CMSampleBufferRef) {
    unsafe {
        if !CMSampleBufferIsValid(sb) || frame_status(sb) != Some(FRAME_COMPLETE) {
            return;
        }
        let pb = CMSampleBufferGetImageBuffer(sb);
        if pb.is_null() {
            return;
        }
        let pts = CMSampleBufferGetPresentationTimeStamp(sb);
        let at_ns = if pts.is_valid() { (pts.seconds() * 1e9) as u64 } else { crate::macsys::host_time_ns() };
        *shared.latest.lock().unwrap() = Some(Frame { pixels: Cf::retain(pb as CFTypeRef), at_ns });
    }
    shared.cv.notify_all();
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 8],
}

#[repr(C)]
#[derive(Default)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sb: CMSampleBufferRef,
        size_needed: *mut usize,
        list: *mut AudioBufferList,
        list_size: usize,
        block_alloc: CFAllocatorRef,
        mem_alloc: CFAllocatorRef,
        flags: u32,
        block_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(desc: CMFormatDescriptionRef) -> *const AudioStreamBasicDescription;
}

const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1;
const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

fn on_sound(shared: &Shared, sb: CMSampleBufferRef) {
    let mut sink = shared.sound.lock().unwrap();
    let Some(sink) = sink.as_mut() else { return };
    unsafe {
        let desc = CMSampleBufferGetFormatDescription(sb);
        if desc.is_null() {
            return;
        }
        let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc);
        if asbd.is_null() {
            return;
        }
        let asbd = &*asbd;
        if asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT == 0 || asbd.bits_per_channel != 32 {
            return;
        }
        let mut list: AudioBufferList = std::mem::zeroed();
        let mut block: CMBlockBufferRef = std::ptr::null_mut();
        let st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb,
            std::ptr::null_mut(),
            &mut list,
            std::mem::size_of::<AudioBufferList>(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut block,
        );
        if st != 0 {
            return;
        }
        let _block = Cf(block as CFTypeRef);
        let channels = asbd.channels_per_frame.clamp(1, 8) as usize;
        let mut samples;
        if asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED != 0 {
            let n = list.count.min(8) as usize;
            let frames = if n > 0 { list.buffers[0].size as usize / 4 } else { 0 };
            samples = vec![0f32; frames * channels];
            for c in 0..channels.min(n) {
                let b = &list.buffers[c];
                let src = std::slice::from_raw_parts(b.data as *const f32, (b.size as usize / 4).min(frames));
                for (i, s) in src.iter().enumerate() {
                    samples[i * channels + c] = *s;
                }
            }
        } else {
            if list.count == 0 {
                return;
            }
            let b = &list.buffers[0];
            samples = std::slice::from_raw_parts(b.data as *const f32, b.size as usize / 4).to_vec();
        }
        sink(Sound { rate: asbd.sample_rate as u32, channels: channels as u16, samples });
    }
}

/// The displays and windows ScreenCaptureKit may capture now.
fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Retained<SCShareableContent>, String>>(1);
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let r = if let Some(c) = unsafe { Retained::retain(content) } {
            Ok(c)
        } else if let Some(e) = unsafe { error.as_ref() } {
            Err(e.localizedDescription().to_string())
        } else {
            Err("no content".into())
        };
        let _ = tx.try_send(r);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(e)) => {
            if !crate::macsys::can_capture_screen() {
                crate::macsys::request_capture_screen();
                bail!(
                    "this app may not record the screen yet: allow it in System Settings > Privacy & Security > Screen & System Audio Recording ({e})"
                );
            }
            bail!("ScreenCaptureKit: {e}")
        }
        Err(_) => bail!("ScreenCaptureKit gave no list of displays within 5 s"),
    }
}

/// Waits for a completion handler that reports only an error.
fn wait_done(what: &str, f: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<String>>(1);
    let block = RcBlock::new(move |error: *mut NSError| {
        let _ = tx.try_send(unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string()));
    });
    f(&block);
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(anyhow!("{what}: {e}")),
        Err(_) => Err(anyhow!("{what}: no answer within 5 s")),
    }
}

pub enum Target {
    Display(u32),
    Window(u32),
}

/// What to capture and how big.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// BGRA pictures (for HEVC 4:4:4) instead of NV12.
    pub bgra: bool,
}

fn stream_config(c: Config, sound: bool) -> Retained<SCStreamConfiguration> {
    unsafe {
        let cfg = SCStreamConfiguration::new();
        cfg.setWidth(c.width as usize);
        cfg.setHeight(c.height as usize);
        cfg.setPixelFormat(if c.bgra { crate::encode::PIXEL_BGRA } else { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange });
        cfg.setShowsCursor(false);
        cfg.setScalesToFit(true);
        cfg.setQueueDepth(5);
        let t = ObjcCMTime::new(1, c.fps.max(1) as i32);
        cfg.setMinimumFrameInterval(t);
        cfg.setColorMatrix(&*(kCVImageBufferYCbCrMatrix_ITU_R_709_2 as *const objc2_core_foundation::CFString));
        if sound {
            cfg.setCapturesAudio(true);
            cfg.setExcludesCurrentProcessAudio(true);
            cfg.setSampleRate(48_000);
            cfg.setChannelCount(2);
        }
        cfg
    }
}

/// A running capture. Dropping it stops the stream.
pub struct Capture {
    stream: Retained<SCStream>,
    output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
    shared: Arc<Shared>,
    pub config: Config,
    /// The last picture taken (encoded again for a key frame or refining).
    pub last: Option<Frame>,
    sound: bool,
    video: bool,
}

unsafe impl Send for Capture {}

impl Capture {
    /// Starts capturing a display (by CoreGraphics id) or a window.
    pub fn start(target: Target, c: Config) -> Result<Capture> {
        Self::start_with(target, c, true, None)
    }

    /// System sound only (the main display's stream with a tiny picture).
    pub fn sound(sink: Box<dyn FnMut(Sound) + Send>) -> Result<Capture> {
        let main = crate::macsys::active_displays().first().copied().ok_or_else(|| anyhow!("no display"))?;
        Self::start_with(Target::Display(main), Config { width: 2, height: 2, fps: 1, bgra: false }, false, Some(sink))
    }

    fn start_with(target: Target, c: Config, video: bool, sound: Option<Box<dyn FnMut(Sound) + Send>>) -> Result<Capture> {
        let content = shareable_content()?;
        let filter = unsafe {
            match target {
                Target::Display(id) => {
                    let displays = content.displays();
                    let d: Retained<SCDisplay> = displays
                        .iter()
                        .find(|d| d.displayID() == id)
                        .ok_or_else(|| anyhow!("display {id} cannot be captured"))?;
                    // The privacy screen's cover is for the people at the Mac, not the controller.
                    let cover = crate::privacy::cover_pid();
                    let hide: Vec<Retained<SCWindow>> = if cover == 0 {
                        Vec::new()
                    } else {
                        content
                            .windows()
                            .iter()
                            .filter(|w| w.owningApplication().is_some_and(|a| a.processID() == cover as i32))
                            .collect()
                    };
                    let hide: Retained<NSArray<SCWindow>> = NSArray::from_retained_slice(&hide);
                    SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &d, &hide)
                }
                Target::Window(id) => {
                    let windows = content.windows();
                    let w: Retained<SCWindow> = windows
                        .iter()
                        .find(|w| w.windowID() == id)
                        .ok_or_else(|| anyhow!("window {id} cannot be captured"))?;
                    SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &w)
                }
            }
        };
        let shared = Arc::new(Shared::default());
        let has_sound = sound.is_some();
        *shared.sound.lock().unwrap() = sound;
        let output = Output::new(shared.clone());
        let cfg = stream_config(c, has_sound);
        let delegate = ProtocolObject::<dyn SCStreamDelegate>::from_ref(&*output);
        let stream = unsafe { SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &cfg, Some(delegate)) };
        let queue = DispatchQueue::new("remote-control.capture", None);
        let out = ProtocolObject::<dyn SCStreamOutput>::from_ref(&*output);
        unsafe {
            // A stream with only sound still needs its screen output added,
            // or ScreenCaptureKit logs an error for every dropped frame.
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(out, SCStreamOutputType::Screen, Some(&queue))
                .map_err(|e| anyhow!("ScreenCaptureKit: {}", e.localizedDescription()))?;
            if has_sound {
                stream
                    .addStreamOutput_type_sampleHandlerQueue_error(out, SCStreamOutputType::Audio, Some(&queue))
                    .map_err(|e| anyhow!("ScreenCaptureKit sound: {}", e.localizedDescription()))?;
            }
        }
        wait_done("starting the screen capture", |b| unsafe { stream.startCaptureWithCompletionHandler(Some(b)) })?;
        Ok(Capture { stream, output, _queue: queue, shared, config: c, last: None, sound: has_sound, video })
    }

    /// Another picture size or frame rate, without starting again.
    /// The system stopped the stream (display gone, permission withdrawn, …).
    pub fn stopped(&self) -> bool {
        self.shared.stopped.load(Ordering::SeqCst)
    }

    pub fn reconfigure(&mut self, c: Config) -> Result<()> {
        if c == self.config {
            return Ok(());
        }
        let cfg = stream_config(c, self.sound);
        wait_done("changing the screen capture", |b| unsafe { self.stream.updateConfiguration_completionHandler(&cfg, Some(b)) })?;
        self.config = c;
        // Pictures of the old size are of no use to an encoder of the new size.
        self.last = None;
        *self.shared.latest.lock().unwrap() = None;
        Ok(())
    }

    /// Waits up to `wait` for a new picture; `Ok(true)` when there is one
    /// (then in `last`).
    pub fn grab(&mut self, wait: Duration) -> Result<bool> {
        let deadline = Instant::now() + wait;
        let mut g = self.shared.latest.lock().unwrap();
        loop {
            if self.shared.stopped.load(Ordering::SeqCst) {
                let e = self.shared.error.lock().unwrap().clone().unwrap_or_else(|| "stopped".into());
                bail!("the screen capture stopped: {e}");
            }
            if let Some(f) = g.take() {
                drop(g);
                // ScreenCaptureKit may hand over the previous size for a frame
                // or two after a change.
                let pb = f.pixel_buffer();
                let (w, h) = unsafe { (CVPixelBufferGetWidth(pb) as u32, CVPixelBufferGetHeight(pb) as u32) };
                if (w, h) != (self.config.width, self.config.height) {
                    g = self.shared.latest.lock().unwrap();
                    continue;
                }
                self.last = Some(f);
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            g = self.shared.cv.wait_timeout(g, deadline - now).unwrap().0;
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = &self.output;
        let _ = wait_done("stopping the screen capture", |b| unsafe { self.stream.stopCaptureWithCompletionHandler(Some(b)) });
        let _ = self.video;
    }
}

thread_local! {
    /// The window list for snapshots, fetched at most once a second per thread.
    static SNAP_CONTENT: std::cell::RefCell<Option<(Instant, Retained<SCShareableContent>)>> = const { std::cell::RefCell::new(None) };
}

/// A picture of window `id` alone (even where others cover it), fitted into
/// `max_w` × `max_h` pixels, as a PNG. Needs macOS 14 (`SCScreenshotManager`).
pub fn window_png(id: u32, max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
    use objc2_core_graphics::CGImage;
    use objc2_screen_capture_kit::SCScreenshotManager;

    objc2::runtime::AnyClass::get(c"SCScreenshotManager")?;
    let content = SNAP_CONTENT.with_borrow_mut(|slot| {
        if let Some((at, c)) = slot.as_ref()
            && at.elapsed() < Duration::from_secs(1)
        {
            return Some(c.clone());
        }
        let c = shareable_content().ok()?;
        *slot = Some((Instant::now(), c.clone()));
        Some(c)
    })?;
    let window = unsafe { content.windows() }.iter().find(|w| unsafe { w.windowID() } == id)?;
    let frame = unsafe { window.frame() };
    if frame.size.width < 1.0 || frame.size.height < 1.0 {
        return None;
    }
    // Twice the points at most: thumbnails stay sharp on Retina without being big.
    let scale = (max_w as f64 / frame.size.width).min(max_h as f64 / frame.size.height).min(2.0);
    let (w, h) = ((frame.size.width * scale).round().max(1.0), (frame.size.height * scale).round().max(1.0));
    let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(w as usize);
        config.setHeight(h as usize);
        config.setShowsCursor(false);
        config.setScalesToFit(true);
        config.setIgnoreShadowsSingleWindow(true);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<Retained<CGImage>>>(1);
    let block = RcBlock::new(move |image: *mut CGImage, _error: *mut NSError| {
        let _ = tx.try_send(unsafe { Retained::retain(image) });
    });
    unsafe { SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, Some(&block)) };
    let image = rx.recv_timeout(Duration::from_secs(2)).ok()??;
    objc2::rc::autoreleasepool(|_| {
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &image);
        let png = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &objc2_foundation::NSDictionary::new()) }?;
        Some(png.to_vec())
    })
}

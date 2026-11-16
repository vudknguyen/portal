//! Spike B: capture the Vz display and inject input without a visible window.
//!
//! Boots the disk VM with a virtio GPU, USB keyboard and pointer, attaches a
//! VZVirtualMachineView, then on a timer: capture, type a string, capture.
//!
//! PORTAL_WINDOW = none | hidden | offscreen | visible selects how the view
//! is hosted, to find the least intrusive setup that still renders.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBitmapImageFileType,
    NSEvent, NSEventModifierFlags, NSEventType, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSPoint, NSRect, NSSize, NSString};
use objc2_virtualization::{
    VZGraphicsDeviceConfiguration, VZKeyboardConfiguration, VZPointingDeviceConfiguration,
    VZUSBKeyboardConfiguration, VZUSBScreenCoordinatePointingDeviceConfiguration,
    VZVirtioGraphicsDeviceConfiguration, VZVirtioGraphicsScanoutConfiguration, VZVirtualMachine,
    VZVirtualMachineView,
};

use super::disk::{config, fail};

const W: usize = 1280;
const H: usize = 800;

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceGetTypeID() -> usize;
    fn IOSurfaceLock(s: *const c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(s: *const c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(s: *const c_void) -> *const u8;
    fn IOSurfaceGetWidth(s: *const c_void) -> usize;
    fn IOSurfaceGetHeight(s: *const c_void) -> usize;
    fn IOSurfaceGetBytesPerRow(s: *const c_void) -> usize;
    fn IOSurfaceGetPixelFormat(s: *const c_void) -> u32;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFGetTypeID(cf: *const c_void) -> usize;
}

struct MainOnly<T>(T);
unsafe impl<T> Send for MainOnly<T> {}
impl<T> MainOnly<T> {
    fn get(&self) -> &T {
        &self.0
    }
}

/// Method 1: AppKit's view caching. Works only if the view draws via AppKit.
fn capture_cache_display(view: &VZVirtualMachineView, path: &str) {
    let t = Instant::now();
    let bounds = view.bounds();
    let Some(rep) = view.bitmapImageRepForCachingDisplayInRect(bounds) else {
        eprintln!("[capture/cacheDisplay] no bitmap rep");
        return;
    };
    view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let png = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    };
    match png {
        Some(data) => {
            std::fs::write(path, data.to_vec()).unwrap();
            eprintln!("[capture/cacheDisplay] {path} in {:?}", t.elapsed());
        }
        None => eprintln!("[capture/cacheDisplay] PNG encoding failed"),
    }
}

/// Depth-first search of a CALayer tree for a layer whose contents is an IOSurface.
unsafe fn find_surface(layer: &AnyObject, depth: usize, log: bool) -> Option<Retained<AnyObject>> {
    unsafe {
        let contents: Option<Retained<AnyObject>> = msg_send![layer, contents];
        if log {
            let class: Retained<NSString> = msg_send![layer, className];
            eprintln!(
                "[layers] {}{} contents={}",
                "  ".repeat(depth),
                class,
                contents.is_some()
            );
        }
        if let Some(c) = contents {
            if CFGetTypeID(Retained::as_ptr(&c) as *const c_void) == IOSurfaceGetTypeID() {
                return Some(c);
            }
        }
        let subs: Option<Retained<NSArray<AnyObject>>> = msg_send![layer, sublayers];
        for sub in subs.iter().flat_map(|a| a.iter()) {
            if let Some(found) = find_surface(&sub, depth + 1, log) {
                return Some(found);
            }
        }
        None
    }
}

/// Method 2: read the IOSurface the view's layer tree presents.
fn capture_iosurface(view: &VZVirtualMachineView, path: &str, log: bool) {
    let t = Instant::now();
    unsafe {
        let layer: Option<Retained<AnyObject>> = msg_send![view, layer];
        let Some(layer) = layer else {
            eprintln!("[capture/iosurface] view has no layer");
            return;
        };
        let Some(surface) = find_surface(&layer, 0, log) else {
            eprintln!("[capture/iosurface] no IOSurface in the layer tree");
            return;
        };
        let s = Retained::as_ptr(&surface) as *const c_void;
        IOSurfaceLock(s, 1, std::ptr::null_mut()); // read-only
        let (w, h, stride) = (IOSurfaceGetWidth(s), IOSurfaceGetHeight(s), IOSurfaceGetBytesPerRow(s));
        let fmt = IOSurfaceGetPixelFormat(s).to_be_bytes();
        let base = IOSurfaceGetBaseAddress(s);
        let mut rgba = Vec::with_capacity(w * h * 4);
        let mut lit = 0usize;
        for y in 0..h {
            let row = std::slice::from_raw_parts(base.add(y * stride), w * 4);
            for px in row.chunks_exact(4) {
                // BGRA -> RGBA
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                if px[0] as u16 + px[1] as u16 + px[2] as u16 > 48 {
                    lit += 1;
                }
            }
        }
        IOSurfaceUnlock(s, 1, std::ptr::null_mut());
        let t_read = t.elapsed();

        let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut enc = png::Encoder::new(file, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header().unwrap().write_image_data(&rgba).unwrap();
        eprintln!(
            "[capture/iosurface] {path} {w}x{h} fmt={} lit_pixels={lit} read {:?} total {:?}",
            String::from_utf8_lossy(&fmt),
            t_read,
            t.elapsed()
        );
    }
}

/// Send one key press+release straight to the view (no window focus needed).
fn key(view: &VZVirtualMachineView, ch: &str, code: u16) {
    for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
        let s = NSString::from_str(ch);
        let ev = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            &s,
            &s,
            false,
            code,
        )
        .expect("key event");
        if kind == NSEventType::KeyDown {
            view.keyDown(&ev);
        } else {
            view.keyUp(&ev);
        }
    }
}

pub fn run(disk: &str, seed: &str, vars: &str, out: &str) -> ! {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let mode = std::env::var("PORTAL_WINDOW").unwrap_or_else(|_| "none".into());
    let wait: u64 = std::env::var("PORTAL_WAIT").ok().and_then(|s| s.parse().ok()).unwrap_or(25);
    std::fs::create_dir_all(out).unwrap();
    let t0 = Instant::now();

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let vm = unsafe {
        let config = config(disk, seed, vars, 4, 4096);

        let scanout = VZVirtioGraphicsScanoutConfiguration::initWithWidthInPixels_heightInPixels(
            VZVirtioGraphicsScanoutConfiguration::alloc(),
            W as isize,
            H as isize,
        );
        let gpu = VZVirtioGraphicsDeviceConfiguration::new();
        gpu.setScanouts(&NSArray::from_retained_slice(&[scanout]));
        let gpu: Retained<VZGraphicsDeviceConfiguration> = Retained::into_super(gpu);
        config.setGraphicsDevices(&NSArray::from_retained_slice(&[gpu]));

        let kb: Retained<VZKeyboardConfiguration> =
            Retained::into_super(VZUSBKeyboardConfiguration::new());
        config.setKeyboards(&NSArray::from_retained_slice(&[kb]));
        let ptr: Retained<VZPointingDeviceConfiguration> =
            Retained::into_super(VZUSBScreenCoordinatePointingDeviceConfiguration::new());
        config.setPointingDevices(&NSArray::from_retained_slice(&[ptr]));

        if let Err(e) = config.validateWithError() {
            fail("invalid VM configuration", &e);
        }
        VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config)
    };

    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(W as f64, H as f64));
    let view = unsafe { VZVirtualMachineView::initWithFrame(VZVirtualMachineView::alloc(mtm), rect) };
    view.setWantsLayer(true);
    unsafe { view.setVirtualMachine(Some(&vm)) };

    // Host the view. "none" leaves it windowless.
    let window = if mode == "none" {
        None
    } else {
        let w = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { w.setReleasedWhenClosed(false) };
        w.setContentView(Some(&view));
        match mode.as_str() {
            "offscreen" => {
                w.setFrameOrigin(NSPoint::new(-20000.0, -20000.0));
                w.orderBack(None);
            }
            "visible" => w.orderFrontRegardless(),
            _ => {} // "hidden": window exists but is never ordered in
        }
        Some(w)
    };
    eprintln!("[portal] window mode: {mode}");

    let started = RcBlock::new(move |err: *mut NSError| {
        if let Some(e) = unsafe { err.as_ref() } {
            fail("start", e);
        }
        eprintln!("[portal] start callback at {:?}", t0.elapsed());
    });
    unsafe { vm.startWithCompletionHandler(&started) };

    // Script: wait for boot, capture, type, capture, exit.
    let script_view = MainOnly(view.clone());
    let out = out.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(wait));
        let (v, o) = (MainOnly(script_view.get().clone()), out.clone());
        DispatchQueue::main().exec_async(move || {
            capture_cache_display(v.get(), &format!("{o}/1-cache.png"));
            capture_iosurface(v.get(), &format!("{o}/1-surface.png"), true);
            for (ch, code) in [("u", 32), ("b", 11), ("u", 32), ("n", 45), ("t", 17), ("u", 32), ("\r", 36)] {
                key(v.get(), ch, code);
            }
            eprintln!("[portal] typed 'ubuntu<Return>'");
        });
        std::thread::sleep(Duration::from_secs(3));
        let (v, o) = (MainOnly(script_view.get().clone()), out.clone());
        DispatchQueue::main().exec_async(move || {
            capture_cache_display(v.get(), &format!("{o}/2-cache.png"));
            capture_iosurface(v.get(), &format!("{o}/2-surface.png"), false);
            std::process::exit(0);
        });
    });

    app.run();
    drop((vm, window));
    std::process::exit(0);
}

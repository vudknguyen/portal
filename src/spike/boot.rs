//! Spike D: drive Apple's Virtualization.framework from Rust alone (objc2).
//!
//! Boots a Linux kernel whose initramfs /init is the Portal guest agent. The
//! agent connects back over vsock; we then measure exec-ready time, vsock
//! round-trip latency and fork+exec latency.

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use dispatch2::DispatchQueue;
use objc2_foundation::{
    NSArray, NSData, NSError, NSFileHandle, NSObject, NSObjectProtocol, NSRunLoop, NSString,
    NSURL,
};
use objc2_virtualization::{
    VZBootLoader, VZEntropyDeviceConfiguration, VZFileHandleSerialPortAttachment,
    VZGenericMachineIdentifier, VZGenericPlatformConfiguration, VZLinuxBootLoader,
    VZPlatformConfiguration, VZSerialPortAttachment, VZSerialPortConfiguration,
    VZSocketDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioSocketConnection, VZVirtioSocketDevice,
    VZVirtioSocketDeviceConfiguration, VZVirtioSocketListener, VZVirtioSocketListenerDelegate,
    VZVirtualMachine, VZVirtualMachineConfiguration,
};


const AGENT_PORT: u32 = 1024;

define_class!(
    // Accepts the guest agent's vsock connection and hands its fd to a worker.
    #[unsafe(super(NSObject))]
    #[name = "PortalVsockListener"]
    #[ivars = Sender<RawFd>]
    struct ListenerDelegate;

    unsafe impl NSObjectProtocol for ListenerDelegate {}

    unsafe impl VZVirtioSocketListenerDelegate for ListenerDelegate {
        #[unsafe(method(listener:shouldAcceptNewConnection:fromSocketDevice:))]
        fn accept(
            &self,
            _listener: &VZVirtioSocketListener,
            connection: &VZVirtioSocketConnection,
            _device: &VZVirtioSocketDevice,
        ) -> bool {
            // The connection object closes its fd on dealloc; keep our own copy.
            let fd = unsafe { libc::dup(connection.fileDescriptor()) };
            self.ivars().send(fd).is_ok()
        }
    }
);

impl ListenerDelegate {
    fn new(tx: Sender<RawFd>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(tx);
        unsafe { msg_send![super(this), init] }
    }
}

fn pipe() -> (RawFd, RawFd) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe() failed");
    (fds[0], fds[1])
}

fn file_url(path: &str) -> Retained<NSURL> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    NSURL::fileURLWithPath(&NSString::from_str(abs.to_str().unwrap()))
}

fn stats(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let pick = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    eprintln!(
        "[portal] {label}: n={} p50 {:?} p99 {:?} max {:?}",
        samples.len(),
        pick(0.5),
        pick(0.99),
        samples[samples.len() - 1]
    );
}

/// Wrapper to move a main-thread-only object into a closure that is only
/// ever run on the main queue.
struct MainOnly<T>(T);
unsafe impl<T> Send for MainOnly<T> {}
impl<T> MainOnly<T> {
    fn get(&self) -> &T {
        &self.0
    }
}

fn abs_url(path: &str) -> Retained<NSURL> {
    let abs = std::path::absolute(path).unwrap();
    NSURL::fileURLWithPath(&NSString::from_str(abs.to_str().unwrap()))
}

fn check(err: *mut NSError, what: &str) {
    if let Some(e) = unsafe { err.as_ref() } {
        eprintln!("[portal] {what} failed: {}", e.localizedDescription());
        std::process::exit(1);
    }
}

/// One exec through the agent; returns its stdout.
fn exec_once(agent: &mut std::fs::File) -> String {
    agent.write_all(b"X").unwrap();
    let mut len = [0u8; 4];
    agent.read_exact(&mut len).unwrap();
    let mut out = vec![0u8; u32::from_le_bytes(len) as usize];
    agent.read_exact(&mut out).unwrap();
    String::from_utf8_lossy(&out).trim().to_string()
}

/// Main queue: pause the VM, then write its memory state to `state`.
fn pause_and_save(vm: Retained<VZVirtualMachine>, state: String) {
    let t_pause = Instant::now();
    let vm2 = vm.clone();
    let paused = RcBlock::new(move |err: *mut NSError| {
        check(err, "pause");
        eprintln!("[portal] pause took {:?}", t_pause.elapsed());
        let t_save = Instant::now();
        let state2 = state.clone();
        let saved = RcBlock::new(move |err: *mut NSError| {
            check(err, "save");
            let size = std::fs::metadata(&state2).map(|m| m.len()).unwrap_or(0);
            eprintln!(
                "[portal] save took {:?}, state file {:.1} MB",
                t_save.elapsed(),
                size as f64 / 1e6
            );
            std::process::exit(0);
        });
        unsafe { vm2.saveMachineStateToURL_completionHandler(&abs_url(&state), &saved) };
    });
    unsafe { vm.pauseWithCompletionHandler(&paused) };
}

/// Runs on a worker thread once the guest agent has connected.
fn bench(fd: RawFd, t0: Instant) -> ! {
    eprintln!("[portal] exec-ready (agent connected over vsock) at {:?}", t0.elapsed());
    let mut agent = unsafe { std::fs::File::from_raw_fd(fd) };

    let mut pings = Vec::new();
    let mut echo = [0u8; 8];
    for i in 0u64..2000 {
        let t = Instant::now();
        agent.write_all(b"P").unwrap();
        agent.write_all(&i.to_le_bytes()).unwrap();
        agent.read_exact(&mut echo).unwrap();
        assert_eq!(echo, i.to_le_bytes());
        pings.push(t.elapsed());
    }
    stats("vsock round-trip", pings);

    let mut execs = Vec::new();
    let mut last = Vec::new();
    for _ in 0..300 {
        let t = Instant::now();
        agent.write_all(b"X").unwrap();
        let mut len = [0u8; 4];
        agent.read_exact(&mut len).unwrap();
        last = vec![0u8; u32::from_le_bytes(len) as usize];
        agent.read_exact(&mut last).unwrap();
        execs.push(t.elapsed());
    }
    stats("exec round-trip (fork+exec+collect stdout)", execs);
    eprintln!("[portal] last exec output: {}", String::from_utf8_lossy(&last).trim());

    agent.write_all(b"Q").ok();
    std::process::exit(0);
}

/// `args[0]` is a placeholder; the rest follows `portal spike`.
pub fn run(args: Vec<String>) {
    if args.get(1).map(String::as_str) == Some("disk") && args.len() >= 5 {
        // portal disk <disk.raw> <seed.iso> <efi-vars> [cpus] [mem_mb]
        let cpus = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(4);
        let mem = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(4096);
        super::disk::run(&args[2], &args[3], &args[4], cpus, mem);
    }
    if args.get(1).map(String::as_str) == Some("gui") && args.len() >= 6 {
        // portal gui <disk.raw> <seed.iso> <efi-vars> <out-dir>
        super::gui::run(&args[2], &args[3], &args[4], &args[5]);
    }
    if args.len() < 3 {
        eprintln!("usage: portal spike <kernel Image> <initramfs> [bench | pause | save <state> | restore <state>]");
        std::process::exit(2);
    }
    let cmdline = "console=hvc0 quiet";
    let mode = args.get(3).map(String::as_str).unwrap_or("bench").to_string();
    let state = args.get(4).cloned().unwrap_or_else(|| "target/guest/vm.state".into());
    let id_path = format!("{state}.id");

    let t0 = Instant::now();
    let (_guest_in_r, guest_in_w) = pipe();
    let (guest_out_r, guest_out_w) = pipe();
    let (tx, rx) = channel::<RawFd>();

    let (vm, _listener, _delegate) = unsafe {
        let boot =
            VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &file_url(&args[1]));
        boot.setInitialRamdiskURL(Some(&file_url(&args[2])));
        boot.setCommandLine(&NSString::from_str(cmdline));

        // Save/restore needs the same machine identifier on both sides.
        let platform = VZGenericPlatformConfiguration::new();
        if mode == "restore" {
            let bytes = std::fs::read(&id_path).expect("missing machine identifier file");
            let id = VZGenericMachineIdentifier::initWithDataRepresentation(
                VZGenericMachineIdentifier::alloc(),
                &NSData::with_bytes(&bytes),
            )
            .expect("bad machine identifier");
            platform.setMachineIdentifier(&id);
        } else if mode == "save" {
            std::fs::write(&id_path, platform.machineIdentifier().dataRepresentation().to_vec())
                .unwrap();
        }

        let attachment =
            VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                VZFileHandleSerialPortAttachment::alloc(),
                Some(&NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                    NSFileHandle::alloc(),
                    _guest_in_r,
                    true,
                )),
                Some(&NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                    NSFileHandle::alloc(),
                    guest_out_w,
                    true,
                )),
            );
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        let attachment: &VZSerialPortAttachment = &attachment;
        serial.setAttachment(Some(attachment));
        let serial: Retained<VZSerialPortConfiguration> = Retained::into_super(serial);

        let entropy: Retained<VZEntropyDeviceConfiguration> =
            Retained::into_super(VZVirtioEntropyDeviceConfiguration::new());
        let vsock: Retained<VZSocketDeviceConfiguration> =
            Retained::into_super(VZVirtioSocketDeviceConfiguration::new());

        let config = VZVirtualMachineConfiguration::new();
        let boot: &VZBootLoader = &boot;
        config.setBootLoader(Some(boot));
        let platform: &VZPlatformConfiguration = &platform;
        config.setPlatform(platform);
        config.setCPUCount(2);
        config.setMemorySize(512 * 1024 * 1024);
        config.setSerialPorts(&NSArray::from_retained_slice(&[serial]));
        config.setEntropyDevices(&NSArray::from_retained_slice(&[entropy]));
        config.setSocketDevices(&NSArray::from_retained_slice(&[vsock]));
        if let Err(e) = config.validateWithError() {
            eprintln!("invalid VM configuration: {}", e.localizedDescription());
            std::process::exit(1);
        }
        if mode != "bench" {
            if let Err(e) = config.validateSaveRestoreSupportWithError() {
                eprintln!("save/restore unsupported: {}", e.localizedDescription());
                std::process::exit(1);
            }
        }
        // Main-queue VM: all calls and callbacks happen on the main thread.
        let vm = VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config);

        // Listen for the guest agent before the guest boots.
        let device = vm.socketDevices().firstObject().expect("no socket device");
        let device = device
            .downcast::<VZVirtioSocketDevice>()
            .expect("socket device is not virtio");
        let delegate = ListenerDelegate::new(tx);
        let listener = VZVirtioSocketListener::new();
        listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        device.setSocketListener_forPort(&listener, AGENT_PORT);
        (vm, listener, delegate)
    };
    eprintln!("[portal] config+init {:?}", t0.elapsed());

    // Guest console -> our stderr (kernel and agent diagnostics).
    std::thread::spawn(move || {
        let mut out = unsafe { std::fs::File::from_raw_fd(guest_out_r) };
        let mut buf = [0u8; 4096];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 {
                break;
            }
            std::io::stderr().write_all(&buf[..n]).ok();
        }
    });

    let worker_mode = mode.clone();
    let worker_state = state.clone();
    let worker_vm = MainOnly(vm.clone());
    std::thread::spawn(move || {
        let fd = rx.recv().expect("listener dropped");
        match worker_mode.as_str() {
            "save" => {
                eprintln!("[portal] exec-ready at {:?}", t0.elapsed());
                let mut agent = unsafe { std::fs::File::from_raw_fd(fd) };
                eprintln!("[portal] before save: {}", exec_once(&mut agent));
                std::mem::forget(agent);
                DispatchQueue::main().exec_async(move || {
                    pause_and_save(worker_vm.get().clone(), worker_state);
                });
            }
            "pause" => {
                // Hot-pool question: how long from resume() to a served request?
                eprintln!("[portal] exec-ready at {:?}", t0.elapsed());
                let mut agent = unsafe { std::fs::File::from_raw_fd(fd) };
                eprintln!("[portal] before pause: {}", exec_once(&mut agent));
                let (mut pauses, mut callbacks, mut pings, mut execs) =
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                for i in 0u64..40 {
                    let (ptx, prx) = channel::<Duration>();
                    let v = MainOnly(worker_vm.get().clone());
                    let tp = Instant::now();
                    DispatchQueue::main().exec_async(move || {
                        let done = RcBlock::new(move |err: *mut NSError| {
                            check(err, "pause");
                            ptx.send(tp.elapsed()).ok();
                        });
                        unsafe { v.get().pauseWithCompletionHandler(&done) };
                    });
                    pauses.push(prx.recv().unwrap());
                    std::thread::sleep(Duration::from_millis(250));

                    let (rtx, rrx) = channel::<Duration>();
                    let v = MainOnly(worker_vm.get().clone());
                    let tr = Instant::now();
                    DispatchQueue::main().exec_async(move || {
                        let done = RcBlock::new(move |err: *mut NSError| {
                            check(err, "resume");
                            rtx.send(tr.elapsed()).ok();
                        });
                        unsafe { v.get().resumeWithCompletionHandler(&done) };
                    });
                    if i % 2 == 0 {
                        let mut echo = [0u8; 8];
                        agent.write_all(b"P").unwrap();
                        agent.write_all(&i.to_le_bytes()).unwrap();
                        agent.read_exact(&mut echo).unwrap();
                        pings.push(tr.elapsed());
                    } else {
                        exec_once(&mut agent);
                        execs.push(tr.elapsed());
                    }
                    callbacks.push(rrx.recv().unwrap());
                }
                stats("pause call -> callback", pauses);
                stats("resume call -> callback", callbacks);
                stats("resume call -> vsock echo served", pings);
                stats("resume call -> exec finished", execs);
                agent.write_all(b"Q").ok();
                std::process::exit(0);
            }
            "restore" => {
                eprintln!("[portal] restored VM exec-ready at {:?}", t0.elapsed());
                let mut agent = unsafe { std::fs::File::from_raw_fd(fd) };
                eprintln!("[portal] after restore: {}", exec_once(&mut agent));
                agent.write_all(b"Q").ok();
                std::process::exit(0);
            }
            _ => bench(fd, t0),
        }
    });

    if mode == "restore" {
        let vm2 = vm.clone();
        let restored = RcBlock::new(move |err: *mut NSError| {
            check(err, "restore");
            eprintln!("[portal] restore callback at {:?}", t0.elapsed());
            let resumed = RcBlock::new(move |err: *mut NSError| {
                check(err, "resume");
                eprintln!("[portal] resume callback at {:?}", t0.elapsed());
            });
            unsafe { vm2.resumeWithCompletionHandler(&resumed) };
        });
        unsafe { vm.restoreMachineStateFromURL_completionHandler(&abs_url(&state), &restored) };
    } else {
        let handler = RcBlock::new(move |err: *mut NSError| {
            check(err, "start");
            eprintln!("[portal] start callback at {:?}", t0.elapsed());
        });
        unsafe { vm.startWithCompletionHandler(&handler) };
    }

    NSRunLoop::mainRunLoop().run();
    drop((vm, guest_in_w));
}

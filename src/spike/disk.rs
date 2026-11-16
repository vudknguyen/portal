//! Spike C host side: boot a full Linux distribution from a disk image with
//! EFI, a cloud-init seed disk and NAT networking. The guest console goes to
//! stdout; the process runs until killed.

use std::time::Instant;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_foundation::{NSArray, NSError, NSFileHandle, NSRunLoop, NSString, NSURL};
use objc2_virtualization::{
    VZBootLoader, VZDiskImageCachingMode, VZDiskImageStorageDeviceAttachment,
    VZDiskImageSynchronizationMode, VZEFIBootLoader, VZEFIVariableStore,
    VZEFIVariableStoreInitializationOptions, VZEntropyDeviceConfiguration,
    VZFileHandleSerialPortAttachment, VZNATNetworkDeviceAttachment,
    VZNetworkDeviceAttachment, VZNetworkDeviceConfiguration, VZSerialPortAttachment,
    VZSerialPortConfiguration, VZStorageDeviceAttachment, VZStorageDeviceConfiguration,
    VZVirtioBlockDeviceConfiguration, VZVirtioConsoleDeviceSerialPortConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioNetworkDeviceConfiguration, VZVirtualMachine,
    VZVirtualMachineConfiguration,
};

fn url(path: &str) -> Retained<NSURL> {
    let abs = std::path::absolute(path).unwrap();
    NSURL::fileURLWithPath(&NSString::from_str(abs.to_str().unwrap()))
}

pub fn fail(what: &str, e: &NSError) -> ! {
    eprintln!("[portal] {what}: {}", e.localizedDescription());
    std::process::exit(1);
}

unsafe fn block_device(path: &str, read_only: bool) -> Retained<VZStorageDeviceConfiguration> {
    // Cached + no fsync passthrough: the "ephemeral sandbox" disk setting.
    let attachment = unsafe {
        VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &url(path),
            read_only,
            VZDiskImageCachingMode::Cached,
            VZDiskImageSynchronizationMode::None,
        )
    }
    .unwrap_or_else(|e| fail(path, &e));
    let attachment: &VZStorageDeviceAttachment = &attachment;
    Retained::into_super(unsafe {
        VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            attachment,
        )
    })
}

/// EFI-booted Linux VM config: disk, seed disk, NAT network, console on stdout.
pub unsafe fn config(
    disk: &str,
    seed: &str,
    vars: &str,
    cpus: usize,
    mem_mb: u64,
) -> Retained<VZVirtualMachineConfiguration> {
    unsafe {
        let store = if std::path::Path::new(vars).exists() {
            VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &url(vars))
        } else {
            VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
                VZEFIVariableStore::alloc(),
                &url(vars),
                VZEFIVariableStoreInitializationOptions::empty(),
            )
            .unwrap_or_else(|e| fail("EFI variable store", &e))
        };
        let boot = VZEFIBootLoader::new();
        boot.setVariableStore(Some(&store));

        let attachment =
            VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                VZFileHandleSerialPortAttachment::alloc(),
                None,
                Some(&NSFileHandle::fileHandleWithStandardOutput()),
            );
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        let attachment: &VZSerialPortAttachment = &attachment;
        serial.setAttachment(Some(attachment));
        let serial: Retained<VZSerialPortConfiguration> = Retained::into_super(serial);

        let net = VZVirtioNetworkDeviceConfiguration::new();
        let nat = VZNATNetworkDeviceAttachment::new();
        let nat: &VZNetworkDeviceAttachment = &nat;
        net.setAttachment(Some(nat));
        let net: Retained<VZNetworkDeviceConfiguration> = Retained::into_super(net);

        let entropy: Retained<VZEntropyDeviceConfiguration> =
            Retained::into_super(VZVirtioEntropyDeviceConfiguration::new());

        let config = VZVirtualMachineConfiguration::new();
        let boot: &VZBootLoader = &boot;
        config.setBootLoader(Some(boot));
        config.setCPUCount(cpus);
        config.setMemorySize(mem_mb * 1024 * 1024);
        config.setSerialPorts(&NSArray::from_retained_slice(&[serial]));
        config.setNetworkDevices(&NSArray::from_retained_slice(&[net]));
        config.setEntropyDevices(&NSArray::from_retained_slice(&[entropy]));
        config.setStorageDevices(&NSArray::from_retained_slice(&[
            block_device(disk, false),
            block_device(seed, true),
        ]));
        config
    }
}

pub fn run(disk: &str, seed: &str, vars: &str, cpus: usize, mem_mb: u64) -> ! {
    let t0 = Instant::now();
    let vm = unsafe {
        let config = config(disk, seed, vars, cpus, mem_mb);
        if let Err(e) = config.validateWithError() {
            fail("invalid VM configuration", &e);
        }
        VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config)
    };

    let started = RcBlock::new(move |err: *mut NSError| {
        if let Some(e) = unsafe { err.as_ref() } {
            fail("start", e);
        }
        eprintln!("[portal] start callback at {:?}", t0.elapsed());
    });
    unsafe { vm.startWithCompletionHandler(&started) };
    NSRunLoop::mainRunLoop().run();
    drop(vm);
    std::process::exit(0);
}

//! Virtualization.framework setup for Linux sandboxes (direct kernel boot).

use std::os::fd::RawFd;
use std::sync::mpsc::Sender;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{NSArray, NSError, NSFileHandle, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_virtualization::{
    VZBootLoader, VZDirectoryShare, VZDirectorySharingDeviceConfiguration, VZSharedDirectory,
    VZSingleDirectoryShare, VZVirtioFileSystemDeviceConfiguration, VZDiskImageCachingMode, VZDiskImageStorageDeviceAttachment,
    VZDiskImageSynchronizationMode, VZEntropyDeviceConfiguration,
    VZFileHandleSerialPortAttachment, VZLinuxBootLoader, VZNATNetworkDeviceAttachment,
    VZNetworkDeviceAttachment, VZNetworkDeviceConfiguration, VZSerialPortAttachment,
    VZSerialPortConfiguration, VZSocketDeviceConfiguration, VZStorageDeviceAttachment,
    VZStorageDeviceConfiguration, VZVirtioBlockDeviceConfiguration,
    VZVirtioConsoleDeviceSerialPortConfiguration, VZVirtioNetworkDeviceConfiguration,
    VZVirtioEntropyDeviceConfiguration, VZVirtioSocketConnection, VZVirtioSocketDevice,
    VZVirtioSocketDeviceConfiguration, VZVirtioSocketListener, VZVirtioSocketListenerDelegate,
    VZVirtualMachine, VZVirtualMachineConfiguration, VZVirtualMachineDelegate,
};

/// Moves a main-thread-only object into closures that only touch it on the
/// main queue.
pub struct MainOnly<T>(pub T);
unsafe impl<T> Send for MainOnly<T> {}
unsafe impl<T> Sync for MainOnly<T> {}
impl<T> MainOnly<T> {
    pub fn get(&self) -> &T {
        &self.0
    }
}

define_class!(
    // Accepts the guest agent's "ready" connection and hands over its fd.
    #[unsafe(super(NSObject))]
    #[name = "PortalReadyListener"]
    #[ivars = Sender<RawFd>]
    struct ReadyDelegate;

    unsafe impl NSObjectProtocol for ReadyDelegate {}

    unsafe impl VZVirtioSocketListenerDelegate for ReadyDelegate {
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

define_class!(
    // A VM that stops takes its runner with it. The line goes to the daemon,
    // which is either waiting for "ready" or will see the runner exit.
    #[unsafe(super(NSObject))]
    #[name = "PortalStopDelegate"]
    struct StopDelegate;

    unsafe impl NSObjectProtocol for StopDelegate {}

    unsafe impl VZVirtualMachineDelegate for StopDelegate {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_stopped(&self, _vm: &VZVirtualMachine) {
            println!("err guest shut down; see its console log");
            std::process::exit(1);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn stopped_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            println!("err VM stopped: {}", error.localizedDescription());
            std::process::exit(1);
        }
    }
);

pub struct LinuxSpec<'a> {
    pub kernel: &'a str,
    pub initramfs: &'a str,
    pub cpus: usize,
    pub mem_mb: u64,
    /// Guest console output is written here.
    pub console: RawFd,
    /// Extra kernel command line words (the agent reads `portal.*` options).
    pub cmdline: &'a str,
    /// Writable raw disk image, seen by the guest as /dev/vda.
    pub disk: Option<&'a str>,
    /// Attach a NAT network device. Without it the guest has no network.
    pub nat: bool,
    /// Host folders to share: (tag, host path, read-only).
    pub shares: &'a [(String, String, bool)],
}

pub struct LinuxVm {
    pub vm: Retained<VZVirtualMachine>,
    pub socket: Retained<VZVirtioSocketDevice>,
    _listener: Retained<VZVirtioSocketListener>,
    _delegate: Retained<ReadyDelegate>,
    _stop: Retained<StopDelegate>,
}

fn file_url(path: &str) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(path))
}

/// Build (but do not start) a VM. Must be called on the main thread. The
/// guest agent's ready connection arrives on `ready`.
pub fn linux(spec: &LinuxSpec, ready: Sender<RawFd>) -> Result<LinuxVm, String> {
    unsafe {
        let boot =
            VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &file_url(spec.kernel));
        boot.setInitialRamdiskURL(Some(&file_url(spec.initramfs)));
        boot.setCommandLine(&NSString::from_str(&format!("console=hvc0 quiet {}", spec.cmdline)));

        let attachment =
            VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                VZFileHandleSerialPortAttachment::alloc(),
                None,
                Some(&NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                    NSFileHandle::alloc(),
                    spec.console,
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
        config.setCPUCount(spec.cpus);
        config.setMemorySize(spec.mem_mb * 1024 * 1024);
        config.setSerialPorts(&NSArray::from_retained_slice(&[serial]));
        config.setEntropyDevices(&NSArray::from_retained_slice(&[entropy]));
        config.setSocketDevices(&NSArray::from_retained_slice(&[vsock]));
        if let Some(disk) = spec.disk {
            // Sandbox disks are disposable: use the host page cache and do
            // not pass guest flushes through to the SSD.
            let attachment =
                VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                    VZDiskImageStorageDeviceAttachment::alloc(),
                    &file_url(disk),
                    false,
                    VZDiskImageCachingMode::Cached,
                    VZDiskImageSynchronizationMode::None,
                )
                .map_err(|e| format!("{disk}: {}", e.localizedDescription()))?;
            let attachment: &VZStorageDeviceAttachment = &attachment;
            let block: Retained<VZStorageDeviceConfiguration> = Retained::into_super(
                VZVirtioBlockDeviceConfiguration::initWithAttachment(
                    VZVirtioBlockDeviceConfiguration::alloc(),
                    attachment,
                ),
            );
            config.setStorageDevices(&NSArray::from_retained_slice(&[block]));
        }
        let mut shares = Vec::new();
        for (tag, host_path, read_only) in spec.shares {
            let directory = VZSharedDirectory::initWithURL_readOnly(
                VZSharedDirectory::alloc(),
                &file_url(host_path),
                *read_only,
            );
            let share = VZSingleDirectoryShare::initWithDirectory(VZSingleDirectoryShare::alloc(), &directory);
            let device = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                VZVirtioFileSystemDeviceConfiguration::alloc(),
                &NSString::from_str(tag),
            );
            let share: &VZDirectoryShare = &share;
            device.setShare(Some(share));
            let device: Retained<VZDirectorySharingDeviceConfiguration> = Retained::into_super(device);
            shares.push(device);
        }
        if !shares.is_empty() {
            config.setDirectorySharingDevices(&NSArray::from_retained_slice(&shares));
        }
        if spec.nat {
            let net = VZVirtioNetworkDeviceConfiguration::new();
            let nat = VZNATNetworkDeviceAttachment::new();
            let nat: &VZNetworkDeviceAttachment = &nat;
            net.setAttachment(Some(nat));
            let net: Retained<VZNetworkDeviceConfiguration> = Retained::into_super(net);
            config.setNetworkDevices(&NSArray::from_retained_slice(&[net]));
        }
        config
            .validateWithError()
            .map_err(|e| format!("invalid VM configuration: {}", e.localizedDescription()))?;

        let vm = VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config);
        let stop: Retained<StopDelegate> = msg_send![StopDelegate::alloc(), init];
        vm.setDelegate(Some(ProtocolObject::from_ref(&*stop)));
        let socket = vm
            .socketDevices()
            .firstObject()
            .and_then(|d| d.downcast::<VZVirtioSocketDevice>().ok())
            .ok_or("VM has no virtio socket device")?;
        let delegate: Retained<ReadyDelegate> = {
            let this = ReadyDelegate::alloc().set_ivars(ready);
            msg_send![super(this), init]
        };
        let listener = VZVirtioSocketListener::new();
        listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        socket.setSocketListener_forPort(&listener, portal_proto::READY_PORT);
        Ok(LinuxVm { vm, socket, _listener: listener, _delegate: delegate, _stop: stop })
    }
}

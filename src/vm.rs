//! Virtualization.framework setup for Linux sandboxes (direct kernel boot).

use std::os::fd::RawFd;
use std::sync::mpsc::Sender;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSError, NSFileHandle, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_virtualization::{
    VZBootLoader, VZDirectoryShare, VZDirectorySharingDeviceConfiguration, VZDiskImageCachingMode,
    VZDiskImageStorageDeviceAttachment, VZDiskImageSynchronizationMode, VZEntropyDeviceConfiguration,
    VZFileHandleNetworkDeviceAttachment, VZFileHandleSerialPortAttachment, VZLinuxBootLoader,
    VZLinuxRosettaAvailability, VZLinuxRosettaDirectoryShare, VZMACAddress, VZMemoryBalloonDeviceConfiguration,
    VZNATNetworkDeviceAttachment, VZNetworkDeviceAttachment, VZNetworkDeviceConfiguration, VZSerialPortAttachment,
    VZSerialPortConfiguration, VZSharedDirectory, VZSingleDirectoryShare, VZSocketDeviceConfiguration,
    VZStorageDeviceAttachment, VZStorageDeviceConfiguration, VZVirtioBlockDeviceConfiguration,
    VZVirtioConsoleDeviceSerialPortConfiguration, VZVirtioEntropyDeviceConfiguration,
    VZVirtioFileSystemDeviceConfiguration, VZVirtioNetworkDeviceConfiguration, VZVirtioSocketConnection,
    VZVirtioSocketDevice, VZVirtioSocketDeviceConfiguration, VZVirtioSocketListener, VZVirtioSocketListenerDelegate,
    VZVirtioTraditionalMemoryBalloonDevice, VZVirtioTraditionalMemoryBalloonDeviceConfiguration, VZVirtualMachine,
    VZVirtualMachineConfiguration, VZVirtualMachineDelegate,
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
    // Accepts guest-initiated vsock connections on one port (the agent's
    // "ready" link, or outbound proxy connections) and hands over their fds.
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
            eprintln!("[runner {}] the guest shut itself down", std::process::id());
            // The daemon that started this runner may be gone by now.
            let _ = std::io::Write::write_all(&mut std::io::stdout(), b"err guest shut down; see its console log\n");
            std::process::exit(1);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn stopped_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            eprintln!("[runner {}] VM stopped with an error: {}", std::process::id(), error.localizedDescription());
            let _ = std::io::Write::write_all(
                &mut std::io::stdout(),
                format!("err VM stopped: {}\n", error.localizedDescription()).as_bytes(),
            );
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
    /// Further, persistent disks (the guest sees them as vdb, vdc, ...).
    /// Unlike the root disk, guest flushes are passed through to the SSD.
    pub data: Vec<&'a str>,
    /// Attach a NAT network device. Without it the guest has no network.
    pub nat: bool,
    /// The NAT device's MAC address; a random one when not given.
    pub mac: Option<&'a str>,
    /// One end of a datagram socket carrying raw Ethernet frames: a network
    /// device on a private segment that Portal switches itself.
    pub l2: Vec<RawFd>,
    /// Host folders to share: (tag, host path, read-only).
    pub shares: &'a [(String, String, bool)],
    /// Share Rosetta (tag `rosetta`) so the guest can run x86-64 programs.
    pub rosetta: bool,
}

/// Whether this Mac can run x86-64 Linux programs, and if not, why.
pub fn rosetta() -> Result<(), String> {
    match unsafe { VZLinuxRosettaDirectoryShare::availability() } {
        VZLinuxRosettaAvailability::Installed => Ok(()),
        VZLinuxRosettaAvailability::NotInstalled => {
            Err("Rosetta is not installed; run: softwareupdate --install-rosetta --agree-to-license".into())
        }
        _ => Err("this Mac cannot run x86-64 programs (Rosetta needs Apple silicon)".into()),
    }
}

pub struct LinuxVm {
    /// Shrinks and grows the memory the guest may use; what the guest gives
    /// up goes back to macOS.
    pub balloon: Option<Retained<VZVirtioTraditionalMemoryBalloonDevice>>,
    _memory: Option<(Retained<VZVirtioSocketListener>, Retained<ReadyDelegate>)>,
    _proxy: Option<(Retained<VZVirtioSocketListener>, Retained<ReadyDelegate>)>,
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
/// guest agent's ready connection arrives on `ready`; if `proxy` is given, the
/// guest's outbound proxy connections arrive there; if `memory` is given, the
/// guest's memory-size requests arrive there.
pub fn linux(
    spec: &LinuxSpec,
    ready: Sender<RawFd>,
    proxy: Option<Sender<RawFd>>,
    memory: Option<Sender<RawFd>>,
) -> Result<LinuxVm, String> {
    unsafe {
        let boot = VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &file_url(spec.kernel));
        boot.setInitialRamdiskURL(Some(&file_url(spec.initramfs)));
        // The dummy network driver, when built in, would otherwise give
        // every VM a `dummy0` device it never asked for.
        // Expedited RCU: freezing a disk, and setting up or taking down a
        // namespace, wait for grace periods, of 10 to 20 ms each otherwise.
        boot.setCommandLine(&NSString::from_str(&format!(
            "console=hvc0 quiet dummy.numdummies=0 rcupdate.rcu_expedited=1 {}",
            spec.cmdline
        )));

        let attachment = VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
            VZFileHandleSerialPortAttachment::alloc(),
            None,
            Some(&NSFileHandle::initWithFileDescriptor_closeOnDealloc(NSFileHandle::alloc(), spec.console, true)),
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
        let balloon: Retained<VZMemoryBalloonDeviceConfiguration> =
            Retained::into_super(VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new());
        config.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[balloon]));
        // Sandbox root disks are disposable: use the host page cache and do
        // not pass guest flushes through to the SSD. Data disks are kept.
        let mut disks = Vec::new();
        let root = spec.disk.map(|disk| (disk, VZDiskImageSynchronizationMode::None));
        let data = spec.data.iter().map(|disk| (*disk, VZDiskImageSynchronizationMode::Fsync));
        for (disk, sync) in root.into_iter().chain(data) {
            let attachment =
                VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                    VZDiskImageStorageDeviceAttachment::alloc(),
                    &file_url(disk),
                    false,
                    VZDiskImageCachingMode::Cached,
                    sync,
                )
                .map_err(|e| format!("{disk}: {}", e.localizedDescription()))?;
            let attachment: &VZStorageDeviceAttachment = &attachment;
            let block: Retained<VZStorageDeviceConfiguration> =
                Retained::into_super(VZVirtioBlockDeviceConfiguration::initWithAttachment(
                    VZVirtioBlockDeviceConfiguration::alloc(),
                    attachment,
                ));
            disks.push(block);
        }
        if !disks.is_empty() {
            config.setStorageDevices(&NSArray::from_retained_slice(&disks));
        }
        let mut shares = Vec::new();
        for (tag, host_path, read_only) in spec.shares {
            let directory =
                VZSharedDirectory::initWithURL_readOnly(VZSharedDirectory::alloc(), &file_url(host_path), *read_only);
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
        if spec.rosetta {
            rosetta()?;
            let share = VZLinuxRosettaDirectoryShare::initWithError(VZLinuxRosettaDirectoryShare::alloc())
                .map_err(|e| format!("Rosetta: {}", e.localizedDescription()))?;
            let device = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                VZVirtioFileSystemDeviceConfiguration::alloc(),
                &NSString::from_str("rosetta"),
            );
            let share: &VZDirectoryShare = &share;
            device.setShare(Some(share));
            shares.push(Retained::into_super(device));
        }
        if !shares.is_empty() {
            config.setDirectorySharingDevices(&NSArray::from_retained_slice(&shares));
        }
        // Order matters to the guest: NAT is eth0 when present, the private
        // segment comes after it.
        let mut nets = Vec::new();
        if spec.nat {
            let net = VZVirtioNetworkDeviceConfiguration::new();
            let nat = VZNATNetworkDeviceAttachment::new();
            let nat: &VZNetworkDeviceAttachment = &nat;
            net.setAttachment(Some(nat));
            if let Some(mac) =
                spec.mac.and_then(|mac| VZMACAddress::initWithString(VZMACAddress::alloc(), &NSString::from_str(mac)))
            {
                net.setMACAddress(&mac);
            }
            nets.push(Retained::into_super(net));
        }
        for fd in spec.l2.iter().copied() {
            let net = VZVirtioNetworkDeviceConfiguration::new();
            let handle = NSFileHandle::initWithFileDescriptor_closeOnDealloc(NSFileHandle::alloc(), fd, true);
            let segment = VZFileHandleNetworkDeviceAttachment::initWithFileHandle(
                VZFileHandleNetworkDeviceAttachment::alloc(),
                &handle,
            );
            let segment: &VZNetworkDeviceAttachment = &segment;
            net.setAttachment(Some(segment));
            nets.push(Retained::into_super(net));
        }
        if !nets.is_empty() {
            let nets: Vec<Retained<VZNetworkDeviceConfiguration>> = nets;
            config.setNetworkDevices(&NSArray::from_retained_slice(&nets));
        }
        config.validateWithError().map_err(|e| format!("invalid VM configuration: {}", e.localizedDescription()))?;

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
        let balloon = vm
            .memoryBalloonDevices()
            .firstObject()
            .and_then(|d| d.downcast::<VZVirtioTraditionalMemoryBalloonDevice>().ok());
        let memory = memory.map(|tx| {
            let delegate: Retained<ReadyDelegate> = {
                let this = ReadyDelegate::alloc().set_ivars(tx);
                msg_send![super(this), init]
            };
            let listener = VZVirtioSocketListener::new();
            listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            socket.setSocketListener_forPort(&listener, portal_proto::MEMORY_PORT);
            (listener, delegate)
        });
        let proxy = proxy.map(|tx| {
            let delegate: Retained<ReadyDelegate> = {
                let this = ReadyDelegate::alloc().set_ivars(tx);
                msg_send![super(this), init]
            };
            let listener = VZVirtioSocketListener::new();
            listener.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            socket.setSocketListener_forPort(&listener, portal_proto::PROXY_PORT);
            (listener, delegate)
        });
        Ok(LinuxVm {
            balloon,
            _memory: memory,
            _proxy: proxy,
            vm,
            socket,
            _listener: listener,
            _delegate: delegate,
            _stop: stop,
        })
    }
}

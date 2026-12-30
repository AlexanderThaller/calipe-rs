//! macOS system access: Mach host statistics, libproc and the I/O Registry.

#![expect(
    unsafe_code,
    reason = "safe wrappers around Mach, libproc and IOKit; each unsafe block states its invariant"
)]

pub mod ioreport;
pub mod smc;

use std::{
    ffi::CStr,
    io,
    mem::{
        MaybeUninit,
        size_of,
    },
    os::fd::{
        AsRawFd,
        FromRawFd,
        OwnedFd,
    },
    ptr,
};

use core_foundation::{
    array::CFArray,
    base::{
        CFType,
        TCFType,
        kCFAllocatorDefault,
    },
    data::CFData,
    dictionary::{
        CFDictionary,
        CFMutableDictionaryRef,
    },
    number::CFNumber,
    string::{
        CFString,
        CFStringRef,
    },
    uuid::{
        CFUUID,
        CFUUIDBytes,
        CFUUIDCreateFromUUIDBytes,
        CFUUIDRef,
    },
};
use libc::{
    c_char,
    c_int,
    c_void,
    kern_return_t,
    mach_port_t,
};

pub use super::sysctl::{
    Mib,
    Plain,
    Uint,
    c_chars_as_bytes,
    cast_slice,
};

// SAFETY: repr(C) struct of integers.
unsafe impl Plain for libc::xsw_usage {}
// SAFETY: as above.
unsafe impl Plain for libc::ifmibdata {}

/// CPU states per CPU in `PROCESSOR_CPU_LOAD_INFO` (`CPU_STATE_MAX`).
pub const CPU_STATES: usize = 4;

/// `kIORegistryIterateRecursively`.
const ITERATE_RECURSIVELY: u32 = 1;

// The libc crate deprecates these two in favour of another crate.
unsafe extern "C" {
    fn mach_host_self() -> mach_port_t;
    static mach_task_self_: mach_port_t;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingServices(
        main_port: mach_port_t,
        matching: CFMutableDictionaryRef,
        existing: *mut mach_port_t,
    ) -> kern_return_t;
    fn IOIteratorNext(iterator: mach_port_t) -> mach_port_t;
    fn IOObjectRelease(object: mach_port_t) -> kern_return_t;
    fn IORegistryEntrySearchCFProperty(
        entry: mach_port_t,
        plane: *const c_char,
        key: CFStringRef,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
    fn IOCreatePlugInInterfaceForService(
        service: mach_port_t,
        plugin_type: CFUUIDRef,
        interface_type: CFUUIDRef,
        interface: *mut *mut *mut PlugInInterface,
        score: *mut i32,
    ) -> kern_return_t;
    fn IODestroyPlugInInterface(interface: *mut *mut PlugInInterface) -> kern_return_t;
}

/// The Mach host port. Every `mach_host_self` call adds a reference to the
/// port, so collectors get it once and keep it.
#[derive(Debug, Clone, Copy)]
pub struct Host(mach_port_t);

fn mach_result(what: &str, code: kern_return_t) -> io::Result<()> {
    if code == libc::KERN_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what}: Mach error {code:#x}")))
    }
}

impl Host {
    pub fn new() -> Self {
        // SAFETY: mach_host_self has no preconditions.
        Self(unsafe { mach_host_self() })
    }

    /// `HOST_VM_INFO64`, what `vm_stat(1)` reads. Fields that an older kernel
    /// doesn't know stay zero.
    pub fn vm_statistics(self) -> io::Result<libc::vm_statistics64> {
        // SAFETY: a struct of integers; all-zero bytes are valid.
        let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `stats` has room for `count` integers.
        let code = unsafe {
            libc::host_statistics64(
                self.0,
                libc::HOST_VM_INFO64,
                (&raw mut stats).cast(),
                &raw mut count,
            )
        };
        mach_result("host_statistics64(HOST_VM_INFO64)", code)?;
        Ok(stats)
    }

    /// Ticks per CPU in `CPU_STATE_*` order (user, system, idle, nice), 32
    /// bits wide.
    pub fn cpu_ticks(self) -> io::Result<Vec<[u32; CPU_STATES]>> {
        let mut cpus = 0;
        let mut info: libc::processor_info_array_t = ptr::null_mut();
        let mut count = 0;
        // SAFETY: all out pointers are valid for writes.
        let code = unsafe {
            libc::host_processor_info(
                self.0,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &raw mut cpus,
                &raw mut info,
                &raw mut count,
            )
        };
        mach_result("host_processor_info", code)?;
        let len = count as usize;
        // SAFETY: on success the kernel mapped `count` integers at `info`.
        let values = unsafe { std::slice::from_raw_parts(info, len) };
        let ticks = values
            .as_chunks::<CPU_STATES>()
            .0
            .iter()
            .map(|cpu| cpu.map(i32::cast_unsigned))
            .collect();
        // SAFETY: the task port is initialized before main and never changes.
        let task = unsafe { mach_task_self_ };
        // SAFETY: `info` is ours to free and no longer borrowed.
        unsafe { libc::vm_deallocate(task, info as usize, len * size_of::<c_int>()) };
        Ok(ticks)
    }
}

/// A NUL-terminated C `char` array (or a full one without NUL) as a string.
pub fn c_string(chars: &[c_char]) -> String {
    let bytes = c_chars_as_bytes(chars);
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

/// CPU, memory and thread totals of a process (`PROC_PIDTASKINFO`). `EPERM`
/// for other users' processes without root, `ESRCH` if it is gone (or a
/// zombie).
pub fn task_info(pid: c_int) -> io::Result<libc::proc_taskinfo> {
    let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = size_of::<libc::proc_taskinfo>();
    // SAFETY: `info` is valid for `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            c_int::try_from(size).map_err(io::Error::other)?,
        )
    };
    if n <= 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(n) != Ok(size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("PROC_PIDTASKINFO returned {n} bytes, expected {size}"),
        ));
    }
    // SAFETY: the kernel filled the whole struct.
    Ok(unsafe { info.assume_init() })
}

/// Bytes a process read from and wrote to storage; `None` without access.
pub fn disk_io(pid: c_int) -> Option<(u64, u64)> {
    let mut usage = MaybeUninit::<libc::rusage_info_v2>::uninit();
    // SAFETY: `usage` is the buffer type of the V2 flavor. The parameter is
    // declared as `rusage_info_t *` but takes the struct's address.
    let code =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, usage.as_mut_ptr().cast()) };
    if code != 0 {
        return None;
    }
    // SAFETY: filled by the successful call.
    let usage = unsafe { usage.assume_init() };
    Some((usage.ri_diskio_bytesread, usage.ri_diskio_byteswritten))
}

/// Number of open descriptors; `None` without access.
pub fn open_fds(pid: c_int) -> Option<u64> {
    let entry = size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer only queries the size.
    let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    // The size is that of the whole descriptor table (plus some slack), so
    // the entries have to be read to count the open ones.
    let mut capacity = usize::try_from(size).ok().filter(|&n| n > 0)? / entry + 32;
    loop {
        let mut buf: Vec<libc::proc_fdinfo> = Vec::with_capacity(capacity);
        let bytes = c_int::try_from(capacity * entry).ok()?;
        // SAFETY: `buf` has room for `bytes` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                buf.as_mut_ptr().cast(),
                bytes,
            )
        };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)? / entry;
        if n < capacity {
            return Some(n as u64);
        }
        // Possibly truncated: the process opened more in between.
        capacity *= 2;
    }
}

/// Path of a process's executable. Works for every user's processes.
pub fn executable_path(pid: c_int) -> Option<String> {
    /// `PROC_PIDPATHINFO_MAXSIZE`.
    const MAX: u32 = 4 * 1024;
    let mut buf = [0u8; MAX as usize];
    // SAFETY: `buf` is valid for `MAX` bytes.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), MAX) };
    let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
    Some(String::from_utf8_lossy(buf.get(..n)?).into_owned())
}

/// Seconds per Mach absolute time unit, the unit of [`task_info`]'s times.
pub fn mach_tick_seconds() -> io::Result<f64> {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> kern_return_t;
    }
    let mut base = Timebase { numer: 0, denom: 0 };
    // SAFETY: `base` is valid for writes.
    mach_result("mach_timebase_info", unsafe {
        mach_timebase_info(&raw mut base)
    })?;
    if base.numer == 0 || base.denom == 0 {
        return Err(io::Error::other("mach_timebase_info returned zero"));
    }
    Ok(f64::from(base.numer) / f64::from(base.denom) / 1e9)
}

pub fn self_rss_bytes() -> io::Result<u64> {
    let pid = c_int::try_from(std::process::id()).map_err(io::Error::other)?;
    Ok(task_info(pid)?.pti_resident_size)
}

/// `struct ifmediareq` (`net/if.h`, 4-byte packed).
#[repr(C, packed(4))]
struct IfMediaReq {
    name: [c_char; libc::IFNAMSIZ],
    current: c_int,
    mask: c_int,
    status: c_int,
    active: c_int,
    count: c_int,
    ulist: *mut c_int,
}

/// `SIOCGIFXMEDIA`: `_IOWR('i', 72, struct ifmediareq)`.
const SIOCGIFXMEDIA: libc::c_ulong = 0xc02c_6948;
/// `ifm_status` is valid.
const IFM_AVALID: c_int = 1;
/// The interface has a link.
const IFM_ACTIVE: c_int = 2;

/// Asks interfaces for their link status, as ifconfig(8) does.
#[derive(Debug)]
pub struct MediaSocket(OwnedFd);

impl MediaSocket {
    pub fn new() -> io::Result<Self> {
        // SAFETY: socket has no preconditions.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor nobody else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Whether the interface has a link; `None` if it doesn't report one
    /// (loopback, tunnels).
    pub fn link_up(&self, interface: &[c_char; libc::IFNAMSIZ]) -> Option<bool> {
        let mut req = IfMediaReq {
            name: *interface,
            current: 0,
            mask: 0,
            status: 0,
            active: 0,
            count: 0,
            ulist: ptr::null_mut(),
        };
        // SAFETY: `req` is the structure this request expects; with a count
        // of 0 the kernel doesn't write to `ulist`.
        let rc = unsafe { libc::ioctl(self.0.as_raw_fd(), SIOCGIFXMEDIA, &raw mut req) };
        let status = req.status;
        (rc == 0 && status & IFM_AVALID != 0).then_some(status & IFM_ACTIVE != 0)
    }
}

/// An I/O Kit object, released on drop.
struct IoObject(mach_port_t);

impl IoObject {
    /// `None` for `IO_OBJECT_NULL`.
    fn new(object: mach_port_t) -> Option<Self> {
        (object != 0).then_some(Self(object))
    }

    /// Finds property `key` on this object or, depth first, below it in the
    /// service plane.
    fn search(&self, key: &str) -> Option<CFType> {
        self.property(key, ITERATE_RECURSIVELY)
    }

    /// Property `key` of this object itself.
    fn own_property(&self, key: &str) -> Option<CFType> {
        self.property(key, 0)
    }

    fn property(&self, key: &str, options: u32) -> Option<CFType> {
        let key = CFString::new(key);
        // SAFETY: valid object, NUL-terminated plane name and live key.
        let value = unsafe {
            IORegistryEntrySearchCFProperty(
                self.0,
                c"IOService".as_ptr(),
                key.as_concrete_TypeRef(),
                kCFAllocatorDefault,
                options,
            )
        };
        if value.is_null() {
            return None;
        }
        // SAFETY: a non-null result is a CF object we own a reference to.
        Some(unsafe { CFType::wrap_under_create_rule(value) })
    }
}

impl Drop for IoObject {
    fn drop(&mut self) {
        // SAFETY: we own one reference to the object.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// Every registered service of a class (or a subclass of it).
fn services(class: &CStr) -> io::Result<impl Iterator<Item = IoObject>> {
    // SAFETY: the class name is NUL-terminated.
    let matching = unsafe { IOServiceMatching(class.as_ptr()) };
    if matching.is_null() {
        return Err(io::Error::other("IOServiceMatching failed"));
    }
    let mut iterator = 0;
    // SAFETY: consumes the reference to `matching`; port 0 is the default
    // main port; `iterator` is valid for writes.
    let code = unsafe { IOServiceGetMatchingServices(0, matching, &raw mut iterator) };
    mach_result("IOServiceGetMatchingServices", code)?;
    let iterator = IoObject::new(iterator);
    Ok(std::iter::from_fn(move || {
        // SAFETY: a valid iterator; each returned object is owned by us.
        IoObject::new(unsafe { IOIteratorNext(iterator.as_ref()?.0) })
    }))
}

/// One `IOBlockStorageDriver`: a physical disk or an attached disk image.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockDevice {
    /// BSD name of the whole disk, e.g. `disk0`.
    pub name: String,
    /// The driver's `Statistics`, e.g. `Bytes (Read)`.
    pub statistics: Vec<(String, u64)>,
}

impl BlockDevice {
    pub fn statistic(&self, name: &str) -> Option<u64> {
        self.statistics
            .iter()
            .find(|(key, _)| key == name)
            .map(|&(_, value)| value)
    }
}

/// Every block storage driver with a BSD disk, what iostat(8) reads.
pub fn block_devices() -> io::Result<Vec<BlockDevice>> {
    let mut out = Vec::new();
    for driver in services(c"IOBlockStorageDriver")? {
        // The driver's first descendant with a BSD name is the IOMedia of
        // the whole disk. Drives without medium have none.
        let Some(name) = driver
            .search("BSD Name")
            .and_then(|v| v.downcast::<CFString>())
        else {
            continue;
        };
        let Some(statistics) = driver
            .search("Statistics")
            .and_then(|v| v.downcast::<CFDictionary>())
        else {
            continue;
        };
        let (keys, values) = statistics.get_keys_and_values();
        let statistics = keys
            .into_iter()
            .zip(values)
            .filter_map(|(key, value)| {
                // SAFETY: keys and values of a registry dictionary are CF
                // objects, alive as long as `statistics`.
                let key = unsafe { CFType::wrap_under_get_rule(key) };
                // SAFETY: as above.
                let value = unsafe { CFType::wrap_under_get_rule(value) };
                let value = value.downcast::<CFNumber>()?.to_i64()?;
                Some((
                    key.downcast::<CFString>()?.to_string(),
                    u64::try_from(value).ok()?,
                ))
            })
            .collect();
        out.push(BlockDevice {
            name: name.to_string(),
            statistics,
        });
    }
    Ok(out)
}

/// The COM-style head of every plug-in interface (`IUNKNOWN_C_GUTS`).
#[repr(C)]
struct Unknown {
    reserved: *mut c_void,
    query_interface: unsafe extern "C" fn(*mut c_void, CFUUIDBytes, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "C" fn(*mut c_void) -> u32,
    release: unsafe extern "C" fn(*mut c_void) -> u32,
}

/// `IOCFPlugInInterface` (`IOKit/IOCFPlugIn.h`), only the part used here.
#[repr(C)]
struct PlugInInterface {
    unknown: Unknown,
}

/// `IONVMeSMARTInterface` (`IOKit/storage/nvme/NVMeSMARTLibExternal.h`)
/// without the functions after the ones used here.
#[repr(C)]
struct NvmeSmartInterface {
    unknown: Unknown,
    version: u16,
    revision: u16,
    /// Fills an `NVMeSMARTData`: the 512-byte log page 02h.
    smart_read_data: unsafe extern "C" fn(*mut c_void, *mut [u8; 512]) -> kern_return_t,
    /// Fills a 4 KiB buffer; namespace 0 is the controller.
    get_identify_data: unsafe extern "C" fn(*mut c_void, *mut [u8; 4096], u32) -> kern_return_t,
}

/// `kIONVMeSMARTUserClientTypeID`.
const NVME_SMART_CLIENT: [u8; 16] = 0xaa0f_a6f9_c2d6_457f_b10b_59a1_3253_292f_u128.to_be_bytes();
/// `kIONVMeSMARTInterfaceID`.
const NVME_SMART_INTERFACE: [u8; 16] = 0xccd1_db19_fd9a_4daf_bf95_1245_4b23_0ab6_u128.to_be_bytes();
/// `kIOCFPlugInInterfaceID`.
const PLUG_IN_INTERFACE: [u8; 16] = 0xc244_e858_109c_11d4_91d4_0050_e4c6_426f_u128.to_be_bytes();

fn uuid(b: [u8; 16]) -> CFUUIDBytes {
    CFUUIDBytes {
        byte0: b[0],
        byte1: b[1],
        byte2: b[2],
        byte3: b[3],
        byte4: b[4],
        byte5: b[5],
        byte6: b[6],
        byte7: b[7],
        byte8: b[8],
        byte9: b[9],
        byte10: b[10],
        byte11: b[11],
        byte12: b[12],
        byte13: b[13],
        byte14: b[14],
        byte15: b[15],
    }
}

fn cf_uuid(bytes: [u8; 16]) -> CFUUID {
    // SAFETY: the default allocator; no other preconditions.
    let object = unsafe { CFUUIDCreateFromUUIDBytes(kCFAllocatorDefault, uuid(bytes)) };
    // SAFETY: a new object, which we own.
    unsafe { CFUUID::wrap_under_create_rule(object) }
}

/// The disks that offer NVMe SMART data, by BSD name.
fn nvme_smart_services() -> io::Result<impl Iterator<Item = (String, IoObject)>> {
    Ok(services(c"IOBlockStorageDevice")?.filter_map(|device| {
        device.own_property("NVMe SMART Capable")?;
        let name = device.search("BSD Name")?.downcast::<CFString>()?;
        Some((name.to_string(), device))
    }))
}

/// BSD names (`disk0`) of the disks that offer NVMe SMART data.
pub fn nvme_smart_disks() -> io::Result<Vec<String>> {
    Ok(nvme_smart_services()?.map(|(name, _)| name).collect())
}

/// `kIOReturnNoResources`: the disk already has a SMART connection.
const NO_RESOURCES: kern_return_t = 0xe000_02be_u32.cast_signed();

/// Apple's NVMe SMART library, opened for one disk. Works without root. The
/// driver allows one connection per disk, so don't keep it.
pub struct NvmeSmart {
    smart: ptr::NonNull<*mut NvmeSmartInterface>,
    /// Owns the connection to the driver that `smart` uses.
    _plugin: PlugIn,
}

/// A plug-in, destroyed on drop.
struct PlugIn(ptr::NonNull<*mut PlugInInterface>);

impl Drop for PlugIn {
    fn drop(&mut self) {
        // SAFETY: we own the plug-in and don't use it afterwards.
        unsafe { IODestroyPlugInInterface(self.0.as_ptr()) };
    }
}

// SAFETY: the interface isn't tied to the thread that created it, and is only
// used through this one owner.
unsafe impl Send for NvmeSmart {}

/// The function table behind a plug-in interface pointer.
///
/// # Safety
///
/// `interface` must point to a live interface with the layout `T`.
unsafe fn function_table<'a, T>(interface: *mut *mut T) -> &'a T {
    // SAFETY: a live interface points to its function table.
    let table = unsafe { *interface };
    // SAFETY: the table lives as long as the interface.
    unsafe { &*table }
}

impl NvmeSmart {
    pub fn open(disk: &str) -> io::Result<Self> {
        let (_, device) = nvme_smart_services()?
            .find(|(name, _)| name == disk)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such NVMe disk"))?;
        let client = cf_uuid(NVME_SMART_CLIENT);
        let interface = cf_uuid(PLUG_IN_INTERFACE);
        let mut plugin: *mut *mut PlugInInterface = ptr::null_mut();
        let mut score = 0;
        // SAFETY: valid service and UUIDs; the out pointers are valid for
        // writes.
        let code = unsafe {
            IOCreatePlugInInterfaceForService(
                device.0,
                client.as_concrete_TypeRef(),
                interface.as_concrete_TypeRef(),
                &raw mut plugin,
                &raw mut score,
            )
        };
        if code == NO_RESOURCES {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "another program is reading its SMART data",
            ));
        }
        mach_result("IOCreatePlugInInterfaceForService", code)?;
        let plugin = PlugIn(
            ptr::NonNull::new(plugin)
                .ok_or_else(|| io::Error::other("the NVMe SMART plug-in has no interface"))?,
        );
        let mut smart: *mut c_void = ptr::null_mut();
        // SAFETY: a live interface of this type.
        let functions = unsafe { function_table(plugin.0.as_ptr()) };
        // SAFETY: the first argument is always the interface itself; `smart`
        // is valid for writes.
        let result = unsafe {
            (functions.unknown.query_interface)(
                plugin.0.as_ptr().cast(),
                uuid(NVME_SMART_INTERFACE),
                &raw mut smart,
            )
        };
        match ptr::NonNull::new(smart.cast()) {
            Some(smart) if result == 0 => Ok(Self {
                smart,
                _plugin: plugin,
            }),
            _ => Err(io::Error::other(format!(
                "no NVMe SMART interface (error {result:#x})"
            ))),
        }
    }

    /// IDENTIFY CONTROLLER data.
    pub fn identify_controller(&self, buf: &mut [u8; 4096]) -> io::Result<()> {
        let this = self.smart.as_ptr();
        // SAFETY: a live interface of this type.
        let functions = unsafe { function_table(this) };
        // SAFETY: a live interface and a buffer of the size of the
        // controller data structure.
        let code = unsafe { (functions.get_identify_data)(this.cast(), buf, 0) };
        mach_result("GetIdentifyData", code)
    }

    /// The SMART / Health Information log page.
    pub fn health_log(&self, buf: &mut [u8; 512]) -> io::Result<()> {
        let this = self.smart.as_ptr();
        // SAFETY: a live interface of this type.
        let functions = unsafe { function_table(this) };
        // SAFETY: a live interface and a buffer of the size of the log page.
        let code = unsafe { (functions.smart_read_data)(this.cast(), buf) };
        mach_result("SMARTReadData", code)
    }
}

impl Drop for NvmeSmart {
    fn drop(&mut self) {
        let this = self.smart.as_ptr();
        // SAFETY: a live interface of this type.
        let functions = unsafe { function_table(this) };
        // SAFETY: we own one reference and don't use it afterwards.
        unsafe { (functions.unknown.release)(this.cast()) };
    }
}

/// The temperature sensors behind the private `IOHIDEventSystemClient`
/// functions of `IOKit`. There is no public interface. The functions are looked
/// up at run time, so that a release without them only breaks this.
pub struct TemperatureSensors {
    /// The services belong to it.
    #[expect(dead_code, reason = "kept alive for the services")]
    client: CFType,
    sensors: Vec<(String, CFType)>,
    copy_event: CopyEvent,
    float_value: FloatValue,
}

type CopyEvent = unsafe extern "C" fn(*const c_void, i64, i32, i64) -> *const c_void;
type FloatValue = unsafe extern "C" fn(*const c_void, i32) -> f64;

// SAFETY: the services aren't tied to the thread that created them, and are
// only used through this one owner.
unsafe impl Send for TemperatureSensors {}

fn missing_symbol(name: &CStr) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("this macOS release has no {}", name.to_string_lossy()),
    )
}

fn private_symbol(name: &CStr) -> io::Result<ptr::NonNull<c_void>> {
    // SAFETY: NUL-terminated name.
    ptr::NonNull::new(unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) })
        .ok_or_else(|| missing_symbol(name))
}

/// `kIOHIDEventTypeTemperature`.
const HID_TEMPERATURE: i64 = 15;
/// `IOHIDEventFieldBase(kIOHIDEventTypeTemperature)`: the value in Celsius.
const HID_TEMPERATURE_LEVEL: i32 = 15 << 16;

impl TemperatureSensors {
    /// Finds the sensors whose name `wanted` accepts.
    pub fn new(wanted: impl Fn(&str) -> bool) -> io::Result<Self> {
        type Create = unsafe extern "C" fn(*const c_void) -> *const c_void;
        type SetMatching = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;
        type CopyServices = unsafe extern "C" fn(*const c_void) -> *const c_void;
        type CopyProperty = unsafe extern "C" fn(*const c_void, CFStringRef) -> *const c_void;

        // SAFETY: the signatures IOKit has used since the functions
        // appeared; none is in a public header.
        let create: Create =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDEventSystemClientCreate")?) };
        // SAFETY: as above.
        let set_matching: SetMatching =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDEventSystemClientSetMatching")?) };
        // SAFETY: as above.
        let copy_services: CopyServices =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDEventSystemClientCopyServices")?) };
        // SAFETY: as above.
        let copy_property: CopyProperty =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDServiceClientCopyProperty")?) };
        // SAFETY: as above.
        let copy_event: CopyEvent =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDServiceClientCopyEvent")?) };
        // SAFETY: as above.
        let float_value: FloatValue =
            unsafe { std::mem::transmute(private_symbol(c"IOHIDEventGetFloatValue")?) };

        // SAFETY: a null allocator is the default one.
        let client = unsafe { create(ptr::null()) };
        if client.is_null() {
            return Err(io::Error::other("IOHIDEventSystemClientCreate failed"));
        }
        // SAFETY: a new CF object, which we own.
        let client = unsafe { CFType::wrap_under_create_rule(client) };
        // Apple's vendor usage page, temperature sensor.
        let matching = CFDictionary::from_CFType_pairs(&[
            (
                CFString::from_static_string("PrimaryUsagePage"),
                CFNumber::from(0xff00_i32),
            ),
            (
                CFString::from_static_string("PrimaryUsage"),
                CFNumber::from(5_i32),
            ),
        ]);
        // SAFETY: live client and dictionary.
        unsafe { set_matching(client.as_CFTypeRef(), matching.as_CFTypeRef()) };
        // SAFETY: live client.
        let services = unsafe { copy_services(client.as_CFTypeRef()) };
        let mut sensors = Vec::new();
        if !services.is_null() {
            // SAFETY: a CFArray of CF objects, which we own.
            let services: CFArray<CFType> =
                unsafe { CFArray::wrap_under_create_rule(services.cast()) };
            let key = CFString::from_static_string("Product");
            for service in &services {
                // SAFETY: live service and key.
                let name =
                    unsafe { copy_property(service.as_CFTypeRef(), key.as_concrete_TypeRef()) };
                if name.is_null() {
                    continue;
                }
                // SAFETY: a CF object, which we own.
                let name = unsafe { CFType::wrap_under_create_rule(name) };
                let Some(name) = name.downcast::<CFString>().map(|n| n.to_string()) else {
                    continue;
                };
                if wanted(&name) {
                    sensors.push((name, service.clone()));
                }
            }
        }
        Ok(Self {
            client,
            sensors,
            copy_event,
            float_value,
        })
    }

    /// Names and current values in degrees Celsius. Sensors that don't answer
    /// are left out.
    pub fn read(&self) -> Vec<(&str, f64)> {
        self.sensors
            .iter()
            .filter_map(|(name, service)| {
                // SAFETY: live service.
                let event =
                    unsafe { (self.copy_event)(service.as_CFTypeRef(), HID_TEMPERATURE, 0, 0) };
                if event.is_null() {
                    return None;
                }
                // SAFETY: a CF object, which we own.
                let event = unsafe { CFType::wrap_under_create_rule(event) };
                // SAFETY: a live temperature event has this field.
                let value =
                    unsafe { (self.float_value)(event.as_CFTypeRef(), HID_TEMPERATURE_LEVEL) };
                Some((name.as_str(), value))
            })
            .collect()
    }
}

/// Property `key` of the power manager's device tree node, where Apple silicon
/// keeps its performance state tables. The node's name differs between chips.
pub fn power_manager_data(key: &str) -> io::Result<Option<Vec<u8>>> {
    Ok(services(c"AppleARMIODevice")?
        .find_map(|device| device.own_property(key)?.downcast::<CFData>())
        .map(|data| data.bytes().to_vec()))
}

/// Memory the GPU driver has in use (`IOAccelerator`'s statistics); `None` if
/// there is no GPU that reports it.
pub fn gpu_memory_used() -> io::Result<Option<u64>> {
    for gpu in services(c"IOAccelerator")? {
        let Some(statistics) = gpu
            .own_property("PerformanceStatistics")
            .and_then(|v| v.downcast::<CFDictionary>())
        else {
            continue;
        };
        let key = CFString::from_static_string("In use system memory");
        let Some(value) = statistics.find(key.as_CFTypeRef()) else {
            continue;
        };
        // SAFETY: a live CF object, owned by the dictionary.
        let value = unsafe { CFType::wrap_under_get_rule(*value) };
        return Ok(value
            .downcast::<CFNumber>()
            .and_then(|n| n.to_i64())
            .and_then(|n| u64::try_from(n).ok()));
    }
    Ok(None)
}

/// The thermal pressure level, a public notification
/// (`libkern/OSThermalNotification.h`).
pub struct ThermalPressure(c_int);

impl ThermalPressure {
    pub fn new() -> io::Result<Self> {
        let mut token = 0;
        // SAFETY: NUL-terminated name; `token` is valid for writes.
        let status = unsafe {
            notify_register_check(
                c"com.apple.system.thermalpressurelevel".as_ptr(),
                &raw mut token,
            )
        };
        if status == 0 {
            Ok(Self(token))
        } else {
            Err(io::Error::other(format!(
                "notify_register_check: error {status}"
            )))
        }
    }

    /// 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping.
    pub fn level(&self) -> io::Result<u64> {
        let mut level = 0;
        // SAFETY: a registered token; `level` is valid for writes.
        let status = unsafe { notify_get_state(self.0, &raw mut level) };
        if status == 0 {
            Ok(level)
        } else {
            Err(io::Error::other(format!(
                "notify_get_state: error {status}"
            )))
        }
    }
}

impl Drop for ThermalPressure {
    fn drop(&mut self) {
        // SAFETY: we own the token.
        unsafe { notify_cancel(self.0) };
    }
}

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    fn notify_cancel(token: c_int) -> u32;
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

    #[test]
    fn struct_sizes_match_the_headers() {
        // sizeof from the macOS 27 SDK.
        assert_eq!(size_of::<libc::ifmibdata>(), 180);
        assert_eq!(size_of::<IfMediaReq>(), 44);
        assert_eq!(size_of::<libc::proc_fdinfo>(), 8);
        assert_eq!(size_of::<libc::proc_taskinfo>(), 96);
        assert_eq!(offset_of!(NvmeSmartInterface, smart_read_data), 40);
        assert_eq!(offset_of!(NvmeSmartInterface, get_identify_data), 48);
    }

    #[test]
    fn reads_own_process() {
        let pid = c_int::try_from(std::process::id()).unwrap();
        let info = task_info(pid).unwrap();
        assert!(info.pti_threadnum >= 1);
        assert!(self_rss_bytes().unwrap() > 0);
        assert!(disk_io(pid).is_some());
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            executable_path(pid).unwrap().rsplit('/').next(),
            exe.file_name().unwrap().to_str()
        );
        assert!(open_fds(pid).unwrap() >= 1);
        assert_eq!(
            task_info(c_int::MAX).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    #[ignore = "needs an NVMe disk"]
    fn reads_nvme_smart_data() {
        let disks = nvme_smart_disks().unwrap();
        assert_ne!(disks.len(), 0);
        for disk in disks {
            let smart = NvmeSmart::open(&disk).unwrap();
            // More than once: the connection has to stay open.
            for _ in 0..2 {
                let mut identify = [0; 4096];
                smart.identify_controller(&mut identify).unwrap();
                assert!(identify[24..64].iter().any(|&b| b > b' '), "model");
                let mut page = [0; 512];
                smart.health_log(&mut page).unwrap();
                assert!(page[1..3] != [0, 0], "temperature");
            }
        }
        assert!(NvmeSmart::open("nodisk").is_err());
    }

    #[test]
    fn reads_host_statistics() {
        let host = Host::new();
        let ticks = host.cpu_ticks().unwrap();
        assert!(ticks.iter().flatten().any(|&t| t > 0));
        assert!(host.vm_statistics().unwrap().active_count > 0);
        assert!(mach_tick_seconds().unwrap() > 0.0);
    }
}

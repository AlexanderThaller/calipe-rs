//! macOS system access: Mach host statistics, libproc and the I/O Registry.

#![expect(
    unsafe_code,
    reason = "safe wrappers around Mach, libproc and IOKit; each unsafe block states its invariant"
)]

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
    base::{
        CFType,
        TCFType,
        kCFAllocatorDefault,
    },
    dictionary::{
        CFDictionary,
        CFMutableDictionaryRef,
    },
    number::CFNumber,
    string::{
        CFString,
        CFStringRef,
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
}

/// The Mach host port. Every `mach_host_self` call adds a reference to the
/// port, so collectors get it once and keep it.
#[derive(Debug, Clone, Copy)]
pub struct Host(mach_port_t);

fn mach_result(what: &str, code: kern_return_t) -> io::Result<()> {
    if code == libc::KERN_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what}: Mach error {code}")))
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
        let key = CFString::new(key);
        // SAFETY: valid object, NUL-terminated plane name and live key.
        let value = unsafe {
            IORegistryEntrySearchCFProperty(
                self.0,
                c"IOService".as_ptr(),
                key.as_concrete_TypeRef(),
                kCFAllocatorDefault,
                ITERATE_RECURSIVELY,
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
    const CLASS: &CStr = c"IOBlockStorageDriver";
    // SAFETY: the class name is NUL-terminated.
    let matching = unsafe { IOServiceMatching(CLASS.as_ptr()) };
    if matching.is_null() {
        return Err(io::Error::other("IOServiceMatching failed"));
    }
    let mut iterator = 0;
    // SAFETY: consumes the reference to `matching`; port 0 is the default
    // main port; `iterator` is valid for writes.
    let code = unsafe { IOServiceGetMatchingServices(0, matching, &raw mut iterator) };
    mach_result("IOServiceGetMatchingServices", code)?;
    let Some(iterator) = IoObject::new(iterator) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    // SAFETY: a valid iterator; each returned object is owned by us.
    while let Some(driver) = IoObject::new(unsafe { IOIteratorNext(iterator.0) }) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_headers() {
        // sizeof from the macOS 27 SDK.
        assert_eq!(size_of::<libc::ifmibdata>(), 180);
        assert_eq!(size_of::<IfMediaReq>(), 44);
        assert_eq!(size_of::<libc::proc_fdinfo>(), 8);
        assert_eq!(size_of::<libc::proc_taskinfo>(), 96);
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
    fn reads_host_statistics() {
        let host = Host::new();
        let ticks = host.cpu_ticks().unwrap();
        assert!(ticks.iter().flatten().any(|&t| t > 0));
        assert!(host.vm_statistics().unwrap().active_count > 0);
        assert!(mach_tick_seconds().unwrap() > 0.0);
    }
}

//! `IOReport`: the counters of the chip's drivers, as `powermetrics(1)` reads
//! them, but without root. A private library of macOS. It is loaded at run
//! time, so that a release without it only breaks what needs it.

use std::{
    ffi::CStr,
    io,
    ptr,
};

use core_foundation::{
    array::{
        CFArray,
        CFArrayRef,
    },
    base::{
        CFType,
        CFTypeRef,
        TCFType,
    },
    dictionary::{
        CFDictionaryGetValue,
        CFDictionaryRef,
    },
    string::{
        CFString,
        CFStringRef,
    },
};
use libc::{
    c_int,
    c_void,
};

type CopyChannels =
    unsafe extern "C" fn(CFStringRef, CFStringRef, u64, u64, u64) -> CFDictionaryRef;
type CreateSubscription = unsafe extern "C" fn(
    *const c_void,
    CFDictionaryRef,
    *mut CFDictionaryRef,
    u64,
    CFTypeRef,
) -> CFTypeRef;
type CreateSamples = unsafe extern "C" fn(CFTypeRef, CFDictionaryRef, CFTypeRef) -> CFDictionaryRef;
type GetString = unsafe extern "C" fn(CFDictionaryRef) -> CFStringRef;
type GetInt = unsafe extern "C" fn(CFDictionaryRef) -> c_int;
type GetStateName = unsafe extern "C" fn(CFDictionaryRef, c_int) -> CFStringRef;
type GetInteger = unsafe extern "C" fn(CFDictionaryRef, c_int) -> i64;

/// `kIOReportFormatSimple` and `kIOReportFormatState`.
const FORMAT_SIMPLE: c_int = 1;
const FORMAT_STATE: c_int = 2;

/// The library's functions.
#[derive(Clone, Copy)]
struct Functions {
    copy_channels: CopyChannels,
    create_subscription: CreateSubscription,
    create_samples: CreateSamples,
    name: GetString,
    unit: GetString,
    format: GetInt,
    state_count: GetInt,
    state_name: GetStateName,
    state_residency: GetInteger,
    simple_value: GetInteger,
}

impl Functions {
    fn load() -> io::Result<Self> {
        // SAFETY: loads a system library without unsafe initializers. It is
        // never closed, so its functions stay valid.
        let library =
            unsafe { libc::dlopen(c"/usr/lib/libIOReport.dylib".as_ptr(), libc::RTLD_LAZY) };
        if library.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this macOS release has no libIOReport",
            ));
        }
        let symbol = |name: &CStr| {
            // SAFETY: a loaded library and a NUL-terminated name.
            let address = unsafe { libc::dlsym(library, name.as_ptr()) };
            ptr::NonNull::new(address).ok_or_else(|| super::missing_symbol(name))
        };
        let copy_channels = symbol(c"IOReportCopyChannelsInGroup")?;
        let create_subscription = symbol(c"IOReportCreateSubscription")?;
        let create_samples = symbol(c"IOReportCreateSamples")?;
        let name = symbol(c"IOReportChannelGetChannelName")?;
        let unit = symbol(c"IOReportChannelGetUnitLabel")?;
        let format = symbol(c"IOReportChannelGetFormat")?;
        let state_count = symbol(c"IOReportStateGetCount")?;
        let state_name = symbol(c"IOReportStateGetNameForIndex")?;
        let state_residency = symbol(c"IOReportStateGetResidency")?;
        let simple_value = symbol(c"IOReportSimpleGetIntegerValue")?;
        Ok(Self {
            // SAFETY: the signature of this function; none is in a public
            // header. The same goes for the ones below.
            copy_channels: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, CopyChannels>(copy_channels)
            },
            // SAFETY: as above.
            create_subscription: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, CreateSubscription>(create_subscription)
            },
            // SAFETY: as above.
            create_samples: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, CreateSamples>(create_samples)
            },
            // SAFETY: as above.
            name: unsafe { std::mem::transmute::<ptr::NonNull<c_void>, GetString>(name) },
            // SAFETY: as above.
            unit: unsafe { std::mem::transmute::<ptr::NonNull<c_void>, GetString>(unit) },
            // SAFETY: as above.
            format: unsafe { std::mem::transmute::<ptr::NonNull<c_void>, GetInt>(format) },
            // SAFETY: as above.
            state_count: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, GetInt>(state_count)
            },
            // SAFETY: as above.
            state_name: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, GetStateName>(state_name)
            },
            // SAFETY: as above.
            state_residency: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, GetInteger>(state_residency)
            },
            // SAFETY: as above.
            simple_value: unsafe {
                std::mem::transmute::<ptr::NonNull<c_void>, GetInteger>(simple_value)
            },
        })
    }
}

/// One channel's cumulative values.
#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub name: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// In the unit's base: joules, seconds.
    Simple(f64),
    /// Seconds spent in each state.
    States(Vec<(String, f64)>),
}

/// Size of a channel's unit in joules or seconds, e.g. `nJ` or `24Mticks`
/// (ticks of a 24 MHz clock).
fn unit_scale(unit: &str) -> Option<f64> {
    if let Some(mhz) = unit.trim().strip_suffix("Mticks") {
        let mhz: f64 = mhz.parse().ok()?;
        return (mhz > 0.0).then_some(1.0 / (mhz * 1e6));
    }
    Some(match unit.trim() {
        "J" | "s" => 1.0,
        "mJ" | "ms" => 1e-3,
        "uJ" | "us" => 1e-6,
        "nJ" | "ns" => 1e-9,
        _ => return None,
    })
}

/// A subscription to one group of channels.
pub struct IoReport {
    functions: Functions,
    subscription: CFType,
    channels: CFType,
}

// SAFETY: the subscription isn't tied to the thread that created it, and is
// only used through this one owner.
unsafe impl Send for IoReport {}

impl IoReport {
    pub fn new(group: &str, subgroup: Option<&str>) -> io::Result<Self> {
        let functions = Functions::load()?;
        let missing = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("this Mac has no IOReport channels {group:?}"),
            )
        };
        let group_name = CFString::new(group);
        let subgroup = subgroup.map(CFString::new);
        // SAFETY: live strings; a null subgroup means all.
        let channels = unsafe {
            (functions.copy_channels)(
                group_name.as_concrete_TypeRef(),
                subgroup
                    .as_ref()
                    .map_or(ptr::null(), TCFType::as_concrete_TypeRef),
                0,
                0,
                0,
            )
        };
        if channels.is_null() {
            return Err(missing());
        }
        // SAFETY: a new object, which we own.
        let channels = unsafe { CFType::wrap_under_create_rule(channels.cast()) };
        let mut subscribed: CFDictionaryRef = ptr::null();
        // SAFETY: a live channel dictionary; `subscribed` is valid for writes.
        let subscription = unsafe {
            (functions.create_subscription)(
                ptr::null(),
                channels.as_CFTypeRef().cast(),
                &raw mut subscribed,
                0,
                ptr::null(),
            )
        };
        if subscription.is_null() || subscribed.is_null() {
            return Err(missing());
        }
        Ok(Self {
            functions,
            // SAFETY: a new object, which we own.
            subscription: unsafe { CFType::wrap_under_create_rule(subscription) },
            // SAFETY: as above.
            channels: unsafe { CFType::wrap_under_create_rule(subscribed.cast()) },
        })
    }

    /// The current values. Channels of other formats or units are left out.
    pub fn sample(&self) -> io::Result<Vec<Channel>> {
        // SAFETY: a live subscription and its channels.
        let sample = unsafe {
            (self.functions.create_samples)(
                self.subscription.as_CFTypeRef(),
                self.channels.as_CFTypeRef().cast(),
                ptr::null(),
            )
        };
        if sample.is_null() {
            return Err(io::Error::other("IOReportCreateSamples failed"));
        }
        // SAFETY: a new object, which we own.
        let sample = unsafe { CFType::wrap_under_create_rule(sample.cast()) };
        let key = CFString::from_static_string("IOReportChannels");
        // SAFETY: a sample is a dictionary; the key is live.
        let channels =
            unsafe { CFDictionaryGetValue(sample.as_CFTypeRef().cast(), key.as_CFTypeRef()) };
        if channels.is_null() {
            return Err(io::Error::other("the IOReport sample has no channels"));
        }
        // SAFETY: an array of dictionaries, owned by `sample`.
        let channels: CFArray<CFType> =
            unsafe { CFArray::wrap_under_get_rule(channels as CFArrayRef) };
        Ok(channels
            .iter()
            .filter_map(|channel| self.read(channel.as_CFTypeRef().cast()))
            .collect())
    }

    /// Reads a live channel dictionary of a sample.
    fn read(&self, channel: CFDictionaryRef) -> Option<Channel> {
        let f = &self.functions;
        // SAFETY: a live channel.
        let name = string(unsafe { (f.name)(channel) })?;
        // SAFETY: as above.
        let scale = unit_scale(&string(unsafe { (f.unit)(channel) })?)?;
        // SAFETY: as above.
        let value = match unsafe { (f.format)(channel) } {
            // SAFETY: a live channel of this format.
            FORMAT_SIMPLE => Value::Simple(unsafe { (f.simple_value)(channel, 0) } as f64 * scale),
            FORMAT_STATE => {
                // SAFETY: a live channel of this format.
                let count = unsafe { (f.state_count)(channel) };
                Value::States(
                    (0..count)
                        .map(|i| {
                            // SAFETY: `i` is below the number of states.
                            let state = string(unsafe { (f.state_name)(channel, i) })?;
                            // SAFETY: as above.
                            let ticks = unsafe { (f.state_residency)(channel, i) };
                            Some((state, ticks as f64 * scale))
                        })
                        .collect::<Option<_>>()?,
                )
            }
            _ => return None,
        };
        Some(Channel { name, value })
    }
}

/// Copies a string that the library still owns.
fn string(string: CFStringRef) -> Option<String> {
    if string.is_null() {
        return None;
    }
    // SAFETY: a live string.
    Some(unsafe { CFString::wrap_under_get_rule(string) }.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_units() {
        assert_eq!(unit_scale("24Mticks"), Some(1.0 / 24e6));
        assert_eq!(unit_scale("nJ"), Some(1e-9));
        assert_eq!(unit_scale("mJ "), Some(1e-3));
        assert_eq!(unit_scale("0Mticks"), None);
        assert_eq!(unit_scale("events"), None);
    }
}

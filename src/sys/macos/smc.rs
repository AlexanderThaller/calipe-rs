//! The System Management Controller, which knows the fans and the power draw.
//! Its driver interface is undocumented, but unchanged since the first Intel
//! Macs, and reading needs no privileges.

use std::{
    io,
    mem::size_of,
};

use libc::{
    kern_return_t,
    mach_port_t,
};

use super::{
    mach_result,
    mach_task_self_,
    services,
};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceOpen(
        service: mach_port_t,
        task: mach_port_t,
        client_type: u32,
        connection: *mut mach_port_t,
    ) -> kern_return_t;
    fn IOServiceClose(connection: mach_port_t) -> kern_return_t;
    fn IOConnectCallStructMethod(
        connection: mach_port_t,
        selector: u32,
        input: *const Request,
        input_size: usize,
        output: *mut Request,
        output_size: *mut usize,
    ) -> kern_return_t;
}

/// `SMCParamStruct`, input and output of every call.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Request {
    key: u32,
    version: [u8; 6],
    power_limits: PowerLimits,
    info: KeyInfo,
    result: u8,
    status: u8,
    command: u8,
    data32: u32,
    bytes: [u8; 32],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct PowerLimits {
    version: u16,
    length: u16,
    limits: [u32; 3],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct KeyInfo {
    size: u32,
    kind: u32,
    attributes: u8,
}

/// `kSMCHandleYPCEvent`.
const HANDLE_EVENT: u32 = 2;
/// `kSMCReadKey` and `kSMCGetKeyInfo`.
const READ_KEY: u8 = 5;
const GET_KEY_INFO: u8 = 9;
/// `kSMCKeyNotFound`.
const KEY_NOT_FOUND: u8 = 0x84;

/// Decodes the number types that Apple silicon uses for fans and power.
fn decode(kind: [u8; 4], bytes: &[u8]) -> Option<f64> {
    match &kind {
        b"flt " => Some(f32::from_le_bytes(bytes.try_into().ok()?).into()),
        b"ui8 " => bytes.first().map(|&b| b.into()),
        _ => None,
    }
}

pub struct Smc(mach_port_t);

impl Smc {
    pub fn open() -> io::Result<Self> {
        let service = services(c"AppleSMC")?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no SMC found"))?;
        // SAFETY: the task port is initialized before main and never changes.
        let task = unsafe { mach_task_self_ };
        let mut connection = 0;
        // SAFETY: a live service; `connection` is valid for writes.
        let code = unsafe { IOServiceOpen(service.0, task, 0, &raw mut connection) };
        mach_result("IOServiceOpen(AppleSMC)", code)?;
        Ok(Self(connection))
    }

    /// Value of a key; `None` if this Mac doesn't have it.
    pub fn read(&self, key: [u8; 4]) -> io::Result<Option<f64>> {
        let mut request = Request {
            key: u32::from_be_bytes(key),
            command: GET_KEY_INFO,
            ..Request::default()
        };
        let Some(info) = self.call(&request)?.map(|reply| reply.info) else {
            return Ok(None);
        };
        request.info.size = info.size;
        request.command = READ_KEY;
        let Some(reply) = self.call(&request)? else {
            return Ok(None);
        };
        let kind = info.kind.to_be_bytes();
        reply
            .bytes
            .get(..info.size as usize)
            .and_then(|bytes| decode(kind, bytes))
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "SMC key {} has the unknown type {:?} ({} bytes)",
                        key.escape_ascii(),
                        String::from_utf8_lossy(&kind),
                        info.size
                    ),
                )
            })
    }

    /// `None` if there is no such key.
    fn call(&self, request: &Request) -> io::Result<Option<Request>> {
        let mut reply = Request::default();
        let mut size = size_of::<Request>();
        // SAFETY: both structs have the layout and size of the driver's.
        let code = unsafe {
            IOConnectCallStructMethod(
                self.0,
                HANDLE_EVENT,
                request,
                size_of::<Request>(),
                &raw mut reply,
                &raw mut size,
            )
        };
        mach_result("reading the SMC", code)?;
        match reply.result {
            0 => Ok(Some(reply)),
            KEY_NOT_FOUND => Ok(None),
            result => Err(io::Error::other(format!("SMC error {result:#x}"))),
        }
    }
}

impl Drop for Smc {
    fn drop(&mut self) {
        // SAFETY: we own the connection.
        unsafe { IOServiceClose(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_values() {
        assert_eq!(size_of::<Request>(), 80);
        assert_eq!(decode(*b"flt ", &1000f32.to_le_bytes()), Some(1000.0));
        assert_eq!(decode(*b"ui8 ", &[2]), Some(2.0));
        assert_eq!(decode(*b"flt ", &[0; 2]), None);
        assert_eq!(decode(*b"fpe2", &[0; 2]), None);
    }
}

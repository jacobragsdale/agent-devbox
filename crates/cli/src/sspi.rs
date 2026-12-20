//! Single outbound Negotiate token for the configured HTTPS API. No delegation.
use base64::Engine as _;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::ptr;
use windows_sys::Win32::Foundation::{SEC_E_OK, SEC_I_CONTINUE_NEEDED};
use windows_sys::Win32::Security::Authentication::Identity::{
    AcquireCredentialsHandleW, DeleteSecurityContext, FreeContextBuffer, FreeCredentialsHandle,
    InitializeSecurityContextW, SecBuffer, SecBufferDesc, ISC_REQ_ALLOCATE_MEMORY,
    ISC_REQ_MUTUAL_AUTH, SECBUFFER_TOKEN, SECBUFFER_VERSION, SECPKG_CRED_OUTBOUND,
    SECURITY_NATIVE_DREP,
};
use windows_sys::Win32::Security::Credentials::SecHandle;

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(Some(0)).collect()
}
pub(super) fn negotiate_token(host: &str) -> Result<String, String> {
    let package = wide("Negotiate");
    let target = wide(&format!("HTTP/{host}"));
    let mut credentials = SecHandle {
        dwLower: 0,
        dwUpper: 0,
    };
    let mut expiry = 0i64;
    // SAFETY: every pointer refers to a live local; the credential handle
    // is freed before returning on every path.
    let acquired = unsafe {
        AcquireCredentialsHandleW(
            ptr::null(),
            package.as_ptr(),
            SECPKG_CRED_OUTBOUND,
            ptr::null(),
            ptr::null(),
            None,
            ptr::null(),
            &mut credentials,
            &mut expiry,
        )
    };
    if acquired != SEC_E_OK {
        return Err(format!("SSPI credentials failed (0x{acquired:08x})"));
    }
    let mut buffer = SecBuffer {
        cbBuffer: 0,
        BufferType: SECBUFFER_TOKEN,
        pvBuffer: ptr::null_mut(),
    };
    let mut output = SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: 1,
        pBuffers: &mut buffer,
    };
    let mut context = SecHandle {
        dwLower: 0,
        dwUpper: 0,
    };
    let mut attributes = 0u32;
    // SAFETY: as above; SSPI allocates the output token because of
    // ISC_REQ_ALLOCATE_MEMORY and it is released with FreeContextBuffer.
    let status = unsafe {
        InitializeSecurityContextW(
            &credentials,
            ptr::null(),
            target.as_ptr(),
            ISC_REQ_MUTUAL_AUTH | ISC_REQ_ALLOCATE_MEMORY,
            0,
            SECURITY_NATIVE_DREP,
            ptr::null(),
            0,
            &mut context,
            &mut output,
            &mut attributes,
            &mut expiry,
        )
    };
    let result = if status == SEC_E_OK || status == SEC_I_CONTINUE_NEEDED {
        if buffer.pvBuffer.is_null() || buffer.cbBuffer == 0 {
            Err("SSPI produced an empty Negotiate token.".to_string())
        } else {
            // SAFETY: SSPI wrote cbBuffer bytes at pvBuffer.
            let bytes = unsafe {
                std::slice::from_raw_parts(buffer.pvBuffer.cast::<u8>(), buffer.cbBuffer as usize)
            };
            Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
    } else {
        Err(format!("SSPI for HTTP/{host} failed (0x{status:08x})"))
    };
    // SAFETY: releases what the calls above allocated.
    unsafe {
        if !buffer.pvBuffer.is_null() {
            FreeContextBuffer(buffer.pvBuffer);
        }
        if status == SEC_E_OK || status == SEC_I_CONTINUE_NEEDED {
            DeleteSecurityContext(&context);
        }
        FreeCredentialsHandle(&credentials);
    }
    result
}

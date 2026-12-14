use std::ffi::CString;

pub fn info(message: impl AsRef<str>) {
    let message = message.as_ref().replace('\0', "\\0");
    if let Ok(message) = CString::new(message) {
        unsafe {
            libc::syslog(libc::LOG_INFO, b"%s\0".as_ptr().cast(), message.as_ptr());
        }
    }
}

pub fn init() {
    unsafe {
        libc::openlog(
            std::ptr::null(),
            libc::LOG_PERROR | libc::LOG_PID,
            libc::LOG_USER,
        );
    }
}
